//! One market's reads over a [`ChainReader`], [`MarketReader`].

use alloy::contract::Error as CallError;
use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, TransactionReceipt};
use alloy::sol_types::{SolCall, SolEvent};
use serde::{Deserialize, Serialize};

use crate::contracts::v1;
use crate::convert::unpack_balance_delta;
use crate::errors::{ContractError, PerpCityError, Result, ValidationError};
use crate::events::decode_raw;
use crate::events::receipt::{V1Emitters, has_market_transfer};
use crate::hft::gas::GasLimits;
use crate::history::scan::single_block_log_error;
use crate::transport::fault::is_execution_error;

use super::chain::ChainReader;
use super::state::pinned_read_error;

/// One market's reads: the `Perp` contract and the chain reader it lives
/// on.
///
/// Every read addressed to a market — its pool state, positions, capacity,
/// the contract's mark, maker equities, the liquidation probes, and its
/// storage at one block ([`Self::state`]) — is here.
/// Owned and cheap to clone (the chain reader is an
/// Arc), so it can be stored in a struct or moved into a task, and every
/// reader of one market over one chain reader shares that reader's caches.
/// It needs no signer.
#[derive(Clone, Debug)]
pub struct MarketReader {
    pub(super) chain: ChainReader,
    pub(super) perp: Address,
}

impl ChainReader {
    /// A reader for the market at `perp`.
    pub fn market(&self, perp: Address) -> MarketReader {
        MarketReader {
            chain: self.clone(),
            perp,
        }
    }
}

/// So a helper bounded on `impl AsRef<MarketReader>` takes a market reader
/// or a client alike, and one bounded on `impl AsRef<ChainReader>` takes a
/// market reader too.
impl AsRef<MarketReader> for MarketReader {
    fn as_ref(&self) -> &MarketReader {
        self
    }
}

impl AsRef<ChainReader> for MarketReader {
    fn as_ref(&self) -> &ChainReader {
        &self.chain
    }
}

/// Preserve execution errors from a binding and expose other RPC failures as transient.
pub(super) fn market_read_error(error: PerpCityError) -> PerpCityError {
    match error {
        PerpCityError::Abi(CallError::TransportError(error))
            if !error.as_error_resp().is_some_and(is_execution_error) =>
        {
            error.into()
        }
        error => error,
    }
}

impl MarketReader {
    /// The chain reader this market is read through.
    pub fn chain(&self) -> &ChainReader {
        &self.chain
    }

    /// The market's `Perp` contract.
    pub fn perp(&self) -> Address {
        self.perp
    }

    // ── Liquidation probes ───────────────────────────────────────────

    /// Dry-run a full maker liquidation via `eth_call` from `from`.
    /// [`StateAt::preview_positions`](super::StateAt::preview_positions)
    /// supplies eligibility and role for a sweep.
    ///
    /// `Ok(())` means the liquidation would succeed. A position with no
    /// liquidity at this id — closed, never opened, or a taker's — is
    /// [`ContractError::PositionNotFound`] from the size read, before the
    /// simulation (route a taker's id to the taker twin). A typed revert
    /// says why not — triage it with
    /// [`TransactionError::is_revert`](crate::errors::TransactionError::is_revert):
    /// `Perp::NotLiquidatable` is a healthy position. If the cap can explain
    /// the failure, the probe checks the call again without the cap. A pass
    /// returns [`GasLimitTooLow`](crate::errors::TransactionError::GasLimitTooLow).
    /// Otherwise the uncapped failure is returned. A node that fails to give
    /// a simulation result returns transient
    /// [`GasUnavailable`](crate::errors::TransactionError::GasUnavailable).
    ///
    /// `from` is what the contract sees as `msg.sender`: probe from the
    /// address that will send. The simulation is capped at
    /// [`GasLimits::LIQUIDATE`], exactly like the send. Both probe calls
    /// use pending state.
    ///
    /// The call uses the size returned by `makerDetails`. A position that
    /// grows before simulation can be partially liquidated by that amount. A size read without an execution answer
    /// is transient. A position whose liquidity is already zero is
    /// [`ContractError::PositionNotFound`].
    pub async fn simulate_liquidate_maker(
        &self,
        from: Address,
        pos_id: U256,
        fee_recipient: Address,
    ) -> Result<()> {
        self.simulate_liquidation(from, PositionRole::Maker, pos_id, fee_recipient)
            .await
    }

