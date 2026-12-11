//! The parameters a trade takes in the chain's units, and the writes that
//! are not trades: liquidations, approvals and transfers. The trades
//! themselves are in [`v1_trades`](super::v1_trades).

use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::rpc::types::TransactionReceipt;
use serde::{Deserialize, Serialize};

use crate::constants::MIN_OPENING_MARGIN;
use crate::contracts::IERC20;
use crate::errors::{ContractError, Result, ValidationError};
use crate::hft::gas::{GasLimits, Urgency};
use crate::math::range::TickRange;
use crate::units::{LDelta, LUnits, PerpAtoms, PerpDelta, UsdcAtoms, UsdcDelta};

use super::PerpClient;
use super::market::PositionRole;

// ── Parameters ──────────────────────────────────────────────────────

/// A taker open in the chain's own units, with no float between the
/// caller's figure and the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExactOpenTakerParams {
    /// Margin to post; at least [`MIN_OPENING_MARGIN`] atoms.
    pub margin: UsdcAtoms,
    /// The exposure to take: positive long, negative short.
    pub perp_delta: PerpDelta,
    /// Directional USDC limit, as [`TakerQuote::amt1_limit`](crate::TakerQuote::amt1_limit)
    /// produces it: the most to pay on a buy, the least to receive on a sell.
    pub amt1_limit: UsdcAtoms,
}

/// A taker adjustment in the chain's own units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExactAdjustTakerParams {
    /// The position's id.
    pub pos_id: U256,
    /// Margin to deposit (positive) or withdraw (negative).
    pub margin_delta: UsdcDelta,
    /// The change in exposure; zero for a margin-only adjustment.
    pub perp_delta: PerpDelta,
    /// Directional USDC limit, as [`TakerQuote::amt1_limit`](crate::TakerQuote::amt1_limit)
    /// produces it.
    pub amt1_limit: UsdcAtoms,
}

/// A maker open in the chain's own units: the band as the ticks the pool
/// stores, the depth to stand in it, and the deposit caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExactOpenMakerParams {
    /// Margin to post; at least [`MIN_OPENING_MARGIN`] atoms.
    pub margin: UsdcAtoms,
    /// The band. Its ticks must sit on the pool's spacing, which
    /// [`TickRange`] does not enforce and the contract does.
    pub range: TickRange,
    /// The depth to stand in the band.
    pub liquidity: LUnits,
    /// The most of the market's token the open may deposit.
    pub max_amt0_in: PerpAtoms,
    /// The most USDC the open may deposit.
    pub max_amt1_in: UsdcAtoms,
}

/// A maker adjustment in the chain's own units: the change of depth, the
/// change of collateral (a [`UsdcDelta`] because it can withdraw), and the
/// two limits as the asset counts they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExactAdjustMakerParams {
    /// The position's id.
    pub pos_id: U256,
    /// The change in collateral: positive deposits, negative withdraws.
    pub margin_delta: UsdcDelta,
    /// The change in depth: positive adds, negative removes; the whole
    /// liquidity negated exits the position.
    pub liquidity_delta: LDelta,
    /// The most of the market's token an add may deposit, or the least a
    /// removal must return.
    pub amt0_limit: PerpAtoms,
    /// The most USDC an add may deposit, or the least a removal must
    /// return.
    pub amt1_limit: UsdcAtoms,
}

/// Refuse a margin below the protocol's opening minimum.
pub(super) fn check_opening_margin(margin: UsdcAtoms) -> std::result::Result<(), ValidationError> {
    if margin.atoms() < u128::from(MIN_OPENING_MARGIN) {
        return Err(ValidationError::InvalidMargin {
            reason: format!("margin must be at least {MIN_OPENING_MARGIN} atoms"),
        });
    }
    Ok(())
}

impl PerpClient {
    // ── Liquidations (permissionless) ───────────────────────────────

