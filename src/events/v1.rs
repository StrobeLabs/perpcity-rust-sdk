//! What a `v1.0.0` market emitted: every event of its `Perp` and of its
//! `WithdrawalController`, [`V1Event`].
//!
//! Each decoder is an exhaustive match over the binding's event interface,
//! so an event added to the ABI does not compile until it has a variant.

use alloy::primitives::{Address, B256, FixedBytes, I256, IntoLogData, U256};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEventInterface;
use serde::{Deserialize, Serialize};

use crate::contracts::v1::Perp::PerpEvents;
use crate::contracts::v1::WithdrawalController::WithdrawalControllerEvents;
use crate::contracts::v1::{MakerFunding, SwapResult};
use crate::convert::unpack_balance_delta;
use crate::errors::ValidationError;
use crate::units::{
    Funding, FundingPerSqrtPriceX192, FundingRate, LDelta, LUnits, PerSide, PerpAtoms, PerpDelta,
    Price, Ratio, UsdcAtoms, UsdcDelta, UtilizationRate,
};

use super::{ModuleKind, V1Cumulatives, check_log_encoding, i256_usdc, narrow_i128, u256_usdc};

/// A `v1.0.0` taker swap: the balances, the pool price after it, the
/// nominal fees, and what the fee fund finally took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1Swap {
    /// Perp token delta, as V4 signs it: positive received, negative paid.
    pub perp_delta: PerpDelta,
    /// USDC delta, as V4 signs it: positive received, negative paid.
    pub usd_delta: UsdcDelta,
    /// The pool price after the swap, not the mark.
    pub pool_price: Price,
    /// Total nominal fee.
    pub total_fee: UsdcDelta,
    /// Nominal LP share.
    pub lp_fee: UsdcAtoms,
    /// Nominal protocol share.
    pub protocol_fee: UsdcAtoms,
    /// Nominal creator share.
    pub creator_fee: UsdcAtoms,
    /// Nominal insurance share.
    pub insurance_fee: UsdcAtoms,
    /// The protocol, creator and insurance fees as finalized after loss
    /// socialization and debt repayment (`feeFundFeeAmt`).
    pub fee_fund_fee: UsdcAtoms,
}

/// A position's stored row after an event: its two legs, its settled
/// margin and its funding checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1PositionState {
    /// The perp leg.
    pub perp: PerpDelta,
    /// The USDC leg.
    pub usd: UsdcDelta,
    /// Available margin.
    pub margin: UsdcAtoms,
    /// `lastCumlFundingX96`.
    pub last_cuml_funding: Funding,
}

/// A maker's range-funding checkpoints (`MakerFunding`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1MakerFunding {
    /// Funding accrued while the price is below the range (`belowX96`).
    pub below: Funding,
    /// The within-range funding integral (`withinInventoryX192`).
    pub within_inventory: FundingPerSqrtPriceX192,
}

/// What `MakerAdjusted`, `MakerClosed` and `MakerConverted` carry: one
/// settlement of a maker and the row it left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1MakerChange {
    /// The position.
    pub pos_id: U256,
    /// Its recorded owner and payout authority.
    pub owner: Address,
    /// Margin deposited (positive) or withdrawn (negative), gross of any
    /// haircut.
    pub margin_delta: UsdcDelta,
    /// The liquidity change, a liquidation's included.
    pub liquidity_delta: LDelta,
    /// Funding settled, positive when the position pays.
    pub funding: UsdcDelta,
    /// Swap-LP and utilization earnings settled, combined.
    pub lp_fees: UsdcAtoms,
    /// The row after the event.
    pub position: V1PositionState,
    /// Range liquidity left: zero after a close or a conversion.
    pub liquidity: LUnits,
    /// The range-funding checkpoints after the event.
    pub maker_funding: V1MakerFunding,
}

/// What `TakerAdjusted` and `TakerClosed` carry: one swap of a taker, what
/// it settled, and the row it left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1TakerChange {
    /// The position.
    pub pos_id: U256,
    /// Its recorded owner and payout authority.
    pub owner: Address,
    /// Margin deposited (positive) or withdrawn (negative), gross of any
    /// haircut.
    pub margin_delta: UsdcDelta,
    /// The swap.
    pub swap: V1Swap,
    /// Funding settled, positive when the position pays.
    pub funding: UsdcDelta,
    /// Utilization payment settled.
    pub util_fees: UsdcAtoms,
    /// The row after the event.
    pub position: V1PositionState,
}

