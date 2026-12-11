//! A market rebuilt from its tape. Stored rows compare directly with pinned
//! reads. Position checkpoints reconcile with the raw detail fields at the
//! same block.
//!
//! The replay starts before the market's first event and reads its tape
//! in chain order. A value an event states is taken as stated; a value an
//! event leaves to the market's state before it is derived the way the
//! contract derives it. What moves without an event that determines it is
//! not here; the node names each piece.

mod solvency;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use alloy::primitives::{Address, B256, U256};
use serde::{Deserialize, Serialize};

use crate::client::{MarketRates, PositionRow, SolvencyState};
use crate::errors::ValidationError;
use crate::events::{MarketEvent, V1Cumulatives, V1Event, V1MakerFunding, V1PositionState};
use crate::math::liquidity::liquidity_change_delta;
use crate::math::pricing::Emas;
use crate::math::range::{MakerBand, TickRange};
use crate::math::swap::{TickLiquidity, active_liquidity, apply_liquidity_delta};
use crate::units::fixed_point::{sub_i, to_i256};
use crate::units::{
    Earnings, FeeGrowth, Funding, FundingCorrection, FundingPerSqrtPriceX192, LDelta, LUnits,
    PerSide, PerpAtoms, PerpDelta, SqrtPrice, UsdcAtoms, UsdcDelta,
};

use super::tape::{ChainPoint, TapeEvent};
use solvency::SolvencyReplay;

/// One market's state rebuilt from its tape.
///
/// [`Default`] is the market before its first event; [`Self::apply`]
/// advances it by one, in chain order. It serializes as a checkpoint, and
/// a checkpoint of another shape refuses to load rather than resuming
/// without its last applied row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketReplay {
    solvency: SolvencyReplay,
    rates: Option<MarketRates>,
    emas: Option<Emas>,
    capacity: PerSide<PerpAtoms>,
    open_interest: PerSide<PerpAtoms>,
    close_capacity_x64: PerSide<U256>,
    cumulatives: V1Cumulatives,
    pool: Option<(SqrtPrice, i32)>,
    ticks: BTreeMap<i32, TickLiquidity>,
    tick_funding: BTreeMap<i32, (Funding, FundingPerSqrtPriceX192)>,
    positions: BTreeMap<U256, ReplayedPosition>,
    next_pos_id: u64,
    /// A closed row awaiting the contract's final ownership update.
    closed_owner: Option<(B256, U256, Address)>,
    /// The `MarginTransferred` the last applied row was, with its
    /// transaction: a maker open's margin, which the contract logs right
    /// before the open and the open's own event does not carry.
    margin_moved: Option<(B256, UsdcDelta)>,
    /// The last row applied and its block's hash: a later row of that
    /// block under another hash is from another version of the block.
    #[serde(deserialize_with = "Option::deserialize")]
    last: Option<(ChainPoint, B256)>,
}

/// One open position as its events left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayedPosition {
    /// Its owner, `positionOwner`.
    pub owner: Address,
    /// Its stored row, `positions`.
    pub row: PositionRow,
    /// Its band and range-funding checkpoints, or its taker checkpoints.
    pub kind: ReplayedKind,
}

/// The utilization checkpoints of a replayed taker at its last settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakerCheckpoints {
    /// `lastUtilPaymentsX96`.
    pub util_payments: Earnings,
    /// `lastReserveUtilPaymentsX96`.
    pub reserve_util_payments: Earnings,
}

/// What a replayed position holds beyond its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayedKind {
    /// A maker: the fields of `makerDetails` its events determine. Its
    /// LP fee checkpoint is not among them.
    Maker {
        /// The range and the liquidity in it.
        band: MakerBand,
        /// `lastCumlFunding`.
        funding: V1MakerFunding,
        /// `lastFundingCorrectionX128`.
        funding_correction: FundingCorrection,
    },
    /// A taker: `takerDetails`.
    Taker(TakerCheckpoints),
}

impl Default for MarketReplay {
    fn default() -> Self {
        let zero = PerSide::uniform(Earnings::ZERO);
        Self {
            last: None,
            solvency: SolvencyReplay::default(),
            rates: None,
            emas: None,
            capacity: PerSide::uniform(PerpAtoms::ZERO),
            open_interest: PerSide::uniform(PerpAtoms::ZERO),
            close_capacity_x64: PerSide::uniform(U256::ZERO),
            cumulatives: V1Cumulatives {
                funding: Funding::ZERO,
                funding_div_sqrt_p: FundingPerSqrtPriceX192::ZERO,
                lp_fee_growth: FeeGrowth::ZERO,
                util_payments: zero,
                reserve_util_payments: zero,
                funding_correction: FundingCorrection::ZERO,
            },
            pool: None,
            ticks: BTreeMap::new(),
            tick_funding: BTreeMap::new(),
            positions: BTreeMap::new(),
            next_pos_id: 1,
            closed_owner: None,
            margin_moved: None,
        }
    }
}