    /// Dry-run a maker liquidation for the liquidity returned by the size read.
    ///
    /// Use [`StateAt::preview_positions`](super::StateAt::preview_positions)
    /// for a sweep. A dry run returning `Ok` means the liquidation would
    /// execute against the simulated state. When latency matters, call
    /// [`Self::liquidate_maker`] directly instead of chaining
    /// simulate-then-send — the send runs its own preflight, so the extra
    /// serial `eth_call` only costs time in the race.
    ///
    /// A contract revert surfaces as
    /// [`TransactionError::SimulationReverted`](crate::errors::TransactionError::SimulationReverted);
    /// triage it typed via
    /// [`TransactionError::is_revert`](crate::errors::TransactionError::is_revert):
    ///
    /// - [`ContractError::PositionNotFound`]
    ///   — no maker liquidity at this id, a closed id or a taker's, found
    ///   by the size read before the simulation; drop it (or route it to
    ///   the taker twin).
    /// - `err.is_revert::<Perp::NotLiquidatable>()` — healthy right now;
    ///   retry the id later.
    /// - other reverts (a utilization gate from capacity pinned under live
    ///   OI, …) — inspect `error_name`.
    /// - [`GasLimitTooLow`](crate::errors::TransactionError::GasLimitTooLow) — the capped call failed
    ///   and the uncapped call passed.
    /// - transport failures
    ///   ([`GasUnavailable`](crate::errors::TransactionError::GasUnavailable),
    ///   transient) — keep liquidating.
    ///
    /// The simulation runs from this client's address and is capped at
    /// [`GasLimits::LIQUIDATE`], exactly like the send.
    pub async fn simulate_liquidate_maker(
        &self,
        pos_id: U256,
        fee_recipient: Address,
    ) -> Result<()> {
        self.market
            .simulate_liquidate_maker(self.address, pos_id, fee_recipient)
            .await
    }

    /// Liquidate an unhealthy maker position, whole (see
    /// [`MarketReader::simulate_liquidate_maker`](super::MarketReader::simulate_liquidate_maker)).
    /// The liquidation fee goes to `fee_recipient`.
    ///
    /// If the position is already closed at the size read, this returns
    /// [`ContractError::PositionNotFound`]. If it grows before execution,
    /// liquidating the requested size can leave a remaining position.
    ///
    /// Safe to call directly in the liquidation race — no prior
    /// [`Self::simulate_liquidate_maker`] needed: every send preflights at
    /// the pinned limit before broadcast, so a position that turns out
    /// healthy (or was already liquidated by a competitor) surfaces as a
    /// decoded
    /// [`TransactionError::SimulationReverted`](crate::errors::TransactionError::SimulationReverted)
    /// without burning gas.
    ///
    /// Sends with the fixed [`GasLimits::LIQUIDATE`] bound instead of
    /// estimating: Arbitrum liquidations have gone out-of-gas where the gas
    /// estimate passed.
    pub async fn liquidate_maker(
        &self,
        pos_id: U256,
        fee_recipient: Address,
        urgency: Urgency,
    ) -> Result<TransactionReceipt> {
        self.send_liquidation(PositionRole::Maker, pos_id, fee_recipient, urgency)
            .await
    }

    /// Dry-run a taker liquidation for the exposure returned by the size read.
    ///
    /// Identical contract semantics to
    /// [`Self::simulate_liquidate_maker`], including the typed-revert
    /// triage via
    /// [`TransactionError::is_revert`](crate::errors::TransactionError::is_revert)
    /// — except the size read is the taker's perp amount, so a closed id
    /// is the `PositionNotFound` (drop it), and a maker's id, which
    /// usually holds perp too, reverts `err.is_revert::<Perp::NonTakerPosition>()`
    /// (route it to the maker twin). As on the maker side,
    /// prefer calling [`Self::liquidate_taker`] directly when racing; this
    /// probe is for checking an individual candidate.
    pub async fn simulate_liquidate_taker(
        &self,
        pos_id: U256,
        fee_recipient: Address,
    ) -> Result<()> {
        self.market
            .simulate_liquidate_taker(self.address, pos_id, fee_recipient)
            .await
    }

    /// Liquidate an unhealthy taker position, whole. The liquidation fee
    /// goes to `fee_recipient`.
    ///
    /// [`ContractError::PositionNotFound`] means the size read found no
    /// remaining exposure. Later growth can leave a remaining position.
    ///
    /// Safe to call directly in the race, exactly like
    /// [`Self::liquidate_maker`]: the send preflights at the pinned
    /// [`GasLimits::LIQUIDATE`] bound, so a would-be revert decodes into
    /// [`TransactionError::SimulationReverted`](crate::errors::TransactionError::SimulationReverted)
    /// instead of burning gas on-chain.
    pub async fn liquidate_taker(
        &self,
        pos_id: U256,
        fee_recipient: Address,
        urgency: Urgency,
    ) -> Result<TransactionReceipt> {
        self.send_liquidation(PositionRole::Taker, pos_id, fee_recipient, urgency)
            .await
    }