/// One event of a `v1.0.0` market: its `Perp`'s or its
/// `WithdrawalController`'s, named as the contract names it (the six module
/// setters are [`Self::ModuleSet`]). Every event of both ABIs has a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum V1Event {
    // ── Positions ────────────────────────────────────────────────────
    /// A position opened (`old_owner` zero), closed or was fully
    /// liquidated (`new_owner` zero), or changed owner through a backstop.
    /// Positions do not transfer; ids are never reused.
    PositionOwnerUpdated {
        pos_id: U256,
        old_owner: Address,
        new_owner: Address,
    },
    MakerOpened {
        pos_id: U256,
        owner: Address,
        tick_lower: i32,
        tick_upper: i32,
        liquidity: LUnits,
        perp: PerpDelta,
        usd: UsdcDelta,
        last_cuml_funding: Funding,
        maker_funding: V1MakerFunding,
    },
    /// Liquidity or margin changed and the band still holds liquidity.
    MakerAdjusted(V1MakerChange),
    /// All liquidity and exposure closed.
    MakerClosed(V1MakerChange),
    /// All liquidity removed with exposure left: the same id is now a taker.
    MakerConverted(V1MakerChange),
    /// A maker's range replaced on the same id.
    MakerMoved {
        pos_id: U256,
        owner: Address,
        old_tick_lower: i32,
        old_tick_upper: i32,
        new_tick_lower: i32,
        new_tick_upper: i32,
        old_liquidity: LUnits,
        new_liquidity: LUnits,
        margin_delta: UsdcDelta,
        funding: UsdcDelta,
        lp_fees: UsdcAtoms,
    },
    /// `liquidation_fee` is before any bad-debt haircut on its payout.
    MakerLiquidated {
        pos_id: U256,
        fee_recipient: Address,
        liquidity_amount: LUnits,
        liquidation_fee: UsdcAtoms,
    },
    /// `pos_recipient` owns the position after the backstop.
    MakerBackstopped {
        pos_id: U256,
        margin_in: UsdcAtoms,
        pos_recipient: Address,
        funding: UsdcDelta,
        lp_fees: UsdcAtoms,
        position: V1PositionState,
        liquidity: LUnits,
        maker_funding: V1MakerFunding,
    },
    /// `margin` is the margin posted, before the swap's fees; the row stores
    /// it less `swap.total_fee`.
    TakerOpened {
        pos_id: U256,
        owner: Address,
        margin: UsdcAtoms,
        swap: V1Swap,
        last_cuml_funding: Funding,
    },
    /// A swap that left the position open.
    TakerAdjusted(V1TakerChange),
    /// A swap that closed the position.
    TakerClosed(V1TakerChange),
    /// `liquidation_fee` is before any bad-debt haircut on its payout.
    TakerLiquidated {
        pos_id: U256,
        fee_recipient: Address,
        perp_amount: PerpAtoms,
        liquidation_fee: UsdcAtoms,
    },
    /// `pos_recipient` owns the position after the backstop.
    TakerBackstopped {
        pos_id: U256,
        margin_in: UsdcAtoms,
        pos_recipient: Address,
        funding: UsdcDelta,
        util_fees: UsdcAtoms,
        position: V1PositionState,
    },
    /// Quote balance moved into settled margin; equity unchanged.
    QuoteFolded {
        pos_id: U256,
        amount: UsdcDelta,
    },
    /// A taker's accrued reserve fee repaid bad debt and credited insurance.
    UtilizationReserveRealized {
        pos_id: U256,
        amount: UsdcAtoms,
        bad_debt_repaid: UsdcAtoms,
        insurance_credited: UsdcAtoms,
    },

    // ── Market state ─────────────────────────────────────────────────
    /// The strict-band closing capacity per side.
    CapacityUpdated {
        capacity: PerSide<PerpAtoms>,
    },
    /// The physical closing-capacity ledger, in X64 perp atoms.
    PhysicalCapacityUpdated {
        close_capacity_x64: PerSide<U256>,
    },
    OpenInterestUpdated {
        open_interest: PerSide<PerpAtoms>,
    },
    CumulativesAccrued {
        cumulatives: V1Cumulatives,
    },
    /// `last_mark` is the cached mark; `index` the beacon's index.
    RatesAndEmasRefreshed {
        funding_per_day: FundingRate,
        util_fee_per_day: PerSide<UtilizationRate>,
        last_touch: u64,
        last_mark: Price,
        index: Price,
        pool_price_ema: Price,
        index_ema: Price,
    },
    /// Elapsed utilization fees split between maker rewards and reserve;
    /// the maker amounts are budgets before per-segment rounding.
    UtilizationAccrued {
        open_interest: PerSide<PerpAtoms>,
        capacity: PerSide<PerpAtoms>,
        maker_reward: PerSide<UsdcAtoms>,
        reserve_fee: PerSide<UsdcAtoms>,
    },
    TicksCrossed {
        starting_tick: i32,
        ending_tick: i32,
        zero_for_one: bool,
    },
    TickInitialized {
        tick: i32,
        cuml_funding_opp: Funding,
        cuml_funding_div_sqrt_p_opp: FundingPerSqrtPriceX192,
    },
    TickDeleted {
        tick: i32,
    },

    // ── Collateral, fees and debt ────────────────────────────────────
    /// A negative `margin_delta` is the gross claim; it is paid net of the
    /// [`Self::LossSocialized`] haircut, by the route the controller's
    /// event names.
    MarginTransferred {
        margin_delta: UsdcDelta,
        total_margin: UsdcAtoms,
    },
    /// An outgoing claim reduced by `fee_charged` to repay bad debt.
    LossSocialized {
        original_amount: UsdcAtoms,
        fee_charged: UsdcAtoms,
        bad_debt_after: UsdcAtoms,
    },
    BadDebtAccounted {
        bad_debt: UsdcAtoms,
        insurance_consumed: UsdcAtoms,
        insurance_after: UsdcAtoms,
        bad_debt_after: UsdcAtoms,
    },
    /// `bad_debt` and `insurance` are the balances after the donation.
    Donated {
        donor: Address,
        amount: UsdcAtoms,
        bad_debt: UsdcAtoms,
        insurance: UsdcAtoms,
    },
    SwapFeesRemovedFromMargin {
        fee_amount: UsdcAtoms,
        total_margin: UsdcAtoms,
    },
    UtilizationReserveRemovedFromMargin {
        amount: UsdcAtoms,
        total_margin: UsdcAtoms,
    },
    CreatorFeesCollected {
        amount: UsdcAtoms,
        recipient: Address,
    },
    ProtocolFeesCollected {
        amount: UsdcAtoms,
        recipient: Address,
    },
    SurplusRecovered {
        recipient: Address,
        amount: UsdcAtoms,
    },

    // ── Configuration and authority ──────────────────────────────────
    /// The governor set one of the six modules.
    ModuleSet {
        module: ModuleKind,
        address: Address,
    },
    /// A beacon migration accrued on the incoming index.
    BeaconRecoveryUsed {
        old_beacon: Address,
        new_beacon: Address,
    },
    ProtocolFeeSynced {
        protocol_fee: Ratio,
    },
    /// Seconds.
    SetEmaWindow {
        ema_window: u32,
    },
    /// Seconds.
    SetLatency {
        latency: u32,
    },
    /// USDC atoms; `U256::MAX` is no cap.
    SetTvlCap {
        tvl_cap: U256,
    },
    SetGovernor {
        governor: Address,
    },
    /// Zero disables routing: payouts go straight to their recipient.
    SetWithdrawalController {
        controller: Address,
    },
    PermissionlessDonationsEnabledSet {
        enabled: bool,
    },
    /// A function selector permanently disabled.
    Abdicate {
        selector: FixedBytes<4>,
    },
    Initialized {
        version: u64,
    },
    /// The proxy's implementation changed: the market may no longer be the
    /// build this crate binds.
    Upgraded {
        implementation: Address,
    },
    OwnershipTransferred {
        old_owner: Address,
        new_owner: Address,
    },
    OwnershipHandoverRequested {
        pending_owner: Address,
    },
    OwnershipHandoverCanceled {
        pending_owner: Address,
    },

    // ── The withdrawal controller ────────────────────────────────────
    ControllerInitialized {
        perp: Address,
        capacity: UsdcAtoms,
        refill_per_second: UsdcAtoms,
        challenge_window: u64,
    },
    /// A payout paid at once; `available_after` is the rate limit left.
    InstantPayout {
        recipient: Address,
        amount: UsdcAtoms,
        available_after: UsdcAtoms,
    },
    /// A payout escrowed in the controller as claim `claim_id`.
    ClaimCreated {
        claim_id: U256,
        recipient: Address,
        amount: UsdcAtoms,
    },
    ClaimReleased {
        claim_id: U256,
        recipient: Address,
        amount: UsdcAtoms,
    },
    ClaimReduced {
        claim_id: U256,
        old_amount: UsdcAtoms,
        new_amount: UsdcAtoms,
        evidence_hash: B256,
        guardian: Address,
    },
    ClaimPaused {
        claim_id: U256,
    },
    ClaimUnpaused {
        claim_id: U256,
    },
    RateLimitSet {
        capacity: UsdcAtoms,
        refill_per_second: UsdcAtoms,
    },
    /// Seconds.
    ChallengeWindowSet {
        challenge_window: u64,
    },
    ReleasesPaused,
    ReleasesUnpaused,
}

