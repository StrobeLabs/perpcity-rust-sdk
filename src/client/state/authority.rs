//! Block-pinned reads of who can change a `v1.0.0` market and what it has
//! set aside: its authorities, its implementation, its fee fund and its
//! utilization band.

use alloy::primitives::{Address, FixedBytes, U256, b256};
use alloy::sol_types::SolCall;
use serde::{Deserialize, Serialize};

use crate::contracts::v1;
use crate::errors::Result;
use crate::units::{SqrtPrice, UsdcAtoms};

use super::{StateAt, pinned_read_error};

/// The ERC-1967 implementation slot:
/// `keccak256("eip1967.proxy.implementation") - 1`.
const IMPLEMENTATION_SLOT: U256 = U256::from_be_bytes(
    b256!("360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc").0,
);

/// Who holds each power over a `v1.0.0` market at one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct V1Authority {
    /// The owner: immediate actions (the EMA window, the latency, the TVL
    /// cap, donation permissions, creator fees), the guardian of the
    /// withdrawal controller, and the upgrade unless it is abdicated.
    pub owner: Address,
    /// The governor, meant to be a timelock: the modules, the withdrawal
    /// controller, abdications.
    pub governor: Address,
    /// The contract that says who may collect protocol fees.
    pub protocol_fee_manager: Address,
    /// The controller payouts are routed through, or `None`.
    pub withdrawal_controller: Option<Address>,
    /// Whether anyone may donate, or only the owner.
    pub permissionless_donations: bool,
    /// Whether `upgradeToAndCall` is abdicated. Until it is, the owner can
    /// replace the implementation, and the market then need not be the
    /// build this crate binds.
    pub upgrades_abdicated: bool,
}

/// The finalized fee balances and the insurance reserve (`feeFund()`),
/// held apart from active collateral.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct V1FeeFund {
    /// The reserve that covers realized losses.
    pub insurance: UsdcAtoms,
    /// What the creator can collect.
    pub creator_fees: UsdcAtoms,
    /// What the protocol can collect.
    pub protocol_fees: UsdcAtoms,
}

impl StateAt {
    /// Who holds each power over the market at this block, in one
    /// multicall.
    pub async fn authority(&self) -> Result<V1Authority> {
        self.served().await?;
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        let upgrade = FixedBytes::from(v1::Perp::upgradeToAndCallCall::SELECTOR);
        let (owner, governor, protocol_fee_manager, controller, donations, upgrades_abdicated) =
            self.market
                .chain
                .multicall_at(self.id())
                .add(perp.owner())
                .add(perp.governor())
                .add(perp.protocolFeeManager())
                .add(perp.withdrawalController())
                .add(perp.permissionlessDonationsEnabled())
                .add(perp.abdicated(upgrade))
                .aggregate()
                .await
                .map_err(|e| self.multicall_read_error(e))?;
        Ok(V1Authority {
            owner,
            governor,
            protocol_fee_manager,
            withdrawal_controller: (!controller.is_zero()).then_some(controller),
            permissionless_donations: donations,
            upgrades_abdicated,
        })
    }