impl MarketReplay {
    /// The market's solvency books, comparable with `StateAt::solvency` at
    /// the end of every complete block. Within an action the swap fees or
    /// payout may still be awaiting their final event.
    pub fn solvency(&self) -> Option<SolvencyState> {
        self.solvency.settled()
    }

    /// The rates the last touch set, `rates()`; `None` before the first
    /// touch, since the market's creation sets them without an event.
    pub fn rates(&self) -> Option<MarketRates> {
        self.rates
    }

    /// The stored EMAs and the touch they are current as of,
    /// [`StateAt::emas`](crate::StateAt::emas); `None` before the first
    /// touch.
    pub fn emas(&self) -> Option<Emas> {
        self.emas
    }

    /// Taker capacity per side, `capacity()`.
    pub fn capacity(&self) -> PerSide<PerpAtoms> {
        self.capacity
    }

    /// Open interest per side, `openInterest()`.
    pub fn open_interest(&self) -> PerSide<PerpAtoms> {
        self.open_interest
    }

    /// Physical close depth in X64 perp atoms,
    /// [`StateAt::physical_close_capacity_x64`](crate::StateAt::physical_close_capacity_x64).
    pub fn close_capacity_x64(&self) -> PerSide<U256> {
        self.close_capacity_x64
    }

    /// The accumulators as the last `CumulativesAccrued` stated them, zero
    /// before it. All but `lp_fee_growth` are the stored ones,
    /// [`StateAt::cumulatives`](crate::StateAt::cumulatives): only an
    /// accrual moves them. A swap grows LP fees without an event, so that
    /// word is the stored one only until the next swap.
    pub fn stated_cumulatives(&self) -> V1Cumulatives {
        self.cumulatives
    }

    /// The pool's sqrt price and tick, from its creation and its last swap.
    pub fn pool_price(&self) -> Option<(SqrtPrice, i32)> {
        self.pool
    }

    /// The pool's initialized ticks, as [`PoolSnapshot::ticks`](crate::PoolSnapshot)
    /// holds them.
    pub fn ticks(&self) -> &BTreeMap<i32, TickLiquidity> {
        &self.ticks
    }

    /// The pool's active liquidity at its tick.
    ///
    /// # Errors
    ///
    /// [`ValidationError::Overflow`] if the tick map leaves `u128`, which a
    /// whole tape cannot.
    pub fn pool_liquidity(&self) -> Result<LUnits, ValidationError> {
        self.pool.map_or(Ok(LUnits::ZERO), |(_, tick)| {
            active_liquidity(&self.ticks, tick)
        })
    }

    /// The next id the market will open, `nextPosId()`.
    pub fn next_pos_id(&self) -> u64 {
        self.next_pos_id
    }

    /// An open position, `None` for an id never opened or closed.
    pub fn position(&self, pos_id: U256) -> Option<&ReplayedPosition> {
        self.positions.get(&pos_id)
    }

    /// Every open position, by id.
    pub fn positions(&self) -> impl Iterator<Item = (U256, &ReplayedPosition)> {
        self.positions.iter().map(|(&id, position)| (id, position))
    }