impl V1Event {
    /// The position the event is about, for the kinds that are about one.
    pub fn pos_id(&self) -> Option<U256> {
        match *self {
            Self::MakerAdjusted(change)
            | Self::MakerClosed(change)
            | Self::MakerConverted(change) => Some(change.pos_id),
            Self::TakerAdjusted(change) | Self::TakerClosed(change) => Some(change.pos_id),
            Self::PositionOwnerUpdated { pos_id, .. }
            | Self::MakerOpened { pos_id, .. }
            | Self::MakerMoved { pos_id, .. }
            | Self::MakerLiquidated { pos_id, .. }
            | Self::MakerBackstopped { pos_id, .. }
            | Self::TakerOpened { pos_id, .. }
            | Self::TakerLiquidated { pos_id, .. }
            | Self::TakerBackstopped { pos_id, .. }
            | Self::QuoteFolded { pos_id, .. }
            | Self::UtilizationReserveRealized { pos_id, .. } => Some(pos_id),
            _ => None,
        }
    }
}

/// Decode a log a market's `Perp` emitted.
///
/// `Ok(None)` is a topic the `Perp` ABI does not have. From a market's
/// own address that is an implementation this crate does not bind, which
/// the tape and the feed report as a gap.
///
/// # Errors
///
/// [`ValidationError::DecodeFailed`] for a topic of the ABI that will not
/// decode, or a value too wide to hold.
pub fn decode_v1_perp_log(log: &Log) -> Result<Option<V1Event>, ValidationError> {
    if !log
        .topic0()
        .is_some_and(|t| PerpEvents::SELECTORS.contains(&t.0))
    {
        return Ok(None);
    }
    perp_event(decode_interface::<PerpEvents>(log)?).map(Some)
}

