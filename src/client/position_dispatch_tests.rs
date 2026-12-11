//! The position reads' dispatch on each real chain: the pool key's hook
//! against [`ChainDeployments::ARBITRUM`] on chain 42161 and
//! [`ChainDeployments::ARBITRUM_SEPOLIA`] on 421614. A registered market
//! reads the rows and `positionOwner`; any other hook, the other chain's
//! and the zero hook included, is `UnknownBuild` with nothing read after
//! the pool key.

use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

use crate::contracts::v1::{Perp, PerpGuardHook};
use crate::errors::{ContractError, PerpCityError, Result};
use crate::math::range::{MakerBand, TickRange};
use crate::units::{LUnits, UsdcAtoms};

use super::mock::{self, Rpc, ok_row, returns};
use super::state::PositionRow;
use super::{
    ARBITRUM_CHAIN_ID, ARBITRUM_SEPOLIA_CHAIN_ID, ChainDeployments, MarketReader, PerpClient,
};

const HOLDER: Address = Address::repeat_byte(0xaa);
const ID: U256 = U256::ONE;
const MARGIN: u128 = 5_000_000;
const TIMESTAMP: u64 = 1_700_000_000;

fn position() -> Vec<u8> {
    returns::<Perp::positionsCall>(&mock::position_with(-400_000, 9_000_000, MARGIN, 0))
}

fn owner() -> Vec<u8> {
    returns::<Perp::positionOwnerCall>(&HOLDER)
}

fn maker() -> Vec<u8> {
    returns::<Perp::makerDetailsCall>(&mock::maker(-600, 1_200, 7))
}

fn check_row(row: PositionRow) {
    assert_eq!(row.margin, UsdcAtoms::new(MARGIN));
}

/// Every position read that is refused for a build the crate does not serve.
#[derive(Debug, Clone, Copy)]
enum Read {
    GetPosition,
    GetPositionsByOwner,
    Position,
    Positions,
    Owners,
    MakerBand,
    MakerBands,
}

impl Read {
    const ALL: [Self; 7] = [
        Self::GetPosition,
        Self::GetPositionsByOwner,
        Self::Position,
        Self::Positions,
        Self::Owners,
        Self::MakerBand,
        Self::MakerBands,
    ];

    fn is_pinned(self) -> bool {
        !matches!(self, Self::GetPosition | Self::GetPositionsByOwner)
    }

    /// The answers to the read's own calls.
    fn answer(self, rpc: &Rpc) {
        match self {
            Self::GetPosition | Self::Position | Self::Positions => {
                rpc.aggregate3(vec![ok_row(position()), ok_row(owner())])
            }
            Self::GetPositionsByOwner => {
                rpc.block(92, TIMESTAMP);
                rpc.call::<Perp::nextPosIdCall>(&U256::from(2u8));
                rpc.aggregate3(vec![ok_row(owner())]);
            }
            Self::Owners => rpc.aggregate3(vec![ok_row(owner())]),
            Self::MakerBand => rpc.raw(&maker()),
            Self::MakerBands => rpc.aggregate3(vec![ok_row(maker())]),
        }
    }

    /// The selectors of the read's own calls.
    fn selectors(self) -> Vec<[u8; 4]> {
        match self {
            Self::GetPosition | Self::Position | Self::Positions => vec![
                Perp::positionsCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
            ],
            Self::GetPositionsByOwner => vec![
                Perp::nextPosIdCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
            ],
            Self::Owners => vec![Perp::positionOwnerCall::SELECTOR],
            Self::MakerBand | Self::MakerBands => vec![Perp::makerDetailsCall::SELECTOR],
        }
    }

