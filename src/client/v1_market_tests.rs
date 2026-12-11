//! The market reads against a mocked node, on each chain's deployments:
//! the market is read in its own shapes (`emaWindow()`, the module-asked
//! mark, slot 23, the five-argument bounds, the close capacity, the
//! eight-word cumulatives, the fees module's own views), and an unknown
//! build is refused before any market view is read.

use alloy::primitives::{Address, B256, I256, Signed, U256, Uint};
use alloy::providers::bindings::IMulticall3 as Multicall;
use alloy::sol_types::SolCall;

use crate::constants::{
    SNAPSHOT_BLOCK_LAG, V1_MAX_SWAP_SQRT_PRICE_X96, V1_MIN_SWAP_SQRT_PRICE_X96,
};
use crate::contracts::{IPoolManagerState, v1};
use crate::errors::{ContractError, PerpCityError};
use crate::math::capacity::Capacity;
use crate::math::pricing::{PricePair, calculate_emas};
use crate::units::{
    Earnings, FeeGrowth, Funding, FundingCorrection, FundingPerSqrtPriceX192, PerSide, PerpAtoms,
    Price, Ratio, Side, SqrtPrice,
};

use super::mock::{self, BEACON, Rpc, e6, returns, x96};
use super::queries::Fees;
use super::state::StateAt;
use super::{ARBITRUM_CHAIN_ID, ARBITRUM_SEPOLIA_CHAIN_ID, ChainDeployments};

const CHAINS: [(ChainDeployments, u64); 2] = [
    (ChainDeployments::ARBITRUM, ARBITRUM_CHAIN_ID),
    (
        ChainDeployments::ARBITRUM_SEPOLIA,
        ARBITRUM_SEPOLIA_CHAIN_ID,
    ),
];

fn immutables(rpc: &Rpc, chain: ChainDeployments) {
    rpc.immutables_with_hook(chain.v1_perp_guard_hook);
    rpc.registration(mock::PERP);
}

/// The handle's block time.
const NOW: u64 = 1_700_000_600;
/// The market's last touch, one window before [`NOW`].
const TOUCHED: u64 = 1_700_000_000;
/// The market's EMA window.
const WINDOW: u32 = 600;
/// A hook no deployment names.
const UNKNOWN_HOOK: Address = Address::repeat_byte(0x0e);

/// The stored pair, the spots, and the pricing module's answer: an answer
/// no rule over these inputs gives, so a read that took it is the read
/// that asked.
fn stored() -> PricePair {
    PricePair {
        amm: x96(51, 0).to::<u128>(),
        index: x96(50, 0).to::<u128>(),
    }
}
fn pool_price() -> U256 {
    x96(52, 0)
}
fn index() -> U256 {
    x96(55, 0)
}
fn module_mark() -> U256 {
    x96(56, 0) + U256::from(7u8)
}

fn v1_pool_state() -> v1::Perp::poolStateReturn {
    v1::Perp::poolStateReturn {
        tick: Signed::ZERO,
        sqrtPrice: Uint::from(1u8) << 96,
        ammPrice: pool_price(),
        liquidity: 0,
    }
}

fn v1_rates() -> v1::Rates {
    v1::Rates {
        fundingPerDay: Signed::ZERO,
        longUtilFeePerDay: 0,
        shortUtilFeePerDay: 0,
        lastTouch: Uint::from(TOUCHED),
        lastMark: x96(50, 0),
    }
}

/// A handle at block 92, [`NOW`].
async fn handle(chain: ChainDeployments, chain_id: u64) -> (StateAt, Rpc) {
    let (client, rpc) = mock::client_on(chain, chain_id);
    rpc.block(92, NOW);
    let state = client.market().state_at(92).await.unwrap();
    (state, rpc)
}

/// The immutables of a market whose hook no deployment names.
fn unknown_build(rpc: &Rpc) {
    rpc.call::<v1::Perp::poolKeyCall>(&mock::pool_key_with_hook(30, UNKNOWN_HOOK));
}

fn is_unknown_build(err: &PerpCityError) -> bool {
    matches!(
        err,
        PerpCityError::Contract(ContractError::UnknownBuild { hook, .. }) if *hook == UNKNOWN_HOOK
    )
}