    /// Advance by `event`, the next in chain order.
    ///
    /// # Errors
    ///
    /// [`ValidationError::InvalidTape`] for a duplicate or out-of-order
    /// event, one from another version of the last applied event's block,
    /// a missing or repeated pool initialization, a skipped position id,
    /// an event about a position the tape never opened, a maker open
    /// whose own margin transfer is not the row right before it, or a
    /// crossing that does not move in its direction.
    /// [`ValidationError::Overflow`] where the contract reverts. A
    /// rejected row leaves the replay unchanged.
    pub fn apply(&mut self, event: &TapeEvent) -> Result<(), ValidationError> {
        let point = event.point();
        if let Some((last, hash)) = self.last {
            if point <= last {
                return Err(gap(event, "event is out of chain order"));
            }
            if point.block == last.block && event.block_hash != hash {
                return Err(gap(
                    event,
                    "event is from another version of the last block",
                ));
            }
        }
        let solvency = self.solvency.after(event)?;
        match event.event {
            MarketEvent::PoolInitialized {
                sqrt_price, tick, ..
            } => {
                if self.pool.is_some() {
                    return Err(gap(event, "pool initialized twice"));
                }
                self.pool = Some((sqrt_price, tick));
            }
            // The factory initializes the proxy and controller before the pool.
            MarketEvent::IndexUpdated { .. }
            | MarketEvent::V1(
                V1Event::Upgraded { .. }
                | V1Event::SetGovernor { .. }
                | V1Event::OwnershipTransferred { .. }
                | V1Event::Initialized { .. }
                | V1Event::ControllerInitialized { .. },
            ) => {}
            _ if self.pool.is_none() => {
                return Err(gap(event, "market activity before the pool's creation"));
            }
            MarketEvent::PoolSwapped {
                sqrt_price, tick, ..
            } => self.pool = Some((sqrt_price, tick)),
            MarketEvent::ModifyLiquidity {
                tick_lower,
                tick_upper,
                liquidity_delta,
                ..
            } => apply_liquidity_delta(&mut self.ticks, tick_lower, tick_upper, liquidity_delta)?,
            MarketEvent::V1(v1) => self.apply_v1(event, v1)?,
        }
        self.solvency = solvency;
        self.margin_moved = match event.event {
            MarketEvent::V1(V1Event::MarginTransferred { margin_delta, .. }) => {
                Some((event.tx_hash, margin_delta))
            }
            _ => None,
        };
        self.last = Some((point, event.block_hash));
        Ok(())
    }