/// Decode a log a `v1.0.0` market's `WithdrawalController` emitted. As
/// [`decode_v1_perp_log`], for the controller's ABI.
///
/// # Errors
///
/// As [`decode_v1_perp_log`].
pub fn decode_v1_controller_log(log: &Log) -> Result<Option<V1Event>, ValidationError> {
    if !log
        .topic0()
        .is_some_and(|t| WithdrawalControllerEvents::SELECTORS.contains(&t.0))
    {
        return Ok(None);
    }
    Ok(Some(controller_event(decode_interface::<
        WithdrawalControllerEvents,
    >(log)?)))
}

fn decode_interface<E: SolEventInterface + IntoLogData>(log: &Log) -> Result<E, ValidationError> {
    let event = E::decode_raw_log(log.topics(), &log.inner.data.data).map_err(|error| {
        ValidationError::DecodeFailed {
            context: format!("{}: {error}", E::NAME),
        }
    })?;
    check_log_encoding(log, &event.to_log_data(), E::NAME)?;
    Ok(event)
}

fn swap(sr: &SwapResult) -> Result<V1Swap, ValidationError> {
    let (perp, usd) = unpack_balance_delta(sr.delta);
    Ok(V1Swap {
        perp_delta: PerpDelta::new(perp),
        usd_delta: UsdcDelta::new(usd),
        pool_price: Price::from_x96(sr.ammPrice),
        total_fee: i256_usdc(sr.totalFeeAmt, "swap total fee")?,
        lp_fee: u256_usdc(sr.lpFeeAmt, "swap LP fee")?,
        protocol_fee: u256_usdc(sr.protocolFeeAmt, "swap protocol fee")?,
        creator_fee: u256_usdc(sr.creatorFeeAmt, "swap creator fee")?,
        insurance_fee: u256_usdc(sr.insuranceFeeAmt, "swap insurance fee")?,
        fee_fund_fee: u256_usdc(sr.feeFundFeeAmt, "swap fee-fund fee")?,
    })
}

fn position(delta: I256, margin: u128, last_cuml_funding: I256) -> V1PositionState {
    let (perp, usd) = unpack_balance_delta(delta);
    V1PositionState {
        perp: PerpDelta::new(perp),
        usd: UsdcDelta::new(usd),
        margin: UsdcAtoms::new(margin),
        last_cuml_funding: Funding::from_x96(last_cuml_funding),
    }
}

pub(crate) fn maker_funding(funding: &MakerFunding) -> V1MakerFunding {
    V1MakerFunding {
        below: Funding::from_x96(funding.belowX96),
        within_inventory: FundingPerSqrtPriceX192::from_x192(funding.withinInventoryX192),
    }
}

/// The fields `MakerAdjusted`, `MakerClosed` and `MakerConverted` share.
macro_rules! maker_change {
    ($d:expr) => {
        V1MakerChange {
            pos_id: $d.posId,
            owner: $d.owner,
            margin_delta: UsdcDelta::new($d.marginDelta),
            liquidity_delta: LDelta::new($d.liquidityDelta),
            funding: i256_usdc($d.funding, "settled funding")?,
            lp_fees: u256_usdc($d.lpFees, "settled LP fees")?,
            position: position($d.delta, $d.margin, $d.lastCumlFundingX96),
            liquidity: LUnits::new($d.liquidity),
            maker_funding: maker_funding(&$d.lastCumlFunding),
        }
    };
}