/// A `v1.0.0` market's mark reads after the views multicall: the
/// market's accepted index, the slot-23 word, then the module's answer.
fn v1_mark_answers(rpc: &Rpc, block: u64) {
    rpc.aggregate(
        block,
        [
            returns::<v1::Perp::modulesCall>(&mock::modules()),
            returns::<v1::Perp::poolStateCall>(&v1_pool_state()),
            returns::<v1::Perp::ratesCall>(&v1_rates()),
            returns::<v1::Perp::emaWindowCall>(&e6(WINDOW)),
        ],
    );
    rpc.aggregate3(vec![mock::ok_row(
        returns::<v1::Perp::readBeaconIndexCall>(&index().to::<u128>()),
    )]);
    rpc.storage(mock::emas_word(stored().amm, stored().index));
    rpc.call::<v1::IPricing::fairPriceCall>(&module_mark());
}

/// The pair the contract advances to [`NOW`] from the stored one.
fn advanced() -> PricePair {
    let spot = PricePair::try_from_x96(pool_price(), index()).unwrap();
    calculate_emas(stored(), spot, TOUCHED, NOW, u64::from(WINDOW)).unwrap()
}

/// The selector of every `eth_call`, and of every call inside a
/// Multicall3 `aggregate` in its place, in order.
fn selectors(rpc: &Rpc) -> Vec<[u8; 4]> {
    let first4 = |data: &[u8]| -> [u8; 4] { data[..4].try_into().unwrap() };
    rpc.calls()
        .iter()
        .flat_map(
            |calldata| match Multicall::aggregateCall::abi_decode(calldata) {
                Ok(batch) => batch
                    .calls
                    .iter()
                    .map(|call| first4(&call.callData))
                    .collect(),
                Err(_) => vec![first4(calldata)],
            },
        )
        .collect()
}

/// The decoded calldata of the last `eth_call` of `C`'s selector.
fn last_call<C: SolCall>(rpc: &Rpc) -> C {
    let calldata = rpc
        .calls()
        .into_iter()
        .rev()
        .find(|c| c.starts_with(&C::SELECTOR))
        .expect("the call was asked");
    C::abi_decode(&calldata).unwrap()
}

// ── The mark (rows 11, 18, 19, 52) ────────────────────────────────────

/// A `v1.0.0` market's mark: `emaWindow()` in the views, the EMAs from
/// slot 23 advanced to the block, and the price the pricing module gives
/// for them, not a port of either rule.
#[tokio::test]
async fn a_v1_mark_is_the_pricing_modules_answer_for_the_advanced_emas() {
    for (chain, chain_id) in CHAINS {
        let (state, rpc) = handle(chain, chain_id).await;
        immutables(&rpc, chain);
        v1_mark_answers(&rpc, 92);

        let mark = state.mark().await.unwrap();
        assert_eq!(mark.block, state.block());
        assert_eq!(mark.pool_price, Price::from_x96(pool_price()));
        assert_eq!(mark.index, Price::from_x96(index()));
        assert_eq!(mark.emas, advanced());
        assert_ne!(mark.emas, stored(), "a window of time was advanced over");
        assert_eq!(mark.price, Price::from_x96(module_mark()));
        assert_eq!(mark.fair_price(), mark.price);
        assert_eq!(rpc.slots(), [U256::from(23u8)]);

        let asked = last_call::<v1::IPricing::fairPriceCall>(&rpc);
        assert_eq!(asked.ammPrice, pool_price());
        assert_eq!(asked.index, index());
        assert_eq!(asked.emaAmmPrice, U256::from(advanced().amm));
        assert_eq!(asked.emaIndex, U256::from(advanced().index));
        assert!(selectors(&rpc).contains(&v1::Perp::emaWindowCall::SELECTOR));
        assert!(
            rpc.is_drained(),
            "immutables, views, index, slot, fairPrice"
        );
    }
}