    /// Shared send path behind the public liquidation methods: fixed
    /// [`GasLimits::LIQUIDATE`] bound, preflighted at that limit before
    /// broadcast.
    async fn send_liquidation(
        &self,
        role: PositionRole,
        pos_id: U256,
        fee_recipient: Address,
        urgency: Urgency,
    ) -> Result<TransactionReceipt> {
        let calldata = self
            .market
            .liquidation_calldata(role, pos_id, fee_recipient)
            .await?;

        tracing::debug!(
            pos_id = %pos_id,
            %fee_recipient,
            role = role.label(),
            ?urgency,
            "liquidating position"
        );

        let receipt = self
            .tx(self.market.perp(), calldata)
            .with_gas_limit(GasLimits::LIQUIDATE)
            .with_urgency(urgency)
            .send()
            .await?;
        tracing::debug!(
            pos_id = %pos_id,
            tx_hash = %receipt.transaction_hash,
            role = role.label(),
            "position liquidated"
        );
        Ok(receipt)
    }

    // ── Approval + transfers ────────────────────────────────────────

    /// Set the registered market's USDC allowance to `amount` if it is below
    /// `amount`. Before sending, check its ERC-1967 implementation at the
    /// latest header's hash against the configured v1 implementation.
    ///
    /// The market's owner can upgrade it at once and spend whatever allowance
    /// stands, so approve what the next deposits need, not `U256::MAX`.
    pub async fn ensure_approval(&self, amount: U256) -> Result<Option<B256>> {
        self.market.immutables().await?;
        let usdc = IERC20::new(self.chain().deployments().usdc, self.chain().provider());
        let allowance: U256 = usdc
            .allowance(self.address, self.market.perp())
            .call()
            .await?;

        if allowance >= amount {
            tracing::debug!(allowance = %allowance, "USDC approval sufficient");
            return Ok(None);
        }

        let expected = self.chain().deployments().v1_perp_impl;
        if expected.is_zero() {
            return Err(ValidationError::InvalidConfig {
                reason: "a Perp implementation is required to approve USDC".into(),
            }
            .into());
        }
        let state = self.market.state_at_head().await?;
        let actual = state.implementation().await?;
        if actual != expected {
            return Err(ContractError::UnexpectedImplementation {
                perp: self.market.perp(),
                block: state.block().number,
                expected,
                actual,
            }
            .into());
        }
        tracing::debug!(allowance = %allowance, amount = %amount, "approving USDC");

        let calldata = usdc.approve(self.market.perp(), amount).calldata().clone();

        let receipt = self
            .tx(self.chain().deployments().usdc, calldata)
            .send()
            .await?;

        tracing::debug!(tx_hash = %receipt.transaction_hash, "USDC approved");
        Ok(Some(receipt.transaction_hash))
    }

    /// Transfer ETH to an address.
    pub async fn transfer_eth(
        &self,
        to: Address,
        amount_wei: u128,
        urgency: Urgency,
    ) -> Result<B256> {
        tracing::debug!(%to, amount_wei, ?urgency, "transferring ETH");
        // Estimate gas rather than hardcoding 21_000: Arbitrum's intrinsic gas
        // includes an L1 data component, so a fixed 21_000 is rejected as
        // "intrinsic gas too low".
        let receipt = self
            .tx(to, Bytes::new())
            .with_value(amount_wei)
            .with_urgency(urgency)
            .send()
            .await?;
        tracing::debug!(tx_hash = %receipt.transaction_hash, "ETH transferred");
        Ok(receipt.transaction_hash)
    }

    /// Transfer `amount` of USDC to an address, exact to the atom.
    pub async fn transfer_usdc(
        &self,
        to: Address,
        amount: UsdcAtoms,
        urgency: Urgency,
    ) -> Result<B256> {
        tracing::debug!(%to, %amount, ?urgency, "transferring USDC");
        let usdc = IERC20::new(self.chain().deployments().usdc, self.chain().provider());
        let calldata = usdc
            .transfer(to, U256::from(amount.atoms()))
            .calldata()
            .clone();
        let receipt = self
            .tx(self.chain().deployments().usdc, calldata)
            .with_urgency(urgency)
            .send()
            .await?;
        tracing::debug!(tx_hash = %receipt.transaction_hash, "USDC transferred");
        Ok(receipt.transaction_hash)
    }
}

#[cfg(test)]
mod tests {
    use super::check_opening_margin;
    use crate::constants::MIN_OPENING_MARGIN;
    use crate::units::UsdcAtoms;

    #[test]
    fn opening_margin_enforces_protocol_minimum() {
        let minimum = u128::from(MIN_OPENING_MARGIN);
        assert!(check_opening_margin(UsdcAtoms::new(minimum - 1)).is_err());
        assert!(check_opening_margin(UsdcAtoms::new(minimum)).is_ok());
    }
}