    fn apply_v1(&mut self, at: &TapeEvent, event: V1Event) -> Result<(), ValidationError> {
        match event {
            V1Event::PositionOwnerUpdated {
                pos_id,
                old_owner,
                new_owner,
            } => {
                if new_owner.is_zero() {
                    // The preceding close already removed the position.
                    if self.closed_owner != Some((at.tx_hash, pos_id, old_owner)) {
                        return Err(gap(
                            at,
                            "close owner update disagrees with the closed position",
                        ));
                    }
                    self.closed_owner = None;
                } else {
                    let position = self
                        .positions
                        .get_mut(&pos_id)
                        .ok_or_else(|| unopened(at))?;
                    let expected_owner = if old_owner.is_zero() {
                        new_owner
                    } else {
                        old_owner
                    };
                    if position.owner != expected_owner {
                        return Err(gap(at, "owner update disagrees with the position owner"));
                    }
                    position.owner = new_owner;
                }
            }
            V1Event::MakerOpened {
                pos_id,
                owner,
                tick_lower,
                tick_upper,
                liquidity,
                perp,
                usd,
                last_cuml_funding,
                maker_funding,
            } => {
                let margin = match self.margin_moved {
                    Some((tx, margin)) if tx == at.tx_hash && !margin.is_negative() => margin,
                    _ => {
                        return Err(gap(
                            at,
                            "a maker open without its margin transfer right before it",
                        ));
                    }
                };
                let row = PositionRow {
                    perp,
                    usd,
                    margin: margin.magnitude(),
                    last_cuml_funding,
                };
                let band = MakerBand::new(TickRange::new(tick_lower, tick_upper)?, liquidity);
                self.open(at, pos_id, owner, row, self.maker(band, maker_funding))?;
            }
            V1Event::MakerAdjusted(change) => {
                let band = self.band(at, change.pos_id)?;
                let kind = self.maker(
                    MakerBand::new(band.range, change.liquidity),
                    change.maker_funding,
                );
                self.settle(at, change.pos_id, change.position, kind)?;
            }
            V1Event::MakerConverted(change) => {
                let kind = self.taker(change.position.perp);
                self.settle(at, change.pos_id, change.position, kind)?;
            }
            V1Event::MakerClosed(change) => self.close(at, change.pos_id)?,
            V1Event::MakerMoved {
                pos_id,
                old_tick_lower,
                old_tick_upper,
                new_tick_lower,
                new_tick_upper,
                old_liquidity,
                new_liquidity,
                margin_delta,
                funding,
                lp_fees,
                ..
            } => {
                let old = TickRange::new(old_tick_lower, old_tick_upper)?;
                let new = TickRange::new(new_tick_lower, new_tick_upper)?;
                self.moved(
                    at,
                    pos_id,
                    (old, old_liquidity),
                    (new, new_liquidity),
                    margin_delta,
                    funding,
                    lp_fees,
                )?;
            }
            V1Event::MakerBackstopped {
                pos_id,
                position,
                liquidity,
                maker_funding,
                ..
            } => {
                let band = self.band(at, pos_id)?;
                let kind = self.maker(MakerBand::new(band.range, liquidity), maker_funding);
                self.settle(at, pos_id, position, kind)?;
            }
            V1Event::TakerOpened {
                pos_id,
                owner,
                margin,
                swap,
                last_cuml_funding,
            } => {
                let net = i128::try_from(margin.atoms())
                    .ok()
                    .and_then(|margin| margin.checked_sub(swap.total_fee.atoms()))
                    .and_then(|net| u128::try_from(net).ok())
                    .ok_or_else(|| overflow("a taker's margin net of its open's fees"))?;
                let row = PositionRow {
                    perp: swap.perp_delta,
                    usd: swap.usd_delta,
                    margin: UsdcAtoms::new(net),
                    last_cuml_funding,
                };
                self.open(at, pos_id, owner, row, self.taker(swap.perp_delta))?;
            }
            V1Event::TakerAdjusted(change) => {
                let kind = self.taker(change.position.perp);
                self.settle(at, change.pos_id, change.position, kind)?;
            }
            V1Event::TakerBackstopped {
                pos_id, position, ..
            } => {
                let kind = self.taker(position.perp);
                self.settle(at, pos_id, position, kind)?;
            }
            V1Event::TakerClosed(change) => self.close(at, change.pos_id)?,
            V1Event::CumulativesAccrued { cumulatives } => self.cumulatives = cumulatives,
            V1Event::RatesAndEmasRefreshed {
                funding_per_day,
                util_fee_per_day,
                last_touch,
                last_mark,
                pool_price_ema,
                index_ema,
                ..
            } => {
                self.rates = Some(MarketRates {
                    funding_per_day,
                    util_fee_per_day,
                    last_touch,
                    last_mark,
                });
                self.emas = Some(Emas {
                    amm_price: pool_price_ema,
                    index: index_ema,
                    last_touch,
                });
            }
            V1Event::CapacityUpdated { capacity } => self.capacity = capacity,
            V1Event::OpenInterestUpdated { open_interest } => self.open_interest = open_interest,
            V1Event::PhysicalCapacityUpdated { close_capacity_x64 } => {
                self.close_capacity_x64 = close_capacity_x64;
            }
            V1Event::TickInitialized {
                tick,
                cuml_funding_opp,
                cuml_funding_div_sqrt_p_opp,
            } => {
                self.tick_funding
                    .insert(tick, (cuml_funding_opp, cuml_funding_div_sqrt_p_opp));
            }
            V1Event::TickDeleted { tick } => {
                self.tick_funding.remove(&tick);
            }
            V1Event::TicksCrossed {
                starting_tick,
                ending_tick,
                zero_for_one,
            } => self.cross(at, starting_tick, ending_tick, zero_for_one)?,
            // Liquidations state their rows in the maker and taker events
            // logged before them; the rest do not touch what is rebuilt.
            _ => {}
        }
        Ok(())
    }

    fn open(
        &mut self,
        at: &TapeEvent,
        pos_id: U256,
        owner: Address,
        row: PositionRow,
        kind: ReplayedKind,
    ) -> Result<(), ValidationError> {
        if pos_id != U256::from(self.next_pos_id) {
            return Err(gap(at, "position opened out of sequence"));
        }
        self.next_pos_id = self
            .next_pos_id
            .checked_add(1)
            .ok_or_else(|| overflow("next position id"))?;
        self.positions
            .insert(pos_id, ReplayedPosition { owner, row, kind });
        Ok(())
    }

    /// A settlement that states the row it left.
    fn settle(
        &mut self,
        at: &TapeEvent,
        pos_id: U256,
        state: V1PositionState,
        kind: ReplayedKind,
    ) -> Result<(), ValidationError> {
        let position = self
            .positions
            .get_mut(&pos_id)
            .ok_or_else(|| unopened(at))?;
        position.row = row(state);
        position.kind = kind;
        Ok(())
    }

    fn close(&mut self, at: &TapeEvent, pos_id: U256) -> Result<(), ValidationError> {
        let position = self.positions.remove(&pos_id).ok_or_else(|| unopened(at))?;
        self.closed_owner = Some((at.tx_hash, pos_id, position.owner));
        Ok(())
    }