/// An unknown build is refused after its pool key, before any view; the
/// refusal is not cached, so each read asks the key again.
#[tokio::test]
async fn every_market_read_refuses_an_unknown_build() {
    for (chain, chain_id) in CHAINS {
        let (state, rpc) = handle(chain, chain_id).await;
        unknown_build(&rpc);
        assert!(is_unknown_build(&state.mark().await.unwrap_err()));
        unknown_build(&rpc);
        assert!(is_unknown_build(&state.emas().await.unwrap_err()));
        unknown_build(&rpc);
        assert!(is_unknown_build(&state.capacity().await.unwrap_err()));
        unknown_build(&rpc);
        assert!(is_unknown_build(&state.cumulatives().await.unwrap_err()));
        unknown_build(&rpc);
        assert!(is_unknown_build(&state.pool().await.unwrap_err()));
        unknown_build(&rpc);
        assert!(is_unknown_build(&state.beacon_index().await.unwrap_err()));
        unknown_build(&rpc);
        let market = state.market();
        assert!(is_unknown_build(&market.get_config().await.unwrap_err()));
        unknown_build(&rpc);
        assert!(is_unknown_build(&market.get_snapshot().await.unwrap_err()));
        assert!(rpc.is_drained(), "one pool key per read, nothing else");
        assert!(
            selectors(&rpc)
                .iter()
                .all(|s| *s == v1::Perp::poolKeyCall::SELECTOR)
        );
    }
}

// ── The stored EMAs (row 18) ──────────────────────────────────────────

/// The stored pair comes from slot 23, the touch from `rates()`.
#[tokio::test]
async fn emas_read_slot_23() {
    for (chain, chain_id) in CHAINS {
        let (state, rpc) = handle(chain, chain_id).await;
        immutables(&rpc, chain);
        rpc.call::<v1::Perp::ratesCall>(&v1_rates());
        rpc.storage(mock::emas_word(stored().amm, stored().index));

        let emas = state.emas().await.unwrap();
        assert_eq!(emas.pair().unwrap(), stored());
        assert_eq!(emas.last_touch, TOUCHED);
        assert_eq!(rpc.slots(), [U256::from(23u8)]);
        assert!(rpc.is_drained());
    }
}

// ── The pool and its bounds (rows 20, 21, 60) ─────────────────────────

/// A `v1.0.0` pool asks the price-impact module with the mark as its
/// fifth argument and stops at the build's own swap limits.
#[tokio::test]
async fn a_v1_pool_takes_the_five_argument_bounds_and_its_swap_limits() {
    for (chain, chain_id) in CHAINS {
        let (state, rpc) = handle(chain, chain_id).await;
        immutables(&rpc, chain);
        v1_mark_answers(&rpc, 92);
        let one = x96(1, 0);
        rpc.call::<v1::IPriceImpact::sqrtPriceBoundsCall>(
            &v1::IPriceImpact::sqrtPriceBoundsReturn {
                sqrtMin: one >> 1,
                sqrtMax: one << 1,
            },
        );
        rpc.call::<IPoolManagerState::extsload_1Call>(&vec![B256::ZERO; 36]);

        let pool = state.pool().await.unwrap();
        assert_eq!(
            (pool.protocol_sqrt_min, pool.protocol_sqrt_max),
            (
                SqrtPrice::from_x96(V1_MIN_SWAP_SQRT_PRICE_X96),
                SqrtPrice::from_x96(V1_MAX_SWAP_SQRT_PRICE_X96)
            )
        );
        assert_eq!(pool.impact_sqrt_min, SqrtPrice::from_x96(one >> 1));
        assert_eq!(pool.impact_sqrt_max, SqrtPrice::from_x96(one << 1));
        let asked = last_call::<v1::IPriceImpact::sqrtPriceBoundsCall>(&rpc);
        assert_eq!(asked.markPrice, module_mark());
        assert_eq!(asked.emaAmmPrice, U256::from(advanced().amm));
        assert!(rpc.is_drained());
    }
}

// ── Capacity (rows 22, 56) ────────────────────────────────────────────

/// A `v1.0.0` market's capacity batch carries the close depth, and its
/// utilization is the build's: full at no capacity, capped at 100%.
#[tokio::test]
async fn v1_capacity_carries_the_close_depth_and_the_capped_utilization() {
    for (chain, chain_id) in CHAINS {
        let (state, rpc) = handle(chain, chain_id).await;
        immutables(&rpc, chain);
        rpc.aggregate(
            92,
            [
                returns::<v1::Perp::capacityCall>(&v1::Capacity {
                    long: 0,
                    short: 400,
                }),
                returns::<v1::Perp::openInterestCall>(&v1::OpenInterest {
                    long: 300,
                    short: 500,
                }),
                returns::<v1::Perp::physicalCloseCapacityCall>(
                    &v1::Perp::physicalCloseCapacityReturn {
                        longClose: 900,
                        shortClose: 1_000,
                    },
                ),
            ],
        );

        let capacity = state.capacity().await.unwrap();
        assert_eq!(capacity.block, state.block());
        assert_eq!(
            capacity.close_capacity,
            Capacity::new(PerpAtoms::new(900), PerpAtoms::new(1_000))
        );
        assert_eq!(capacity.utilization_e6(Side::Long), 1_000_000);
        assert_eq!(capacity.utilization_e6(Side::Short), 1_000_000);
        assert_eq!(
            selectors(&rpc),
            [
                v1::Perp::poolKeyCall::SELECTOR,
                v1::PerpGuardHook::perpsCall::SELECTOR,
                v1::Perp::capacityCall::SELECTOR,
                v1::Perp::openInterestCall::SELECTOR,
                v1::Perp::physicalCloseCapacityCall::SELECTOR,
            ]
        );
        assert!(rpc.is_drained());
    }
}