    /// Dry-run a full taker liquidation via `eth_call` from `from`.
    ///
    /// Identical semantics to [`Self::simulate_liquidate_maker`], including
    /// what `from` means, except the size read here is the perp amount in
    /// `positions`. A closed id is the `PositionNotFound`; a maker's id
    /// usually holds perp too, passes the size read, and reverts
    /// `Perp::NonTakerPosition` (route it to the maker twin).
    pub async fn simulate_liquidate_taker(
        &self,
        from: Address,
        pos_id: U256,
        fee_recipient: Address,
    ) -> Result<()> {
        self.simulate_liquidation(from, PositionRole::Taker, pos_id, fee_recipient)
            .await
    }

    /// Shared `eth_call` health probe behind the two public liquidation
    /// probes: validates the fee recipient, encodes the role's call, and
    /// preflights from `from` at the [`GasLimits::LIQUIDATE`] cap.
    async fn simulate_liquidation(
        &self,
        from: Address,
        role: PositionRole,
        pos_id: U256,
        fee_recipient: Address,
    ) -> Result<()> {
        validate_fee_recipient(fee_recipient)?;
        let calldata = self
            .liquidation_calldata(role, pos_id, fee_recipient)
            .await?;
        self.chain
            .preflight_at_limit(from, self.perp, &calldata, 0, GasLimits::LIQUIDATE, false)
            .await?;
        Ok(())
    }

    /// The perp the chain's `v1.0.0` guard hook stores for this market's
    /// pool id: [`Self::perp`] for a market the hook registered,
    /// `Address::ZERO` for a pool it holds no perp for. Any other address
    /// is the market the pool belongs to; this contract only names it.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve, before the hook is read; the error from either read,
    /// transient when the node gave no execution answer.
    pub async fn get_guard_hook_perp(&self) -> Result<Address> {
        let (_, registered) = self.chain.history().market_registration(self.perp).await?;
        Ok(registered)
    }

    /// The calldata that liquidates `pos_id` whole, for a sender not bound
    /// to this market (one signer liquidating across several); send it to
    /// this market's perp at [`GasLimits::LIQUIDATE`].
    ///
    /// A liquidation takes an amount, so the position's whole size is read
    /// now, at the head: the perp amount from `positions` for a taker, the
    /// liquidity from `makerDetails` for a maker. The bytes carry that
    /// amount and no expiry: a position that shrinks before they are sent
    /// reverts `MaxAmtExceeded`, and one that grows is liquidated in part,
    /// so a caller holding them past the block rebuilds them, and rebuilds
    /// them before retrying a size failure. A zero size is a position that
    /// is gone, or a taker's id read as a maker; a maker's id read as a
    /// taker usually has a perp amount, and its liquidation reverts
    /// `Perp::NonTakerPosition`.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve, before the size is read; [`ContractError::PositionNotFound`]
    /// for a zero size; a read without an execution answer is transient.
    pub async fn liquidation_calldata(
        &self,
        role: PositionRole,
        pos_id: U256,
        fee_recipient: Address,
    ) -> Result<Bytes> {
        validate_fee_recipient(fee_recipient)?;
        self.immutables().await?;
        let amount = self.position_size(role, pos_id).await?;
        Ok(role.calldata(pos_id, fee_recipient, amount))
    }

    /// The whole size of a position: the perp amount of its `positions`
    /// row for a taker, the liquidity of its `makerDetails` row for a
    /// maker.
    pub(super) async fn position_size(&self, role: PositionRole, pos_id: U256) -> Result<u128> {
        let perp = v1::Perp::new(self.perp, self.chain.provider());
        let size = match role {
            PositionRole::Taker => {
                let position = perp
                    .positions(pos_id)
                    .call()
                    .await
                    .map_err(|error| market_read_error(error.into()))?;
                let (perp_atoms, _usd) = unpack_balance_delta(position.delta);
                perp_atoms.unsigned_abs()
            }
            PositionRole::Maker => {
                perp.makerDetails(pos_id)
                    .call()
                    .await
                    .map_err(|error| market_read_error(error.into()))?
                    .liquidity
            }
        };
        if size == 0 {
            return Err(ContractError::PositionNotFound { pos_id }.into());
        }
        Ok(size)
    }