/// The fields `TakerAdjusted` and `TakerClosed` share.
macro_rules! taker_change {
    ($d:expr) => {
        V1TakerChange {
            pos_id: $d.posId,
            owner: $d.owner,
            margin_delta: UsdcDelta::new($d.marginDelta),
            swap: swap(&$d.sr)?,
            funding: i256_usdc($d.funding, "settled funding")?,
            util_fees: u256_usdc($d.utilFees, "settled utilization fees")?,
            position: position($d.delta, $d.margin, $d.lastCumlFundingX96),
        }
    };
}

fn module_set(module: ModuleKind, address: Address) -> V1Event {
    V1Event::ModuleSet { module, address }
}

/// Every `Perp` event, typed. The match has no wildcard: an event added to
/// the binding does not compile until it has a variant.
fn perp_event(event: PerpEvents) -> Result<V1Event, ValidationError> {
    use PerpEvents as E;
    Ok(match event {
        E::PositionOwnerUpdated(d) => V1Event::PositionOwnerUpdated {
            pos_id: d.posId,
            old_owner: d.oldOwner,
            new_owner: d.newOwner,
        },
        E::MakerOpened(d) => {
            let (perp, usd) = unpack_balance_delta(d.delta);
            V1Event::MakerOpened {
                pos_id: d.posId,
                owner: d.owner,
                tick_lower: d.tickLower.as_i32(),
                tick_upper: d.tickUpper.as_i32(),
                liquidity: LUnits::new(d.liquidity),
                perp: PerpDelta::new(perp),
                usd: UsdcDelta::new(usd),
                last_cuml_funding: Funding::from_x96(d.lastCumlFundingX96),
                maker_funding: maker_funding(&d.lastCumlFunding),
            }
        }
        E::MakerAdjusted(d) => V1Event::MakerAdjusted(maker_change!(d)),
        E::MakerClosed(d) => V1Event::MakerClosed(maker_change!(d)),
        E::MakerConverted(d) => V1Event::MakerConverted(maker_change!(d)),
        E::MakerMoved(d) => V1Event::MakerMoved {
            pos_id: d.posId,
            owner: d.owner,
            old_tick_lower: d.oldTickLower.as_i32(),
            old_tick_upper: d.oldTickUpper.as_i32(),
            new_tick_lower: d.newTickLower.as_i32(),
            new_tick_upper: d.newTickUpper.as_i32(),
            old_liquidity: LUnits::new(d.oldLiquidity),
            new_liquidity: LUnits::new(d.newLiquidity),
            margin_delta: UsdcDelta::new(d.marginDelta),
            funding: i256_usdc(d.funding, "settled funding")?,
            lp_fees: u256_usdc(d.lpFees, "settled LP fees")?,
        },
        E::MakerLiquidated(d) => V1Event::MakerLiquidated {
            pos_id: d.posId,
            fee_recipient: d.feeRecipient,
            liquidity_amount: LUnits::new(d.liquidityAmount),
            liquidation_fee: u256_usdc(d.liqFee, "liquidation fee")?,
        },
        E::MakerBackstopped(d) => V1Event::MakerBackstopped {
            pos_id: d.posId,
            margin_in: UsdcAtoms::new(d.marginIn),
            pos_recipient: d.posRecipient,
            funding: i256_usdc(d.funding, "settled funding")?,
            lp_fees: u256_usdc(d.lpFees, "settled LP fees")?,
            position: position(d.delta, d.margin, d.lastCumlFundingX96),
            liquidity: LUnits::new(d.liquidity),
            maker_funding: maker_funding(&d.lastCumlFunding),
        },
        E::TakerOpened(d) => V1Event::TakerOpened {
            pos_id: d.posId,
            owner: d.owner,
            margin: UsdcAtoms::new(d.margin),
            swap: swap(&d.sr)?,
            last_cuml_funding: Funding::from_x96(d.lastCumlFundingX96),
        },
        E::TakerAdjusted(d) => V1Event::TakerAdjusted(taker_change!(d)),
        E::TakerClosed(d) => V1Event::TakerClosed(taker_change!(d)),
        E::TakerLiquidated(d) => V1Event::TakerLiquidated {
            pos_id: d.posId,
            fee_recipient: d.feeRecipient,
            perp_amount: PerpAtoms::new(d.perpAmount),
            liquidation_fee: u256_usdc(d.liqFee, "liquidation fee")?,
        },
        E::TakerBackstopped(d) => V1Event::TakerBackstopped {
            pos_id: d.posId,
            margin_in: UsdcAtoms::new(d.marginIn),
            pos_recipient: d.posRecipient,
            funding: i256_usdc(d.funding, "settled funding")?,
            util_fees: u256_usdc(d.utilFees, "settled utilization fees")?,
            position: position(d.delta, d.margin, d.lastCumlFundingX96),
        },
        E::QuoteFolded(d) => V1Event::QuoteFolded {
            pos_id: d.posId,
            amount: i256_usdc(d.amount, "folded quote")?,
        },
        E::UtilizationReserveRealized(d) => V1Event::UtilizationReserveRealized {
            pos_id: d.posId,
            amount: u256_usdc(d.amount, "reserve realized")?,
            bad_debt_repaid: u256_usdc(d.badDebtRepaid, "bad debt repaid")?,
            insurance_credited: u256_usdc(d.insuranceCredited, "insurance credited")?,
        },
        E::CapacityUpdated(d) => V1Event::CapacityUpdated {
            capacity: PerSide::new(PerpAtoms::new(d.cap.long), PerpAtoms::new(d.cap.short)),
        },
        E::PhysicalCapacityUpdated(d) => V1Event::PhysicalCapacityUpdated {
            close_capacity_x64: PerSide::new(
                d.physicalCap.longCloseX64,
                d.physicalCap.shortCloseX64,
            ),
        },
        E::OpenInterestUpdated(d) => V1Event::OpenInterestUpdated {
            open_interest: PerSide::new(PerpAtoms::new(d.oi.long), PerpAtoms::new(d.oi.short)),
        },
        E::CumulativesAccrued(d) => V1Event::CumulativesAccrued {
            cumulatives: d.cumls.into(),
        },
        E::RatesAndEmasRefreshed(d) => V1Event::RatesAndEmasRefreshed {
            funding_per_day: FundingRate::from_wad(narrow_i128(
                d.rates.fundingPerDay.to_string(),
                d.rates.fundingPerDay.try_into(),
                "funding per day",
            )?),
            util_fee_per_day: PerSide::new(
                UtilizationRate::from_wad(d.rates.longUtilFeePerDay),
                UtilizationRate::from_wad(d.rates.shortUtilFeePerDay),
            ),
            last_touch: d.rates.lastTouch.to::<u64>(),
            last_mark: Price::from_x96(d.rates.lastMark),
            index: Price::from_x96(U256::from(d.index)),
            pool_price_ema: Price::from_x96(U256::from(d.emas.ammPrice)),
            index_ema: Price::from_x96(U256::from(d.emas.index)),
        },
        E::UtilizationAccrued(d) => V1Event::UtilizationAccrued {
            open_interest: PerSide::new(PerpAtoms::new(d.longOi), PerpAtoms::new(d.shortOi)),
            capacity: PerSide::new(
                PerpAtoms::new(d.longCapacity),
                PerpAtoms::new(d.shortCapacity),
            ),
            maker_reward: PerSide::new(
                u256_usdc(d.longMakerReward, "long maker reward")?,
                u256_usdc(d.shortMakerReward, "short maker reward")?,
            ),
            reserve_fee: PerSide::new(
                u256_usdc(d.longReserveFee, "long reserve fee")?,
                u256_usdc(d.shortReserveFee, "short reserve fee")?,
            ),
        },
        E::TicksCrossed(d) => V1Event::TicksCrossed {
            starting_tick: d.startingTick.as_i32(),
            ending_tick: d.endingTick.as_i32(),
            zero_for_one: d.zeroForOne,
        },
        E::TickInitialized(d) => V1Event::TickInitialized {
            tick: d.tick.as_i32(),
            cuml_funding_opp: Funding::from_x96(d.cumlFundingOppX96),
            cuml_funding_div_sqrt_p_opp: FundingPerSqrtPriceX192::from_x192(
                d.cumlFundingDivSqrtPOppX192,
            ),
        },
        E::TickDeleted(d) => V1Event::TickDeleted {
            tick: d.tick.as_i32(),
        },
        E::MarginTransferred(d) => V1Event::MarginTransferred {
            margin_delta: UsdcDelta::new(d.marginDelta),
            total_margin: UsdcAtoms::new(d.totalMargin),
        },
        E::LossSocialized(d) => V1Event::LossSocialized {
            original_amount: u256_usdc(d.originalAmount, "original amount")?,
            fee_charged: u256_usdc(d.feeCharged, "fee charged")?,
            bad_debt_after: UsdcAtoms::new(d.badDebtAfter),
        },
        E::BadDebtAccounted(d) => V1Event::BadDebtAccounted {
            bad_debt: u256_usdc(d.badDebt, "bad debt")?,
            insurance_consumed: u256_usdc(d.insuranceConsumed, "insurance consumed")?,
            insurance_after: u256_usdc(d.insuranceAfter, "insurance fund")?,
            bad_debt_after: UsdcAtoms::new(d.badDebtAfter),
        },
        E::Donated(d) => V1Event::Donated {
            donor: d.donor,
            amount: UsdcAtoms::new(d.amount),
            bad_debt: UsdcAtoms::new(d.badDebt),
            insurance: UsdcAtoms::new(d.insurance.to::<u128>()),
        },
        E::SwapFeesRemovedFromMargin(d) => V1Event::SwapFeesRemovedFromMargin {
            fee_amount: u256_usdc(d.feeAmount, "swap fees removed")?,
            total_margin: UsdcAtoms::new(d.totalMargin),
        },
        E::UtilizationReserveRemovedFromMargin(d) => V1Event::UtilizationReserveRemovedFromMargin {
            amount: u256_usdc(d.amount, "reserve removed")?,
            total_margin: UsdcAtoms::new(d.totalMargin),
        },
        E::CreatorFeesCollected(d) => V1Event::CreatorFeesCollected {
            amount: u256_usdc(d.amount, "creator fees")?,
            recipient: d.recipient,
        },
        E::ProtocolFeesCollected(d) => V1Event::ProtocolFeesCollected {
            amount: u256_usdc(d.amount, "protocol fees")?,
            recipient: d.recipient,
        },
        E::SurplusRecovered(d) => V1Event::SurplusRecovered {
            recipient: d.recipient,
            amount: u256_usdc(d.amount, "surplus")?,
        },
        E::SetBeacon(d) => module_set(ModuleKind::Beacon, d.beacon),
        E::SetFeesModule(d) => module_set(ModuleKind::Fees, d.fees),
        E::SetFundingModule(d) => module_set(ModuleKind::Funding, d.funding),
        E::SetMarginRatiosModule(d) => module_set(ModuleKind::MarginRatios, d.marginRatios),
        E::SetPriceImpactModule(d) => module_set(ModuleKind::PriceImpact, d.priceImpact),
        E::SetPricingModule(d) => module_set(ModuleKind::Pricing, d.pricing),
        E::BeaconRecoveryUsed(d) => V1Event::BeaconRecoveryUsed {
            old_beacon: d.oldBeacon,
            new_beacon: d.newBeacon,
        },
        E::ProtocolFeeSynced(d) => V1Event::ProtocolFeeSynced {
            protocol_fee: u32::try_from(d.protocolFee)
                .ok()
                .and_then(|e6| Ratio::from_e6(e6).ok())
                .ok_or_else(|| ValidationError::DecodeFailed {
                    context: format!("protocol fee {} exceeds 100%", d.protocolFee),
                })?,
        },
        E::SetEmaWindow(d) => V1Event::SetEmaWindow {
            ema_window: d.emaWindow.to::<u32>(),
        },
        E::SetLatency(d) => V1Event::SetLatency { latency: d.latency },
        E::SetTvlCap(d) => V1Event::SetTvlCap { tvl_cap: d.tvlCap },
        E::SetGovernor(d) => V1Event::SetGovernor {
            governor: d.governor,
        },
        E::SetWithdrawalController(d) => V1Event::SetWithdrawalController {
            controller: d.controller,
        },
        E::PermissionlessDonationsEnabledSet(d) => {
            V1Event::PermissionlessDonationsEnabledSet { enabled: d.enabled }
        }
        E::Abdicate(d) => V1Event::Abdicate {
            selector: d.selector,
        },
        E::Initialized(d) => V1Event::Initialized { version: d.version },
        E::Upgraded(d) => V1Event::Upgraded {
            implementation: d.implementation,
        },
        E::OwnershipTransferred(d) => V1Event::OwnershipTransferred {
            old_owner: d.oldOwner,
            new_owner: d.newOwner,
        },
        E::OwnershipHandoverRequested(d) => V1Event::OwnershipHandoverRequested {
            pending_owner: d.pendingOwner,
        },
        E::OwnershipHandoverCanceled(d) => V1Event::OwnershipHandoverCanceled {
            pending_owner: d.pendingOwner,
        },
    })
}