// ── Cumulatives (row 17) ──────────────────────────────────────────────

/// The market's eight words become their own type.
#[tokio::test]
async fn cumulatives_are_the_eight_words() {
    for (chain, chain_id) in CHAINS {
        let (state, rpc) = handle(chain, chain_id).await;
        immutables(&rpc, chain);

        let words = v1::Cumulatives {
            fundingX96: I256::try_from(-7).unwrap(),
            fundingDivSqrtPX192: I256::try_from(11).unwrap(),
            lpFeeGrowthGlobalX128: U256::from(13u8),
            longUtilPaymentsX96: U256::from(17u8),
            shortUtilPaymentsX96: U256::from(19u8),
            longReserveUtilPaymentsX96: U256::from(23u8),
            shortReserveUtilPaymentsX96: U256::from(29u8),
            fundingCorrectionX128: I256::try_from(-31).unwrap(),
        };
        rpc.call::<v1::Perp::cumulativesCall>(&words);
        let read = state.cumulatives().await.unwrap();
        assert_eq!(read.funding, Funding::from_x96(I256::try_from(-7).unwrap()));
        assert_eq!(
            read.funding_div_sqrt_p,
            FundingPerSqrtPriceX192::from_x192(I256::try_from(11).unwrap())
        );
        assert_eq!(read.lp_fee_growth, FeeGrowth::from_x128(U256::from(13u8)));
        assert_eq!(
            read.util_payments,
            PerSide::new(
                Earnings::from_x96(U256::from(17u8)),
                Earnings::from_x96(U256::from(19u8))
            )
        );
        assert_eq!(
            read.reserve_util_payments,
            PerSide::new(
                Earnings::from_x96(U256::from(23u8)),
                Earnings::from_x96(U256::from(29u8))
            )
        );
        assert_eq!(
            read.funding_correction,
            FundingCorrection::from_x128(I256::try_from(-31).unwrap())
        );
        assert!(rpc.is_drained());
    }
}

// ── The beacon's index (row 23) ───────────────────────────────────────

/// A `v1.0.0` market's index read: the modules and the latency in one
/// batch, then the beacon's value and time.
#[tokio::test]
async fn the_beacon_index_carries_its_time_and_the_markets_latency() {
    for (chain, chain_id) in CHAINS {
        let (state, rpc) = handle(chain, chain_id).await;
        immutables(&rpc, chain);
        rpc.aggregate(
            92,
            [
                returns::<v1::Perp::modulesCall>(&mock::modules()),
                returns::<v1::Perp::latencyCall>(&3_600),
            ],
        );
        let observation = v1::IBeacon::indexReturn {
            index: index(),
            updatedAt: U256::from(NOW - 3_600),
        };
        rpc.call::<v1::IBeacon::indexCall>(&observation);

        let reading = state.beacon_index().await.unwrap();
        assert_eq!(reading.block, state.block());
        assert_eq!(reading.index, Price::from_x96(index()));
        assert_eq!(reading.updated_at, NOW - 3_600);
        assert_eq!(reading.latency, 3_600);
        assert!(!reading.is_stale_at(NOW), "exactly the latency is accepted");
        assert!(reading.is_stale_at(NOW + 1));
        assert_eq!(reading.accepted_until(), NOW);
        assert!(reading.is_in_domain());
        assert_eq!(
            rpc.selectors().last(),
            Some(&v1::IBeacon::indexCall::SELECTOR)
        );
        assert!(rpc.is_drained());
    }
}

// ── Configuration and the snapshot (rows 9, 10, 11) ───────────────────