    /// Whether the governor has permanently disabled the function
    /// `selector` names (`abdicated(bytes4)`).
    pub async fn abdicated(&self, selector: FixedBytes<4>) -> Result<bool> {
        self.served().await?;
        v1::Perp::new(self.market.perp, self.market.chain.provider())
            .abdicated(selector)
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))
    }

    /// The implementation the market's proxy runs at this block, from its
    /// ERC-1967 slot. A market is created on the factory's implementation
    /// of the time; the owner can replace it unless the upgrade is
    /// abdicated ([`V1Authority::upgrades_abdicated`]).
    pub async fn implementation(&self) -> Result<Address> {
        self.served().await?;
        let word = self
            .market
            .chain
            .storage_word_at(
                self.market.perp,
                IMPLEMENTATION_SLOT,
                self.id(),
                "the proxy's implementation slot",
            )
            .await
            .map_err(|e| pinned_read_error(e, self.block().number))?;
        Ok(Address::from_word(word.into()))
    }

    /// The finalized fees and the insurance reserve at this block.
    pub async fn fee_fund(&self) -> Result<V1FeeFund> {
        self.served().await?;
        let fund = v1::Perp::new(self.market.perp, self.market.chain.provider())
            .feeFund()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        Ok(V1FeeFund {
            insurance: UsdcAtoms::new(fund.insurance.to::<u128>()),
            creator_fees: UsdcAtoms::new(fund.creatorFees.to::<u128>()),
            protocol_fees: UsdcAtoms::new(fund.protocolFees.to::<u128>()),
        })
    }

    /// The cached strict sqrt-price band utilization capacity is counted
    /// inside (`utilizationBand()`), lower then upper.
    pub async fn utilization_band(&self) -> Result<(SqrtPrice, SqrtPrice)> {
        self.served().await?;
        let band = v1::Perp::new(self.market.perp, self.market.chain.provider())
            .utilizationBand()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        Ok((
            SqrtPrice::from_x96(U256::from(band.lower)),
            SqrtPrice::from_x96(U256::from(band.upper)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address, FixedBytes, U256, Uint, keccak256};
    use alloy::providers::bindings::IMulticall3 as Multicall;
    use alloy::sol_types::SolCall;

    use super::IMPLEMENTATION_SLOT;
    use crate::client::mock;
    use crate::contracts::v1;
    use crate::units::UsdcAtoms;

    #[test]
    fn the_implementation_slot_is_eip_1967_s() {
        let slot = U256::from_be_bytes(keccak256("eip1967.proxy.implementation").0) - U256::ONE;
        assert_eq!(IMPLEMENTATION_SLOT, slot);
    }

    /// The authority read asks whether the upgrade itself is abdicated,
    /// and a zero controller is no controller.
    #[tokio::test]
    async fn the_authority_names_each_power_and_whether_upgrades_remain() {
        let (client, rpc) = mock::client();
        rpc.block(92, 1_000);
        let state = client.market().state_at(92).await.unwrap();
        rpc.immutables();
        let (owner, governor, manager) = (
            Address::repeat_byte(0x01),
            Address::repeat_byte(0x02),
            Address::repeat_byte(0x03),
        );
        rpc.aggregate(
            92,
            [
                mock::returns::<v1::Perp::ownerCall>(&owner),
                mock::returns::<v1::Perp::governorCall>(&governor),
                mock::returns::<v1::Perp::protocolFeeManagerCall>(&manager),
                mock::returns::<v1::Perp::withdrawalControllerCall>(&Address::ZERO),
                mock::returns::<v1::Perp::permissionlessDonationsEnabledCall>(&true),
                mock::returns::<v1::Perp::abdicatedCall>(&false),
            ],
        );
        let authority = state.authority().await.unwrap();
        assert_eq!(
            (
                authority.owner,
                authority.governor,
                authority.protocol_fee_manager
            ),
            (owner, governor, manager)
        );
        assert_eq!(authority.withdrawal_controller, None);
        assert!(authority.permissionless_donations);
        assert!(!authority.upgrades_abdicated);
        let batch = Multicall::aggregateCall::abi_decode(rpc.calls().last().unwrap())
            .unwrap()
            .calls;
        let asked = v1::Perp::abdicatedCall::abi_decode(&batch[5].callData).unwrap();
        assert_eq!(
            asked.selector,
            FixedBytes::from(v1::Perp::upgradeToAndCallCall::SELECTOR)
        );

        let implementation = Address::repeat_byte(0x1a);
        rpc.storage(U256::from_be_bytes(implementation.into_word().0));
        assert_eq!(state.implementation().await.unwrap(), implementation);
        assert_eq!(rpc.slots(), [IMPLEMENTATION_SLOT]);

        rpc.call::<v1::Perp::feeFundCall>(&v1::FeeFund {
            insurance: Uint::from(5u8),
            creatorFees: Uint::from(6u8),
            protocolFees: Uint::from(7u8),
        });
        let fund = state.fee_fund().await.unwrap();
        assert_eq!(
            (fund.insurance, fund.creator_fees, fund.protocol_fees),
            (UsdcAtoms::new(5), UsdcAtoms::new(6), UsdcAtoms::new(7))
        );
        assert!(rpc.is_drained());
    }
}