    /// Runs the read for [`ID`]; each id's outcome, its value checked
    /// when it is a value.
    async fn run(self, market: &MarketReader) -> Vec<Result<()>> {
        let state = if self.is_pinned() {
            Some(market.state_at(92).await.unwrap())
        } else {
            None
        };
        let state = || state.as_ref().unwrap();
        let band = Some(MakerBand::new(
            TickRange::new(-600, 1_200).unwrap(),
            LUnits::new(7),
        ));
        match self {
            Self::GetPosition => {
                vec![market.get_position(ID).await.map(check_row)]
            }
            Self::GetPositionsByOwner => vec![
                market
                    .get_positions_by_owner(HOLDER)
                    .await
                    .map(|ids| assert_eq!(ids, [ID])),
            ],
            Self::Position => {
                vec![state().position(ID).await.map(|r| check_row(r.unwrap()))]
            }
            Self::Positions => state()
                .positions(&[ID])
                .await
                .into_iter()
                .map(|o| o.row.map(|r| check_row(r.unwrap())))
                .collect(),
            Self::Owners => state()
                .owners(&[ID])
                .await
                .into_iter()
                .map(|o| o.row.map(|holder| assert_eq!(holder, Some(HOLDER))))
                .collect(),
            Self::MakerBand => vec![state().maker_band(ID).await.map(|b| assert_eq!(b, band))],
            Self::MakerBands => state()
                .maker_bands(&[ID])
                .await
                .into_iter()
                .map(|o| o.row.map(|b| assert_eq!(b, band)))
                .collect(),
        }
    }
}

/// One chain's hook cases: each hook, and whether the chain serves it.
fn hook_cases(chain: &ChainDeployments, other: &ChainDeployments) -> [(Address, bool); 4] {
    [
        (chain.v1_perp_guard_hook, true),
        (other.v1_perp_guard_hook, false),
        (Address::ZERO, false),
        (Address::repeat_byte(0x0e), false),
    ]
}

/// Builds a client on `chain`, names `hook` in the pool key, and runs
/// `read` on it: the rows for the chain's own guard hook, and for any
/// other hook the typed refusal after the pool key and no other call.
async fn check(chain: ChainDeployments, chain_id: u64, hook: Address, served: bool, read: Read) {
    let case = format!("chain {chain_id}, hook {hook}, {read:?}");
    let (client, rpc): (PerpClient, Rpc) = mock::client_on(chain, chain_id);
    if read.is_pinned() {
        rpc.block(92, TIMESTAMP);
    }
    rpc.call::<Perp::poolKeyCall>(&mock::pool_key_with_hook(30, hook));
    if served {
        rpc.registration(mock::PERP);
        read.answer(&rpc);
    }

    let outcomes = read.run(client.market()).await;
    assert_eq!(outcomes.len(), 1, "{case}");
    let mut expected = vec![Perp::poolKeyCall::SELECTOR];
    if served {
        for outcome in &outcomes {
            assert!(outcome.is_ok(), "{case}: {outcome:?}");
        }
        expected.push(PerpGuardHook::perpsCall::SELECTOR);
        expected.extend(read.selectors());
    } else {
        for outcome in outcomes {
            assert!(
                matches!(
                    outcome,
                    Err(PerpCityError::Contract(ContractError::UnknownBuild { perp, hook: named }))
                        if perp == mock::PERP && named == hook
                ),
                "{case}: {outcome:?}"
            );
        }
    }
    assert_eq!(rpc.selectors(), expected, "{case}");
    assert!(rpc.is_drained(), "{case}");
}

#[tokio::test]
async fn every_position_read_is_served_for_the_chain_s_own_hook_alone() {
    let one = ChainDeployments::ARBITRUM;
    let sepolia = ChainDeployments::ARBITRUM_SEPOLIA;
    for (chain, chain_id, other) in [
        (one, ARBITRUM_CHAIN_ID, sepolia),
        (sepolia, ARBITRUM_SEPOLIA_CHAIN_ID, one),
    ] {
        for (hook, served) in hook_cases(&chain, &other) {
            assert_eq!(chain.serves(hook), served, "chain {chain_id}, hook {hook}");
            for read in Read::ALL {
                check(chain, chain_id, hook, served, read).await;
            }
        }
    }
}