    fn band(&self, at: &TapeEvent, pos_id: U256) -> Result<MakerBand, ValidationError> {
        match self.positions.get(&pos_id).map(|position| position.kind) {
            Some(ReplayedKind::Maker { band, .. }) => Ok(band),
            Some(ReplayedKind::Taker(_)) => Err(gap(at, "a maker event about a taker")),
            None => Err(unopened(at)),
        }
    }

    /// A maker's checkpoints after a settle: the funding correction is the
    /// stored one, which only an accrual moves.
    fn maker(&self, band: MakerBand, funding: V1MakerFunding) -> ReplayedKind {
        ReplayedKind::Maker {
            band,
            funding,
            funding_correction: self.cumulatives.funding_correction,
        }
    }

    /// `currentTaker`: the stored utilization accumulators of the side the
    /// perp leg is on, zero for none.
    fn taker(&self, perp: PerpDelta) -> ReplayedKind {
        let (util, reserve) = perp
            .side()
            .map_or((Earnings::ZERO, Earnings::ZERO), |side| {
                (
                    *self.cumulatives.util_payments.on(side),
                    *self.cumulatives.reserve_util_payments.on(side),
                )
            });
        ReplayedKind::Taker(TakerCheckpoints {
            util_payments: util,
            reserve_util_payments: reserve,
        })
    }

    /// `moveMaker`, which states only what it settled: the margin it left,
    /// the legs the pool moved at its price, and the new range's
    /// checkpoints.
    #[allow(clippy::too_many_arguments)]
    fn moved(
        &mut self,
        at: &TapeEvent,
        pos_id: U256,
        (old, old_liquidity): (TickRange, LUnits),
        (new, new_liquidity): (TickRange, LUnits),
        margin_delta: UsdcDelta,
        funding: UsdcDelta,
        lp_fees: UsdcAtoms,
    ) -> Result<(), ValidationError> {
        let (sqrt_price, tick) = self
            .pool
            .ok_or_else(|| gap(at, "a maker move before the pool's creation"))?;
        let removal = LDelta::new(
            -i128::try_from(old_liquidity.units()).map_err(|_| overflow("removed liquidity"))?,
        );
        let addition = LDelta::new(
            i128::try_from(new_liquidity.units()).map_err(|_| overflow("added liquidity"))?,
        );
        let (perp_out, usd_out) = liquidity_change_delta(sqrt_price, tick, &old, removal)?;
        let (perp_in, usd_in) = liquidity_change_delta(sqrt_price, tick, &new, addition)?;
        let funding_now = maker_cuml_funding(
            &self.cumulatives,
            self.tick_record(at, new.lower())?,
            self.tick_record(at, new.upper())?,
            new,
            tick,
        )?;
        let kind = self.maker(MakerBand::new(new, new_liquidity), funding_now);
        let last_cuml_funding = self.cumulatives.funding;
        let position = self
            .positions
            .get_mut(&pos_id)
            .ok_or_else(|| unopened(at))?;
        let margin = i128::try_from(position.row.margin.atoms())
            .ok()
            .and_then(|margin| margin.checked_add(i128::try_from(lp_fees.atoms()).ok()?))
            .and_then(|margin| margin.checked_sub(funding.atoms()))
            .and_then(|margin| margin.checked_add(margin_delta.atoms()))
            .and_then(|margin| u128::try_from(margin).ok())
            .ok_or_else(|| overflow("a moved maker's margin"))?;
        let legs = |a: i128, b: i128, c: i128| a.checked_add(b).and_then(|ab| ab.checked_add(c));
        let perp = legs(position.row.perp.atoms(), perp_out.atoms(), perp_in.atoms())
            .ok_or_else(|| overflow("a moved maker's perp leg"))?;
        let usd = legs(position.row.usd.atoms(), usd_out.atoms(), usd_in.atoms())
            .ok_or_else(|| overflow("a moved maker's USDC leg"))?;
        position.row = PositionRow {
            perp: PerpDelta::new(perp),
            usd: UsdcDelta::new(usd),
            margin: UsdcAtoms::new(margin),
            last_cuml_funding,
        };
        position.kind = kind;
        Ok(())
    }

    fn tick_record(
        &self,
        at: &TapeEvent,
        tick: i32,
    ) -> Result<(Funding, FundingPerSqrtPriceX192), ValidationError> {
        self.tick_funding
            .get(&tick)
            .copied()
            .ok_or_else(|| gap(at, "a range bound the tape never initialized"))
    }