/// The generic fee bounds and the taker margin ratios.
fn v1_fees_answers(rpc: &Rpc) {
    rpc.call::<v1::IFees::maxSwapFeeCall>(&U256::from(8_600u32));
    rpc.call::<v1::IFees::liqFeeCall>(&e6(5_000));
    rpc.call::<v1::IMarginRatios::takerMarginRatiosCall>(
        &v1::IMarginRatios::takerMarginRatiosReturn {
            init: e6(100_000),
            liq: e6(70_000),
            backstop: e6(40_000),
        },
    );
}

fn ratio(e6: u32) -> Ratio {
    Ratio::from_e6(e6).unwrap()
}

fn v1_fees() -> Fees {
    Fees {
        max_swap_fee: ratio(8_600),
        liquidation_fee: ratio(5_000),
    }
}

/// `get_config` on `v1.0.0`: the window from `emaWindow()` and the fees
/// from the two getters guaranteed by the module interface.
#[tokio::test]
async fn v1_config_only_requires_the_fee_interface() {
    for (chain, chain_id) in CHAINS {
        let (client, rpc) = mock::client_on(chain, chain_id);
        immutables(&rpc, chain);
        rpc.aggregate(
            0,
            [
                returns::<v1::Perp::modulesCall>(&mock::modules()),
                returns::<v1::Perp::poolStateCall>(&mock::pool_state(pool_price())),
                returns::<v1::Perp::emaWindowCall>(&e6(WINDOW)),
            ],
        );
        v1_fees_answers(&rpc);

        let config = client.market().get_config().await.unwrap();
        assert_eq!(config.ema_window, u64::from(WINDOW));
        assert_eq!(config.fees, v1_fees());
        assert_eq!(config.beacon, BEACON);
        assert!(rpc.is_drained());
    }
}

/// `get_snapshot` on `v1.0.0`: one batch at the lagged block in the
/// build's shapes, the index and slot 23, then the module's mark.
#[tokio::test]
async fn a_v1_snapshot_marks_by_the_pricing_module_at_the_lagged_block() {
    for (chain, chain_id) in CHAINS {
        let (client, rpc) = mock::client_on(chain, chain_id);
        immutables(&rpc, chain);
        rpc.quantity(100);
        let lagged = 100 - SNAPSHOT_BLOCK_LAG;
        let hash = rpc.block(lagged, NOW);
        rpc.aggregate(
            lagged,
            [
                returns::<v1::Perp::modulesCall>(&mock::modules()),
                returns::<v1::Perp::poolStateCall>(&v1_pool_state()),
                returns::<v1::Perp::ratesCall>(&v1_rates()),
                returns::<v1::Perp::openInterestCall>(&v1::OpenInterest { long: 3, short: 4 }),
                returns::<v1::Perp::emaWindowCall>(&e6(WINDOW)),
            ],
        );
        rpc.aggregate3(vec![mock::ok_row(
            returns::<v1::Perp::readBeaconIndexCall>(&index().to::<u128>()),
        )]);
        rpc.storage(mock::emas_word(stored().amm, stored().index));
        rpc.call::<v1::IPricing::fairPriceCall>(&module_mark());
        v1_fees_answers(&rpc);

        let (config, snapshot) = client.market().get_snapshot().await.unwrap();
        assert_eq!(snapshot.block.number, lagged);
        assert_eq!(snapshot.block.hash, hash);
        assert_eq!(snapshot.mark, Price::from_x96(module_mark()));
        assert_eq!(snapshot.index_price, Price::from_x96(index()));
        assert_eq!(snapshot.pool_price, Price::from_x96(pool_price()));
        assert_eq!(snapshot.emas.pair().unwrap(), stored());
        assert_eq!(snapshot.emas.last_touch, TOUCHED);
        assert_eq!(
            snapshot.open_interest,
            PerSide::new(PerpAtoms::new(3), PerpAtoms::new(4))
        );
        assert_eq!(config.ema_window, u64::from(WINDOW));
        assert_eq!(config.tick_spacing, 30);
        assert_eq!(config.fees, v1_fees());
        assert_eq!(rpc.slots(), [U256::from(23u8)]);
        let asked = last_call::<v1::IPricing::fairPriceCall>(&rpc);
        assert_eq!(asked.emaIndex, U256::from(advanced().index));
        assert!(rpc.is_drained());
    }
}