    /// The emitters `receipt`'s payouts are read from
    /// ([`parse_v1_payouts`](crate::events::receipt::parse_v1_payouts)):
    /// this market, the chain's USDC, and the withdrawal controller that
    /// served the transaction. The controller is read only when USDC left
    /// the market: the one the last earlier rotation in the receipt's
    /// block set, or `withdrawalController()` at that block when it had no
    /// rotation, else at its parent, or for a market created in that block
    /// the controller its creation initialized. The writes read their
    /// receipts through it, and a caller holding a mined receipt reads it
    /// again here.
    ///
    /// # Errors
    ///
    /// [`ContractError::MinedControllerUnread`] when a read fails, its
    /// source saying whether reading again can succeed;
    /// [`ContractError::MinedEventInvalid`] for a receipt without its block
    /// position or a
    /// block whose logs name no controller for it.
    pub async fn receipt_emitters(&self, receipt: &TransactionReceipt) -> Result<V1Emitters> {
        let usdc = self.chain.deployments().usdc;
        if !has_market_transfer(receipt, self.perp, usdc) {
            return Ok(V1Emitters::new(self.perp, usdc, None));
        }
        let tx_hash = receipt.transaction_hash;
        let (Some(block), Some(number), Some(index)) = (
            receipt.block_hash,
            receipt.block_number,
            receipt.transaction_index,
        ) else {
            return Err(mined_invalid(tx_hash, "the receipt has no block position"));
        };
        let at = ReceiptBlock {
            tx_hash,
            block,
            number,
            index,
        };
        let controller = self.receipt_controller(at).await?;
        Ok(V1Emitters::new(
            self.perp,
            usdc,
            (!controller.is_zero()).then_some(controller),
        ))
    }

    async fn receipt_controller(&self, at: ReceiptBlock) -> Result<Address> {
        let provider = self.chain.provider();
        let market = v1::Perp::new(self.perp, provider);
        let rotations = Filter::new()
            .at_block_hash(at.block)
            .address(self.perp)
            .event_signature(v1::Perp::SetWithdrawalController::SIGNATURE_HASH);
        let logs = provider
            .get_logs(&rotations)
            .await
            .map_err(|e| at.unread(single_block_log_error(at.number, e)))?;
        if logs.is_empty() {
            return market
                .withdrawalController()
                .block(BlockId::hash(at.block))
                .call()
                .await
                .map_err(|e| at.unread(read_at(e, at.number)));
        }

        let mut earlier = None;
        for log in &logs {
            let position = log.transaction_index.zip(log.log_index).ok_or_else(|| {
                mined_invalid(at.tx_hash, "a controller rotation has no block position")
            })?;
            if position.0 < at.index && earlier.is_none_or(|(last, _)| position > last) {
                earlier = Some((position, log));
            }
        }
        if let Some((_, log)) = earlier {
            return decode_raw::<v1::Perp::SetWithdrawalController>(log)
                .map(|event| event.controller)
                .map_err(|e| mined_invalid(at.tx_hash, &e.to_string()));
        }

        let parent = provider
            .get_block_by_hash(at.block)
            .await
            .map_err(|e| at.unread(e.into()))?
            .ok_or_else(|| at.unread(ContractError::BlockUnavailable { number: at.number }.into()))?
            .header
            .parent_hash;
        match market
            .withdrawalController()
            .block(BlockId::hash(parent))
            .call()
            .await
        {
            Ok(controller) => Ok(controller),
            Err(CallError::ZeroData(..)) => self
                .factory_initial_configuration(at.block, at.number, at.index)
                .await
                .map(|(_, controller)| controller)
                .map_err(|error| match error {
                    PerpCityError::Validation(error) => {
                        mined_invalid(at.tx_hash, &error.to_string())
                    }
                    error => at.unread(error),
                }),
            Err(error) => Err(at.unread(read_at(error, at.number.saturating_sub(1)))),
        }
    }