/// Every `WithdrawalController` event, typed; exhaustive as [`perp_event`].
fn controller_event(event: WithdrawalControllerEvents) -> V1Event {
    use WithdrawalControllerEvents as E;
    match event {
        E::ControllerInitialized(d) => V1Event::ControllerInitialized {
            perp: d.perp,
            capacity: UsdcAtoms::new(d.capacity),
            refill_per_second: UsdcAtoms::new(d.refillPerSecond),
            challenge_window: d.challengeWindow.to::<u64>(),
        },
        E::InstantPayout(d) => V1Event::InstantPayout {
            recipient: d.recipient,
            amount: UsdcAtoms::new(d.amount),
            available_after: UsdcAtoms::new(d.availableAfter),
        },
        E::ClaimCreated(d) => V1Event::ClaimCreated {
            claim_id: d.claimId,
            recipient: d.recipient,
            amount: UsdcAtoms::new(d.amount),
        },
        E::ClaimReleased(d) => V1Event::ClaimReleased {
            claim_id: d.claimId,
            recipient: d.recipient,
            amount: UsdcAtoms::new(d.amount),
        },
        E::ClaimReduced(d) => V1Event::ClaimReduced {
            claim_id: d.claimId,
            old_amount: UsdcAtoms::new(d.oldAmount),
            new_amount: UsdcAtoms::new(d.newAmount),
            evidence_hash: d.evidenceHash,
            guardian: d.guardian,
        },
        E::ClaimPaused(d) => V1Event::ClaimPaused {
            claim_id: d.claimId,
        },
        E::ClaimUnpaused(d) => V1Event::ClaimUnpaused {
            claim_id: d.claimId,
        },
        E::RateLimitSet(d) => V1Event::RateLimitSet {
            capacity: UsdcAtoms::new(d.capacity),
            refill_per_second: UsdcAtoms::new(d.refillPerSecond),
        },
        E::ChallengeWindowSet(d) => V1Event::ChallengeWindowSet {
            challenge_window: d.challengeWindow.to::<u64>(),
        },
        E::ReleasesPaused(_) => V1Event::ReleasesPaused,
        E::ReleasesUnpaused(_) => V1Event::ReleasesUnpaused,
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::LogData;
    use alloy::sol_types::SolEvent;

    use super::*;
    use crate::contracts::v1::{Perp, WithdrawalController};
    use crate::convert::pack_balance_delta;
    use crate::events::rpc_log;

    const PERP: Address = Address::repeat_byte(0x11);

    /// The two decoders cannot take each other's logs: no topic is in both
    /// ABIs.
    #[test]
    fn the_perp_and_the_controller_share_no_topic() {
        for topic in WithdrawalControllerEvents::SELECTORS {
            assert!(!PerpEvents::SELECTORS.contains(topic));
        }
    }

    /// A topic of neither ABI is `None`; a topic of the ABI with the wrong
    /// data is an error, never `None`.
    #[test]
    fn a_foreign_topic_is_none_and_a_malformed_log_is_an_error() {
        let mut log = rpc_log(
            &WithdrawalController::ClaimPaused {
                claimId: U256::from(1),
            },
            PERP,
        );
        assert_eq!(decode_v1_perp_log(&log).unwrap(), None);
        assert_eq!(
            decode_v1_controller_log(&log).unwrap(),
            Some(V1Event::ClaimPaused {
                claim_id: U256::from(1)
            })
        );
        log.inner.data = LogData::new_unchecked(
            vec![Perp::MarginTransferred::SIGNATURE_HASH],
            vec![0u8; 31].into(),
        );
        assert!(decode_v1_perp_log(&log).is_err());
        assert_eq!(decode_v1_controller_log(&log).unwrap(), None);
    }

    /// A close keeps every word: the swap with what the fee fund finally
    /// took, the settlement, and the row it left.
    #[test]
    fn a_taker_close_keeps_the_swap_the_settlement_and_the_row() {
        let event = Perp::TakerClosed {
            posId: U256::from(7),
            owner: Address::repeat_byte(0x0a),
            marginDelta: -249_000_000,
            sr: SwapResult {
                delta: pack_balance_delta(-400_000, 20_300_000),
                ammPrice: U256::from(51u8) << 96,
                totalFeeAmt: I256::try_from(175_000).unwrap(),
                lpFeeAmt: U256::from(100_000u32),
                protocolFeeAmt: U256::from(25_000u32),
                creatorFeeAmt: U256::from(20_000u32),
                insuranceFeeAmt: U256::from(30_000u32),
                feeFundFeeAmt: U256::from(60_000u32),
            },
            funding: I256::try_from(-1_234).unwrap(),
            utilFees: U256::from(936u32),
            delta: pack_balance_delta(0, 0),
            margin: 0,
            lastCumlFundingX96: I256::try_from(99).unwrap(),
        };
        let Some(V1Event::TakerClosed(change)) =
            decode_v1_perp_log(&rpc_log(&event, PERP)).unwrap()
        else {
            panic!("a TakerClosed");
        };
        assert_eq!(change.pos_id, U256::from(7));
        assert_eq!(change.margin_delta, UsdcDelta::new(-249_000_000));
        assert_eq!(change.swap.perp_delta, PerpDelta::new(-400_000));
        assert_eq!(change.swap.usd_delta, UsdcDelta::new(20_300_000));
        assert_eq!(
            change.swap.pool_price,
            Price::from_x96(U256::from(51u8) << 96)
        );
        assert_eq!(change.swap.total_fee, UsdcDelta::new(175_000));
        assert_eq!(change.swap.fee_fund_fee, UsdcAtoms::new(60_000));
        assert_eq!(change.funding, UsdcDelta::new(-1_234));
        assert_eq!(change.util_fees, UsdcAtoms::new(936));
        assert_eq!(change.position.perp, PerpDelta::ZERO);
        assert_eq!(
            change.position.last_cuml_funding,
            Funding::from_x96(I256::try_from(99).unwrap())
        );
        assert_eq!(change.swap.insurance_fee, UsdcAtoms::new(30_000));
    }
}