    /// A swap's crossings: each initialized tick in `(end, start]` going
    /// down, `(start, end]` going up, flips its funding words against the
    /// stored levels.
    fn cross(
        &mut self,
        at: &TapeEvent,
        start: i32,
        end: i32,
        down: bool,
    ) -> Result<(), ValidationError> {
        // The contract logs a crossing only for a swap that left its tick.
        let moves = if down { end < start } else { end > start };
        if !moves {
            return Err(gap(at, "a crossing that does not move in its direction"));
        }
        let crossed = if down {
            end + 1..=start
        } else {
            start + 1..=end
        };
        let (funding, per_sqrt) = (
            self.cumulatives.funding,
            self.cumulatives.funding_div_sqrt_p,
        );
        let updated = self
            .tick_funding
            .range(crossed.clone())
            .map(|(_, (opp, per_sqrt_opp))| {
                let funding = funding
                    .x96()
                    .checked_sub(opp.x96())
                    .ok_or_else(|| overflow("crossed tick funding"))?;
                let per_sqrt = per_sqrt
                    .x192()
                    .checked_sub(per_sqrt_opp.x192())
                    .ok_or_else(|| overflow("crossed tick funding per sqrt price"))?;
                Ok((
                    Funding::from_x96(funding),
                    FundingPerSqrtPriceX192::from_x192(per_sqrt),
                ))
            })
            .collect::<Result<Vec<_>, ValidationError>>()?;
        for ((_, words), next) in self.tick_funding.range_mut(crossed).zip(updated) {
            *words = next;
        }
        Ok(())
    }
}

fn row(state: V1PositionState) -> PositionRow {
    PositionRow {
        perp: state.perp,
        usd: state.usd,
        margin: state.margin,
        last_cuml_funding: state.last_cuml_funding,
    }
}

fn gap(at: &TapeEvent, reason: &'static str) -> ValidationError {
    ValidationError::InvalidTape {
        block: at.block_number,
        log_index: at.log_index,
        reason,
    }
}

fn unopened(at: &TapeEvent) -> ValidationError {
    gap(at, "an event about a position the tape never opened")
}

fn overflow(context: &str) -> ValidationError {
    ValidationError::Overflow {
        context: context.into(),
    }
}

/// `makerCumlFunding`: a range's funding below it and its within-range
/// integral now, from the two ticks' funding words. Each word holds the
/// side away from the price when the tick was last crossed; below the
/// tick, the market's level less it.
fn maker_cuml_funding(
    cumls: &V1Cumulatives,
    lower: (Funding, FundingPerSqrtPriceX192),
    upper: (Funding, FundingPerSqrtPriceX192),
    range: TickRange,
    tick: i32,
) -> Result<V1MakerFunding, ValidationError> {
    let (funding, per_sqrt) = (cumls.funding.x96(), cumls.funding_div_sqrt_p.x192());
    let below_tick = |(opp, per_sqrt_opp): (Funding, FundingPerSqrtPriceX192), at: i32| {
        let (opp, per_sqrt_opp) = (opp.x96(), per_sqrt_opp.x192());
        if tick >= at {
            Ok::<_, ValidationError>((opp, per_sqrt_opp))
        } else {
            Ok((
                sub_i(funding, opp, "funding below a tick")?,
                sub_i(
                    per_sqrt,
                    per_sqrt_opp,
                    "funding per sqrt price below a tick",
                )?,
            ))
        }
    };
    let (below, below_lower_per_sqrt) = below_tick(lower, range.lower())?;
    let (below_upper, below_upper_per_sqrt) = below_tick(upper, range.upper())?;
    let within = sub_i(below_upper, below, "funding within the range")?;
    let per_sqrt_within = sub_i(
        below_upper_per_sqrt,
        below_lower_per_sqrt,
        "funding per sqrt price within",
    )?;
    let q192 = U256::from_limbs([0, 0, 0, 1]);
    let inverse = q192
        .checked_div(range.sqrt_bounds().1.x96())
        .ok_or_else(|| overflow("inverse of a zero sqrt price"))?;
    let inverse_upper = to_i256(inverse, "inverse sqrt price")?;
    let within_inventory = sub_i(
        per_sqrt_within,
        within
            .checked_mul(inverse_upper)
            .ok_or_else(|| overflow("funding within the range"))?,
        "within-range funding integral",
    )?;
    Ok(V1MakerFunding {
        below: Funding::from_x96(below),
        within_inventory: FundingPerSqrtPriceX192::from_x192(within_inventory),
    })
}