    /// The initial beacon and controller from the v1 factory transaction.
    pub(super) async fn factory_initial_configuration(
        &self,
        block: B256,
        number: u64,
        index: u64,
    ) -> Result<(Address, Address)> {
        let created = v1::PerpFactory::PerpCreated::SIGNATURE_HASH;
        let initialized = v1::WithdrawalController::ControllerInitialized::SIGNATURE_HASH;
        let filter = Filter::new()
            .at_block_hash(block)
            .event_signature(vec![created, initialized]);
        let logs = self
            .chain
            .provider()
            .get_logs(&filter)
            .await
            .map_err(|e| single_block_log_error(number, e))?;
        let (transaction, creation_index, beacon) = logs
            .iter()
            .find_map(|log| {
                if log.address() != self.chain.deployments().v1_perp_factory
                    || log.topic0() != Some(&created)
                {
                    return None;
                }
                let creation = decode_raw::<v1::PerpFactory::PerpCreated>(log).ok()?;
                let (tx, event) = log.transaction_index.zip(log.log_index)?;
                (tx <= index && creation.perp == self.perp).then_some((
                    tx,
                    event,
                    creation.modules.beacon,
                ))
            })
            .ok_or_else(|| ValidationError::DecodeFailed {
                context: "no factory creation for the market before the transaction".into(),
            })?;
        logs.iter()
            .filter_map(|log| {
                let (tx, event) = log.transaction_index.zip(log.log_index)?;
                if tx == transaction
                    && event < creation_index
                    && log.topic0() == Some(&initialized)
                    && decode_raw::<v1::WithdrawalController::ControllerInitialized>(log)
                        .ok()?
                        .perp
                        == self.perp
                {
                    Some((event, log.address()))
                } else {
                    None
                }
            })
            .max_by_key(|(event, _)| *event)
            .map(|(_, controller)| (beacon, controller))
            .ok_or_else(|| {
                ValidationError::DecodeFailed {
                    context: "no initial controller in the market's creation transaction".into(),
                }
                .into()
            })
    }
}

/// Where a mined receipt sits: its transaction, its block's hash and
/// number, and its index there.
#[derive(Clone, Copy)]
struct ReceiptBlock {
    tx_hash: B256,
    block: B256,
    number: u64,
    index: u64,
}

impl ReceiptBlock {
    /// A failed read for this receipt's payouts.
    fn unread(self, source: PerpCityError) -> PerpCityError {
        ContractError::MinedControllerUnread {
            tx_hash: self.tx_hash,
            source: Box::new(source),
        }
        .into()
    }
}

/// A receipt that does not read as the chain wrote it.
fn mined_invalid(tx_hash: B256, reason: &str) -> PerpCityError {
    ContractError::MinedEventInvalid {
        tx_hash,
        reason: reason.into(),
    }
    .into()
}

/// A read pinned to block `number`, typed as [`pinned_read_error`] and then
/// [`market_read_error`] type it.
fn read_at(error: CallError, number: u64) -> PerpCityError {
    market_read_error(pinned_read_error(error.into(), number))
}

/// The role a position plays, maker or taker. The two liquidation entry
/// points are twins keyed on it; only the encoded call differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PositionRole {
    /// A band of liquidity in the pool.
    Maker,
    /// A directional position against the pool.
    Taker,
}

impl PositionRole {
    /// The liquidation call: `amount` of the position, liquidity for a
    /// maker and perp atoms for a taker.
    fn calldata(self, pos_id: U256, fee_recipient: Address, amount: u128) -> Bytes {
        match self {
            Self::Maker => v1::Perp::liquidateMakerCall {
                posId: pos_id,
                liquidationFeeRecipient: fee_recipient,
                liquidityAmount: amount,
            }
            .abi_encode()
            .into(),
            Self::Taker => v1::Perp::liquidateTakerCall {
                posId: pos_id,
                liquidationFeeRecipient: fee_recipient,
                perpAmount: amount,
            }
            .abi_encode()
            .into(),
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Maker => "maker",
            Self::Taker => "taker",
        }
    }
}

/// Reject `Address::ZERO` as a liquidation fee recipient: the contract
/// transfers the fee wherever it is told, so the zero address silently
/// burns the caller's liquidation reward. Always a caller bug.
pub(super) fn validate_fee_recipient(
    fee_recipient: Address,
) -> std::result::Result<(), ValidationError> {
    if fee_recipient == Address::ZERO {
        return Err(ValidationError::InvalidConfig {
            reason: "liquidation fee_recipient must not be the zero address \
                     (the fee would be burned)"
                .into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address, U256, address, keccak256};
    use alloy::rpc::types::Log;
    use alloy::sol_types::{SolCall, SolValue};

    use super::*;
    use crate::client::{ChainDeployments, mock};
    use crate::contracts::IERC20;
    use crate::contracts::v1::{Perp, PerpFactory, PerpGuardHook, WithdrawalController};
    use crate::errors::PerpCityError;
    use crate::history::ChainPoint;
    use crate::history::test_support::mined_event_log;
    use crate::{HftTransport, TransportConfig};

    const RECIPIENT: Address = Address::repeat_byte(0x44);

    /// Pool geometry and a matching registration are cached together for each market.
    #[tokio::test]
    async fn market_reads_and_history_share_the_verified_guard_registration() {
        assert_eq!(mock::POOL_ID, keccak256(mock::pool_key(30).abi_encode()));
        let (chain, rpc) = mock::chain();
        for perp in [Address::repeat_byte(0x01), Address::repeat_byte(0x02)] {
            let market = chain.market(perp);
            rpc.immutables_with_hook(mock::V1_HOOK);
            rpc.registration(perp);
            assert_eq!(market.immutables().await.unwrap().pool_id, mock::POOL_ID);
            assert_eq!(market.immutables().await.unwrap().tick_spacing, 30);
            assert_eq!(market.get_guard_hook_perp().await.unwrap(), perp);
            rpc.response(&Vec::<Log>::new());
            assert!(
                chain
                    .history()
                    .market_events(perp, 0, Some(0))
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                rpc.is_drained(),
                "one registration check per market, then the cache"
            );
        }
    }

    /// A hook that is not the chain's guard hook is an unknown build:
    /// refused after the pool key with nothing cached, so the next call
    /// asks again. A hookless pool is one, and
    /// a real chain's hook is unknown on the mock.
    #[tokio::test]
    async fn an_unknown_hook_is_refused_after_the_pool_key() {
        let (chain, rpc) = mock::chain();
        let market = chain.market(mock::PERP);
        for hook in [
            Address::repeat_byte(0x0e),
            Address::ZERO,
            ChainDeployments::ARBITRUM.v1_perp_guard_hook,
        ] {
            rpc.call::<Perp::poolKeyCall>(&mock::pool_key_with_hook(30, hook));
            let err = market.immutables().await.unwrap_err();
            assert!(
                matches!(
                    err,
                    PerpCityError::Contract(ContractError::UnknownBuild { perp, hook: named })
                        if perp == mock::PERP && named == hook
                ),
                "{err}"
            );
            assert!(!err.is_transient());
            assert!(rpc.is_drained(), "one read, nothing cached");
        }
        rpc.immutables();
        assert_eq!(market.immutables().await.unwrap().pool_id, mock::POOL_ID);
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn an_unregistered_market_cannot_receive_an_allowance() {
        let (client, rpc) = mock::client();
        for registered in [Address::ZERO, Address::repeat_byte(0x99)] {
            rpc.immutables_with_hook(mock::V1_HOOK);
            rpc.registration(registered);
            let error = client.ensure_approval(U256::ONE).await.unwrap_err();
            assert!(matches!(
                error,
                PerpCityError::Contract(ContractError::UnknownBuild { .. })
            ));
            assert!(!error.is_transient());
        }
        assert!(rpc.is_drained());
        assert_eq!(
            rpc.selectors(),
            [
                Perp::poolKeyCall::SELECTOR,
                PerpGuardHook::perpsCall::SELECTOR
            ]
            .repeat(2)
        );
    }

    #[tokio::test]
    async fn approval_checks_the_pinned_implementation_only_when_increasing_allowance() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<IERC20::allowanceCall>(&U256::ONE);
        assert_eq!(client.ensure_approval(U256::ONE).await.unwrap(), None);
        assert!(rpc.storage_blocks().is_empty());

        let actual = Address::repeat_byte(0xee);
        let expected = client.chain().deployments().v1_perp_impl;
        rpc.call::<IERC20::allowanceCall>(&U256::ZERO);
        let hash = rpc.block(42, 500);
        rpc.storage(actual.into_word().into());
        let error = client.ensure_approval(U256::ONE).await.unwrap_err();
        assert!(
            matches!(error, PerpCityError::Contract(ContractError::UnexpectedImplementation {
            perp: mock::PERP, block: 42, expected: e, actual: a,
        }) if e == expected && a == actual)
        );
        assert!(!error.is_transient());
        assert_eq!(rpc.storage_blocks(), [BlockId::hash(hash)]);
        assert!(rpc.sent().is_empty());
        assert!(rpc.is_drained());
    }

    /// The tape addresses resolve the build before the modules, so an
    /// unknown build is refused after the pool key alone and no `modules()`
    /// request can fail first and hide it.
    #[tokio::test]
    async fn tape_addresses_refuse_an_unknown_build_before_the_modules() {
        let (chain, rpc) = mock::chain();
        rpc.call::<Perp::poolKeyCall>(&mock::pool_key_with_hook(30, Address::repeat_byte(0x0e)));
        let err = chain.market(mock::PERP).tape_addresses().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::UnknownBuild { .. })
            ),
            "{err}"
        );
        assert!(rpc.is_drained(), "poolKey only, no modules");
    }

    /// A market's tape addresses name the controller it routes payouts
    /// through; a market without one has none to scan.
    #[tokio::test]
    async fn a_market_s_tape_addresses_carry_its_controller() {
        let controller = Address::repeat_byte(0xc7);
        for (stored, expected) in [(controller, Some(controller)), (Address::ZERO, None)] {
            let (chain, rpc) = mock::chain();
            rpc.immutables();
            rpc.block(1, 1000);
            rpc.aggregate(
                0,
                [
                    mock::returns::<Perp::modulesCall>(&mock::modules()),
                    mock::returns::<Perp::withdrawalControllerCall>(&stored),
                ],
            );
            rpc.response(&[mined_event_log(
                &Perp::Initialized { version: 1 },
                mock::PERP,
                1,
                0,
                Some(1000),
            )]);
            let addresses = chain.market(mock::PERP).tape_addresses().await.unwrap();
            assert_eq!(addresses.withdrawal_controller, expected);
            assert_eq!(
                (addresses.perp, addresses.beacon),
                (mock::PERP, mock::BEACON)
            );
            assert_eq!(addresses.pool_id, mock::POOL_ID);
            assert_eq!(
                addresses.emitters().count(),
                2 + usize::from(expected.is_some())
            );
            assert!(rpc.is_drained());
        }
    }

    #[tokio::test]
    async fn a_cold_inventory_recovers_the_first_beacon_from_factory_creation() {
        let (chain, rpc) = mock::chain();
        let market = chain.market(mock::PERP);
        let new_beacon = Address::repeat_byte(0xb7);
        let controller = Address::repeat_byte(0xc7);
        let mut modules = mock::modules();
        modules.beacon = new_beacon;
        rpc.immutables();
        rpc.block(10, 1000);
        rpc.aggregate(
            0,
            [
                mock::returns::<Perp::modulesCall>(&modules),
                mock::returns::<Perp::withdrawalControllerCall>(&controller),
            ],
        );
        rpc.response(&[
            mined_event_log(
                &Perp::Initialized { version: 1 },
                mock::PERP,
                8,
                1,
                Some(998),
            ),
            mined_event_log(
                &Perp::SetBeacon { beacon: new_beacon },
                mock::PERP,
                9,
                3,
                Some(999),
            ),
        ]);
        rpc.response(&[
            mined_event_log(
                &WithdrawalController::ControllerInitialized {
                    perp: mock::PERP,
                    capacity: 0,
                    refillPerSecond: 0,
                    challengeWindow: Default::default(),
                },
                controller,
                8,
                2,
                Some(998),
            ),
            mined_event_log(
                &PerpFactory::PerpCreated {
                    perp: mock::PERP,
                    poolId: mock::POOL_ID,
                    modules: mock::modules(),
                    initialIndex: U256::ZERO,
                    emaWindow: Default::default(),
                    latency: 0,
                    protocolFee: U256::ZERO,
                    sqrtPriceX96: Default::default(),
                    tick: Default::default(),
                    owner: Address::ZERO,
                },
                chain.deployments().v1_perp_factory,
                8,
                3,
                Some(998),
            ),
        ]);
        let inventory = market.tape_addresses().await.unwrap();
        assert_eq!(inventory.beacon, new_beacon);
        assert_eq!(
            inventory.beacon_history.at(ChainPoint {
                block: 8,
                log_index: 0
            }),
            None
        );
        assert_eq!(
            inventory.beacon_history.at(ChainPoint {
                block: 9,
                log_index: 2
            }),
            Some(mock::BEACON)
        );
        assert_eq!(
            inventory.beacon_history.at(ChainPoint {
                block: 9,
                log_index: 3
            }),
            Some(new_beacon)
        );
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn a_cached_inventory_only_scans_the_new_canonical_blocks() {
        let (chain, rpc) = mock::chain();
        rpc.immutables();
        let market = chain.market(mock::PERP);
        let old = Address::repeat_byte(0x55);
        let current = Address::repeat_byte(0x66);
        let configuration = |controller| {
            rpc.aggregate(
                0,
                [
                    mock::returns::<Perp::modulesCall>(&mock::modules()),
                    mock::returns::<Perp::withdrawalControllerCall>(&controller),
                ],
            );
        };
        let first = rpc.block(10, 1000);
        configuration(old);
        rpc.response(&[mined_event_log(
            &Perp::Initialized { version: 1 },
            mock::PERP,
            8,
            2,
            Some(999),
        )]);
        let inventory = market.tape_addresses().await.unwrap();
        assert_eq!(inventory.controller_starts[&old].block, 8);
        rpc.block(10, 1000);
        assert_eq!(market.tape_addresses().await.unwrap(), inventory);

        let mut next = mock::block(11, 1001);
        next.header.inner.parent_hash = first;
        rpc.response(&next);
        configuration(current);
        rpc.response(&[mined_event_log(
            &Perp::SetWithdrawalController {
                controller: current,
            },
            mock::PERP,
            11,
            1,
            Some(1001),
        )]);
        let inventory = market.tape_addresses().await.unwrap();
        assert_eq!(inventory.withdrawal_controller, Some(current));
        assert_eq!(inventory.controller_starts[&old].block, 8);
        assert_eq!(inventory.controller_starts[&current].block, 11);
        let scans = rpc.params("eth_getLogs");
        assert_eq!(scans.len(), 2);
        assert_eq!(scans[1][0]["fromBlock"], "0xb");
        assert_eq!(scans[1][0]["toBlock"], "0xb");
        assert!(rpc.is_drained());
    }

    /// A cold inventory scans from the deployment's factory block, and a
    /// provider behind the kept inventory's block gets it unread.
    #[tokio::test]
    async fn a_cold_inventory_starts_at_the_factory_block_and_outlives_a_lagging_provider() {
        let (mocked, _) = mock::chain();
        let deployments = ChainDeployments {
            v1_perp_factory_block: 5,
            ..*mocked.deployments()
        };
        let (client, rpc) = mock::client_on(deployments, mocked.chain_id());
        let market = client.market();
        rpc.immutables();
        rpc.block(10, 1000);
        rpc.aggregate(
            0,
            [
                mock::returns::<Perp::modulesCall>(&mock::modules()),
                mock::returns::<Perp::withdrawalControllerCall>(&Address::ZERO),
            ],
        );
        rpc.response(&[mined_event_log(
            &Perp::Initialized { version: 1 },
            mock::PERP,
            8,
            0,
            Some(998),
        )]);
        let inventory = market.tape_addresses().await.unwrap();
        let scans = rpc.params("eth_getLogs");
        assert_eq!(scans[0][0]["fromBlock"], "0x5");
        assert_eq!(scans[0][0]["toBlock"], "0xa");

        rpc.block(9, 999);
        assert_eq!(market.tape_addresses().await.unwrap(), inventory);
        assert_eq!(rpc.params("eth_getLogs").len(), 1, "nothing rescanned");
        assert!(rpc.is_drained());
    }

    /// The three-way pool id check on a deployed `v1.0.0` market (the one
    /// the Sepolia `v1.0.0` factory created): the id the immutables cache is
    /// the market's `poolId()`, and that is the keccak of its `poolKey()`.
    /// A crate test, because the cached record is crate-private.
    #[tokio::test]
    #[ignore = "network: reads a v1.0.0 market on Arbitrum Sepolia"]
    async fn a_live_v1_market_caches_its_pool_id() {
        let perp = address!("63da3c7589964e7cddb10db51797c0098428d854");
        let url = std::env::var("SEPOLIA_FORK_URL")
            .unwrap_or_else(|_| "https://sepolia-rollup.arbitrum.io/rpc".to_string());
        let transport = HftTransport::new(
            TransportConfig::builder()
                .shared_endpoint(&url)
                .build()
                .unwrap(),
        )
        .unwrap();
        let chain = ChainReader::arbitrum_sepolia(transport)
            .checked()
            .await
            .unwrap();
        let cached = chain.market(perp).immutables().await.unwrap();
        let market = Perp::new(perp, chain.provider());
        let key = market.poolKey().call().await.unwrap();
        let pool_id = market.poolId().call().await.unwrap();
        assert_eq!(cached.pool_id, pool_id, "immutables() derives poolId()");
        assert_eq!(pool_id, keccak256(key.abi_encode()));
        assert_eq!(cached.tick_spacing, key.tickSpacing.as_i32());
    }

    /// A taker: the size from its row, then the call by amount. A short
    /// taker's amount is its perp delta's magnitude.
    #[tokio::test]
    async fn a_taker_liquidation_reads_the_size_then_liquidates_by_amount() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<Perp::positionsCall>(&mock::position_with(-2_500_000, 3_000_000, 1_000_000, 0));
        let calldata = client
            .market()
            .liquidation_calldata(PositionRole::Taker, U256::from(7u8), RECIPIENT)
            .await
            .unwrap();
        assert_eq!(
            calldata,
            Bytes::from(
                Perp::liquidateTakerCall {
                    posId: U256::from(7u8),
                    liquidationFeeRecipient: RECIPIENT,
                    perpAmount: 2_500_000,
                }
                .abi_encode()
            )
        );
        assert_eq!(
            rpc.selectors(),
            [
                Perp::poolKeyCall::SELECTOR,
                PerpGuardHook::perpsCall::SELECTOR,
                Perp::positionsCall::SELECTOR
            ]
        );
        assert!(rpc.is_drained());
    }

    /// A maker: the liquidity from its `makerDetails`.
    #[tokio::test]
    async fn a_maker_liquidation_reads_the_liquidity_then_liquidates_by_amount() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<Perp::makerDetailsCall>(&mock::maker(38_700, 39_540, 335_000_000));
        let calldata = client
            .market()
            .liquidation_calldata(PositionRole::Maker, U256::from(1u8), RECIPIENT)
            .await
            .unwrap();
        assert_eq!(
            calldata,
            Bytes::from(
                Perp::liquidateMakerCall {
                    posId: U256::from(1u8),
                    liquidationFeeRecipient: RECIPIENT,
                    liquidityAmount: 335_000_000,
                }
                .abi_encode()
            )
        );
        assert!(rpc.is_drained());
    }

    /// A closed taker has a zero row, and a position that is gone or not a
    /// maker has no liquidity: named, and no call is built.
    #[tokio::test]
    async fn a_zero_size_liquidation_is_refused() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<Perp::positionsCall>(&mock::position(0));
        rpc.call::<Perp::makerDetailsCall>(&mock::maker(-60, 60, 0));
        for role in [PositionRole::Taker, PositionRole::Maker] {
            let err = client
                .market()
                .liquidation_calldata(role, U256::from(2u8), RECIPIENT)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    PerpCityError::Contract(ContractError::PositionNotFound { pos_id })
                        if pos_id == U256::from(2u8)
                ),
                "{err}"
            );
        }
        assert!(rpc.is_drained());
    }

    /// Only a positive registration can satisfy later requests from the cache.
    #[tokio::test]
    async fn a_market_reads_its_perp_from_the_guard_hook() {
        for stored in [mock::PERP, Address::ZERO, Address::repeat_byte(0x0c)] {
            let (chain, rpc) = mock::chain();
            let market = chain.market(mock::PERP);
            rpc.immutables_with_hook(mock::V1_HOOK);
            rpc.call::<PerpGuardHook::perpsCall>(&stored);
            assert_eq!(market.get_guard_hook_perp().await.unwrap(), stored);
            if stored == mock::PERP {
                assert_eq!(market.get_guard_hook_perp().await.unwrap(), stored);
            }
            let (calls, routes) = (rpc.calls(), rpc.call_routes());
            let asked = PerpGuardHook::perpsCall::abi_decode(calls.last().unwrap()).unwrap();
            assert_eq!(asked.poolId, mock::POOL_ID);
            assert_eq!(routes.last().unwrap().1, Some(mock::V1_HOOK));
            assert!(rpc.is_drained(), "poolKey once, then perps");
        }
    }

    /// A node that fails the hook read without an execution answer is a
    /// transient failure, not a market with no perp.
    #[tokio::test]
    async fn a_failed_guard_hook_read_is_transient() {
        let (chain, rpc) = mock::chain();
        rpc.immutables_with_hook(mock::V1_HOOK);
        rpc.fails("upstream unavailable");
        let market = chain.market(mock::PERP);
        let err = market.get_guard_hook_perp().await.unwrap_err();
        assert!(err.is_transient(), "{err}");
        assert!(rpc.is_drained());
    }
}
