//! Reads of the market at one block, [`StateAt`].
//!
//! The counterpart of [`queries`](super::queries): there, every read is
//! independently current; here, a handle resolves one block and every read
//! on it is pinned to that block's hash. Two values that must agree — open
//! interest against capacity, a position against the mark — are read
//! through one handle, and agree by construction.

mod authority;
mod controller;
mod preview;

pub use authority::{V1Authority, V1FeeFund};

pub(crate) use controller::check_serves;
pub use controller::{ClaimStatus, ExitRateLimit, WithdrawalClaim, WithdrawalControllerState};
pub use preview::TvlCap;

use std::collections::BTreeMap;
use std::sync::Arc;

use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, Signed, U256};
use alloy::providers::MulticallError;
use alloy::sol_types::{SolCall, SolType};
use alloy::transports::{RpcError, TransportError};
use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};

use crate::constants::{
    MAX_TICK, MIN_TICK, MULTICALL3, V1_MAX_SWAP_SQRT_PRICE_X96, V1_MIN_SWAP_SQRT_PRICE_X96,
};
use crate::contracts::{IERC20, IMulticall3, IPoolManagerState, v1};
use crate::convert::unpack_balance_delta;
use crate::errors::{ContractError, PerpCityError, Result, ValidationError};
use crate::events::V1Cumulatives;
use crate::math::BlockContext;
use crate::math::capacity::{Capacity, MarketCapacity};
use crate::math::pricing::{BeaconIndex, Emas, Mark, PricePair, calculate_emas};
use crate::math::range::{MakerBand, TickRange};
use crate::math::swap::{PoolSnapshot, TakerFeeRates, TickLiquidity, active_liquidity};
use crate::storage::{v4_tick_bitmap_slot, v4_tick_slot};
use crate::transport::fault::{lacks_block, state_pruned};
use crate::units::{
    Funding, FundingRate, LDelta, LUnits, PerSide, PerpAtoms, PerpDelta, Price, Ratio, SqrtPrice,
    UsdcAtoms, UsdcDelta, UtilizationRate,
};

use super::market::MarketReader;
use super::queries::{
    LpFeeCurve, MarketImmutables, StandardFees, fee_ratio, multicall_error, registered_module,
};
use super::{i24_to_i32, u24_to_u32};

/// Maximum position ids per multicall inside a batched row read.
///
/// [`StateAt::positions`] and the other batched row reads chunk larger
/// inputs internally at this size (every chunk still pins to the handle's
/// block), keeping each row multicall inside RPC response-size and
/// calldata limits. Exposed so callers sizing their own sweeps can align
/// with it.
pub const MAX_ROW_BATCH: usize = 500;

/// Concurrency bound for the chunks of a batch larger than
/// [`MAX_ROW_BATCH`]: each chunk is at least one multicall, so a few in
/// flight saturate a shared endpoint's fair share without flooding it.
pub(super) const CHUNK_READ_CONCURRENCY: usize = 4;

/// One market's storage, every read pinned to one block.
///
/// The handle is the block: it resolves the header once and pins each
/// read to that hash, so values read through one handle cannot come from
/// different blocks. [`MarketReader::state`] pins the lagged snapshot
/// block the other pinned reads use; [`MarketReader::state_at`] pins a
/// block the caller names, which past a recent window needs an archive
/// endpoint.
///
/// Owned and cheap to clone (the reader is Arc-backed), so a fan-out over
/// thousands of positions can move it into tasks. It is the state half of
/// what [`History`](crate::history::History) is for logs.
#[derive(Clone, Debug)]
pub struct StateAt {
    market: MarketReader,
    block: BlockContext,
}

/// One side's margin-ratio thresholds.
///
/// Each is the contract's own `uint24` at 1e6, so the integers here are the
/// module's values rather than a fraction recovered from one; `fraction()`
/// on any of them is the number a person reads.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MarginRatioTriple {
    /// Minimum equity over value to open or increase a position.
    pub init: Ratio,
    /// The live equity-to-value threshold used for liquidation eligibility.
    pub liquidation: Ratio,
    /// Equity over value below which the position can be backstopped.
    pub backstop: Ratio,
}

/// The market's `IMarginRatios` module: maker and taker thresholds.
///
/// Read with [`MarketReader::get_margin_ratios`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MarginRatios {
    /// Maker (LP) thresholds.
    pub maker: MarginRatioTriple,
    /// Taker thresholds.
    pub taker: MarginRatioTriple,
}

/// The market's own solvency books, in the chain's units: the contract's
/// `SolvencyState`.
///
/// The contract tracks active collateral separately from the fee fund.
/// Finalized fees move collateral into the fee fund, and insurance used
/// to cover a liquidation moves collateral back into active margin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SolvencyState {
    /// Insolvency the contract has recognised and booked.
    pub bad_debt: UsdcAtoms,
    /// Active collateral and unsettled claims in USDC atoms.
    pub total_margin: UsdcAtoms,
}

/// The rates the last touch set, as the contract's `rates()` returns them
/// and as `RatesAndEmasRefreshed` emits them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketRates {
    /// USD per perp per day. Positive when longs pay shorts.
    pub funding_per_day: FundingRate,
    /// Utilization fee per day, per side.
    pub util_fee_per_day: PerSide<UtilizationRate>,
    /// Unix timestamp of the touch that set them.
    pub last_touch: u64,
    /// The mark at that touch, which the next accrual prices utilization
    /// fees at.
    pub last_mark: Price,
}

/// One position's stored row: its two legs, its settled margin and its
/// funding checkpoint, in the chain's units. The margin ratios are not on
/// the row: the contract reads them live from the margin-ratio module.
///
/// A position with an owner can have zero margin and zero legs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionRow {
    /// The perp leg: `amount0` of the stored `BalanceDelta`.
    pub perp: PerpDelta,
    /// The USD leg: `amount1` of the stored `BalanceDelta`.
    pub usd: UsdcDelta,
    /// The settled margin.
    pub margin: UsdcAtoms,
    /// The market's funding cumulative at the position's last settle,
    /// `lastCumlFundingX96`.
    pub last_cuml_funding: Funding,
}

fn v1_position_calls(pos_id: U256) -> [Vec<u8>; 2] {
    [
        v1::Perp::positionsCall { posId: pos_id }.abi_encode(),
        v1::Perp::positionOwnerCall { posId: pos_id }.abi_encode(),
    ]
}

fn decode_v1_position(
    pos_id: U256,
    [row, owner]: &[IMulticall3::Result; 2],
) -> Result<Option<PositionRow>> {
    let position = decode_exact_row::<v1::Perp::positionsCall>(pos_id, row, "position")?;
    let holder = decode_row::<v1::Perp::positionOwnerCall>(pos_id, owner, "owner")?;
    Ok((holder != Address::ZERO).then(|| position.into()))
}

impl MarketReader {
    pub(super) async fn v1_position(
        &self,
        pos_id: U256,
        block: BlockId,
    ) -> Result<Option<PositionRow>> {
        let rows = self.read_rows(&[pos_id], v1_position_calls, block).await?;
        decode_v1_position(
            pos_id,
            rows.as_slice()
                .try_into()
                .expect("read_rows checked the result count"),
        )
    }

    async fn read_rows<const CALLS: usize>(
        &self,
        pos_ids: &[U256],
        encode: impl Fn(U256) -> [Vec<u8>; CALLS],
        block: BlockId,
    ) -> Result<Vec<IMulticall3::Result>> {
        let calls = pos_ids
            .iter()
            .flat_map(|&pos_id| encode(pos_id))
            .map(|calldata| IMulticall3::Call3 {
                target: self.perp,
                allowFailure: true,
                callData: calldata.into(),
            })
            .collect();
        let rows = IMulticall3::new(MULTICALL3, self.chain.provider())
            .aggregate3(calls)
            .block(block)
            .call()
            .await?;
        if rows.len() != CALLS * pos_ids.len() {
            return Err(ContractError::MulticallFailed {
                reason: format!(
                    "row multicall returned {} results, expected {}",
                    rows.len(),
                    CALLS * pos_ids.len()
                ),
            }
            .into());
        }
        Ok(rows)
    }
}

/// The stored row: three words.
impl From<v1::Position> for PositionRow {
    fn from(position: v1::Position) -> Self {
        let (perp, usd) = unpack_balance_delta(position.delta);
        Self {
            perp: PerpDelta::new(perp),
            usd: UsdcDelta::new(usd),
            margin: UsdcAtoms::new(position.margin),
            last_cuml_funding: Funding::from_x96(position.lastCumlFundingX96),
        }
    }
}

/// One id's row in a batched read: every id passed to [`StateAt::positions`]
/// comes back as exactly one of these, in input order.
#[derive(Debug)]
pub struct RowOutcome<T> {
    /// The requested position id.
    pub pos_id: U256,
    /// What the read produced for it: `Ok(Some)` the row, `Ok(None)` an id
    /// the contract holds no row for, `Err` when that id's read or decode
    /// failed. The rest of the batch is unaffected by an `Err`; retry it
    /// exactly when [`PerpCityError::is_transient`] says so.
    pub row: Result<Option<T>>,
}

/// A failure of one chunk's shared read (its row multicall, a storage
/// batch over its rows, or the market's identity before a batch), reshaped so
/// every id it served can carry it as its own error. A transport cause is
/// shared behind an `Arc` so [`PerpCityError::is_transient`] can distinguish
/// a deterministic refusal from an unavailable node on every affected row.
/// Block and market identity failures retain their typed variants.
pub(super) enum ChunkReadFailure {
    Storage {
        context: String,
        source: Option<Arc<TransportError>>,
    },
    BlockUnavailable {
        number: u64,
    },
    StateUnavailable {
        number: u64,
    },
    UnknownBuild {
        perp: Address,
        hook: Address,
    },
}

impl ChunkReadFailure {
    /// `error`, as `what` failing, ready to fan out.
    pub(super) fn new(what: &str, error: PerpCityError) -> Self {
        let storage = |context, source| Self::Storage { context, source };
        match error {
            PerpCityError::Rpc(e)
            | PerpCityError::Abi(alloy::contract::Error::TransportError(e)) => {
                storage(what.to_string(), Some(Arc::new(e)))
            }
            PerpCityError::Contract(ContractError::StorageReadFailed { context, source }) => {
                storage(context, source)
            }
            PerpCityError::Contract(ContractError::BlockUnavailable { number }) => {
                Self::BlockUnavailable { number }
            }
            PerpCityError::Contract(ContractError::StateUnavailable { number }) => {
                Self::StateUnavailable { number }
            }
            PerpCityError::Contract(ContractError::UnknownBuild { perp, hook }) => {
                Self::UnknownBuild { perp, hook }
            }
            other => storage(format!("{what}: {other}"), None),
        }
    }

    /// One id's copy of the failure.
    pub(super) fn error(&self) -> PerpCityError {
        match self {
            Self::Storage { context, source } => ContractError::StorageReadFailed {
                context: context.clone(),
                source: source.clone(),
            },
            Self::BlockUnavailable { number } => {
                ContractError::BlockUnavailable { number: *number }
            }
            Self::StateUnavailable { number } => {
                ContractError::StateUnavailable { number: *number }
            }
            Self::UnknownBuild { perp, hook } => ContractError::UnknownBuild {
                perp: *perp,
                hook: *hook,
            },
        }
        .into()
    }
}

impl MarketReader {
    /// State reads pinned to the lagged, reorg-safe snapshot block (see
    /// [`SNAPSHOT_BLOCK_LAG`](crate::constants::SNAPSHOT_BLOCK_LAG)).
    ///
    /// # Errors
    ///
    /// [`ContractError::BlockUnavailable`] when the serving replica is
    /// missing the pinned header.
    pub async fn state(&self) -> Result<StateAt> {
        let (block, _) = self.chain.lagged_snapshot_block().await?;
        Ok(StateAt {
            market: self.clone(),
            block,
        })
    }

    /// State reads pinned to the head block the endpoint serves now: one a
    /// transaction this process saw confirmed is in, which the lagged
    /// snapshot block does not promise. Not reorg-safe; a read that must
    /// survive a reorg takes [`Self::state`].
    ///
    /// # Errors
    ///
    /// [`ContractError::HeadUnavailable`] when the endpoint has no head header.
    pub async fn state_at_head(&self) -> Result<StateAt> {
        Ok(StateAt {
            market: self.clone(),
            block: self.chain.head_block().await?,
        })
    }

    /// State reads pinned to block `number`.
    ///
    /// The header is resolved here; the state behind it is only checked
    /// by the reads. A full (non-archive) endpoint keeps every header but
    /// prunes old state, so it hands out the handle and then fails each
    /// read with [`ContractError::StateUnavailable`], which is not
    /// transient: the fix is an archive endpoint, not a retry.
    ///
    /// # Errors
    ///
    /// [`ContractError::BlockUnavailable`] when the endpoint does not
    /// serve that header.
    pub async fn state_at(&self, number: u64) -> Result<StateAt> {
        let (block, _) = self.chain.block_at(number).await?;
        Ok(StateAt {
            market: self.clone(),
            block,
        })
    }

    // ── One pinned read, on a fresh lagged handle ─────────────────────
    //
    // Each of these is `state().await?.<read>()`: the single-read
    // convenience. Anything that reads twice and needs the values to
    // agree takes `state()` once and reads on it.

    /// [`StateAt::capacity`] at the lagged snapshot block.
    pub async fn get_capacity(&self) -> Result<MarketCapacity> {
        self.state().await?.capacity().await
    }

    /// [`StateAt::margin_ratios`] at the lagged snapshot block.
    pub async fn get_margin_ratios(&self) -> Result<MarginRatios> {
        self.state().await?.margin_ratios().await
    }

    /// [`StateAt::pool`] at the lagged snapshot block.
    ///
    /// The deployment immutables are read first: they are not the block's
    /// to give, and a market whose immutables are rejected never resolves
    /// a block at all.
    pub async fn get_pool_snapshot(&self) -> Result<PoolSnapshot> {
        self.immutables().await?;
        self.state().await?.pool().await
    }
}

impl StateAt {
    /// The block every read on this handle is pinned to.
    pub fn block(&self) -> BlockContext {
        self.block
    }

    /// The market being read.
    pub fn market(&self) -> &MarketReader {
        &self.market
    }

    pub(super) fn id(&self) -> BlockId {
        BlockId::hash(self.block.hash)
    }

    /// A read's failure, typed for this handle's block by
    /// [`pinned_read_error`].
    pub(super) fn read_error(&self, error: alloy::contract::Error) -> PerpCityError {
        pinned_read_error(error.into(), self.block.number)
    }

    /// The market's solvency books.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve; [`ValidationError::Overflow`] if a figure does not fit
    /// `i128` — a broken read, not a balance.
    pub async fn solvency(&self) -> Result<SolvencyState> {
        self.served().await?;
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        let state = perp
            .solvencyState()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        Ok(SolvencyState {
            bad_debt: UsdcAtoms::new(state.badDebt),
            total_margin: UsdcAtoms::new(state.totalMargin),
        })
    }

    /// Positions ever opened: ids `1..next_pos_id()` are the range a scan
    /// of the market covers.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve; [`ValidationError::Overflow`] if the count does not fit
    /// `u64` — a broken read, since no market has opened that many.
    pub async fn next_pos_id(&self) -> Result<u64> {
        self.served().await?;
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        let next = perp
            .nextPosId()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        u64::try_from(next).map_err(|_| {
            ValidationError::Overflow {
                context: format!("nextPosId {next} exceeds u64"),
            }
            .into()
        })
    }

    /// Verify the market's deployment-fixed registration with the configured guard.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for another hook or a mismatched registration.
    async fn served(&self) -> Result<()> {
        self.market.immutables().await.map(drop)
    }

    /// The check for a batch over `pos_ids`, or the batch's whole answer
    /// when there is nothing to read: no outcome for no ids, with no
    /// request, and the identity read's failure on every id when it fails.
    async fn batch_served<T>(
        &self,
        pos_ids: &[U256],
    ) -> std::result::Result<(), Vec<RowOutcome<T>>> {
        if pos_ids.is_empty() {
            return Err(Vec::new());
        }
        self.served().await.map_err(|e| {
            tracing::debug!(ids = pos_ids.len(), error = %e, "market identity read failed");
            let failure = ChunkReadFailure::new("market identity read", e);
            pos_ids
                .iter()
                .map(|&pos_id| RowOutcome {
                    pos_id,
                    row: Err(failure.error()),
                })
                .collect()
        })
    }

    /// One position's stored row, or `None` for an id that was never
    /// opened or has been closed (the contract records no owner for
    /// either).
    ///
    /// `None` rather than an error because this is the read for
    /// enumerating `1..next_pos_id()`, where most ids are closed;
    /// [`MarketReader::get_position`] asks about a position expected to
    /// exist and fails with `PositionNotFound` instead.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve, before the row is read; the pinned read's error.
    pub async fn position(&self, pos_id: U256) -> Result<Option<PositionRow>> {
        self.served().await?;
        self.market
            .v1_position(pos_id, self.id())
            .await
            .map_err(|e| pinned_read_error(e, self.block.number))
    }

    /// The stored rows of many positions, in one row multicall per
    /// [`MAX_ROW_BATCH`] ids, all at this block.
    ///
    /// Exactly one [`RowOutcome`] per input id, in input order, with
    /// [`Self::position`]'s reading of each row: `None` for an id that was
    /// never opened or has been closed. A row that reverts or does not
    /// decode fails alone; a chunk whose multicall fails marks every id of
    /// that chunk failed with the shared cause, and the other chunks stand;
    /// an identity read that fails, or a market this crate does not serve,
    /// marks every id failed. Nothing fails the batch, so a sweep over
    /// `1..next_pos_id()` always gets an answer for every id.
    pub async fn positions(&self, pos_ids: &[U256]) -> Vec<RowOutcome<PositionRow>> {
        match self.batch_served(pos_ids).await {
            Err(outcomes) => outcomes,
            Ok(()) => {
                self.rows(
                    pos_ids,
                    MAX_ROW_BATCH,
                    v1_position_calls,
                    decode_v1_position,
                )
                .await
            }
        }
    }

    /// The owner of each position, in one row multicall per
    /// [`MAX_ROW_BATCH`] ids, all at this block: exactly one
    /// [`RowOutcome`] per id, in input order.
    ///
    /// `Ok(None)` is an id never opened or closed: `positionOwner` answers
    /// the zero address for it, and any revert fails that id. An identity
    /// read that fails, or a market this crate does not serve, marks every
    /// id failed.
    pub async fn owners(&self, pos_ids: &[U256]) -> Vec<RowOutcome<Address>> {
        match self.batch_served(pos_ids).await {
            Err(outcomes) => outcomes,
            Ok(()) => {
                self.rows(
                    pos_ids,
                    MAX_ROW_BATCH,
                    |pos_id| [v1::Perp::positionOwnerCall { posId: pos_id }.abi_encode()],
                    |pos_id, [row]| {
                        let owner =
                            decode_row::<v1::Perp::positionOwnerCall>(pos_id, row, "owner")?;
                        Ok((owner != Address::ZERO).then_some(owner))
                    },
                )
                .await
            }
        }
    }

    /// A batched row read: `pos_ids` in chunks of `max_rows`, each
    /// chunk one `aggregate3` at this block with `CALLS` views per id, each
    /// row allowed to fail on its own, and `decode` turning one id's rows
    /// into its value. Chunks read concurrently, bounded, and come back in
    /// input order.
    pub(super) async fn rows<T, const CALLS: usize>(
        &self,
        pos_ids: &[U256],
        max_rows: usize,
        encode: impl Fn(U256) -> [Vec<u8>; CALLS] + Sync,
        decode: impl Fn(U256, &[IMulticall3::Result; CALLS]) -> Result<Option<T>> + Sync,
    ) -> Vec<RowOutcome<T>> {
        // Collected into a Vec first so the returned future's Send bound is
        // provable from the concrete future type, not the borrowing
        // iterator adapter.
        let (encode, decode) = (&encode, &decode);
        let chunk_reads: Vec<_> = pos_ids
            .chunks(max_rows)
            .map(|chunk| async move {
                match self.chunk_rows(chunk, encode).await {
                    Ok(rows) => chunk
                        .iter()
                        .zip(rows.as_chunks::<CALLS>().0)
                        .map(|(&pos_id, rows)| RowOutcome {
                            pos_id,
                            row: decode(pos_id, rows).inspect_err(|e| {
                                tracing::debug!(%pos_id, error = %e, "position row failed");
                            }),
                        })
                        .collect::<Vec<_>>(),
                    Err(e) => {
                        tracing::debug!(ids = chunk.len(), error = %e, "row multicall failed");
                        let failure = ChunkReadFailure::new("row multicall", e);
                        chunk
                            .iter()
                            .map(|&pos_id| RowOutcome {
                                pos_id,
                                row: Err(failure.error()),
                            })
                            .collect()
                    }
                }
            })
            .collect();
        stream::iter(chunk_reads)
            .buffered(CHUNK_READ_CONCURRENCY)
            .concat()
            .await
    }

    /// One chunk's rows: `CALLS` per id, in one `aggregate3` pinned here.
    async fn chunk_rows<const CALLS: usize>(
        &self,
        pos_ids: &[U256],
        encode: impl Fn(U256) -> [Vec<u8>; CALLS],
    ) -> Result<Vec<IMulticall3::Result>> {
        self.market
            .read_rows(pos_ids, encode, self.id())
            .await
            .map_err(|e| pinned_read_error(e, self.block.number))
    }

    /// One position's band, or `None` if it holds no liquidity there: a
    /// taker, or a maker whose liquidity is gone. Only the band's ticks and
    /// liquidity are read from `makerDetails`, its first three fields.
    ///
    /// The chain's ticks pass through [`TickRange::new`], so this is where
    /// a malformed range would fail — never the math downstream.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve, before the row is read; the pinned read's error; a malformed
    /// range.
    pub async fn maker_band(&self, pos_id: U256) -> Result<Option<MakerBand>> {
        self.served().await?;
        let data = v1::Perp::new(self.market.perp, self.market.chain.provider())
            .makerDetails(pos_id)
            .block(self.id())
            .call_raw()
            .await
            .map_err(|e| self.read_error(e))?;
        let maker = decode_exact::<v1::Perp::makerDetailsCall>(pos_id, &data, "maker details")?;
        band(maker.tickLower, maker.tickUpper, maker.liquidity)
    }

    /// [`Self::maker_band`] for many ids, in one row multicall per
    /// [`MAX_ROW_BATCH`] ids, all at this block: exactly one
    /// [`RowOutcome`] per id, `Ok(None)` for an id that holds no liquidity.
    /// An identity read that fails, or a market this crate does not serve,
    /// marks every id failed.
    pub async fn maker_bands(&self, pos_ids: &[U256]) -> Vec<RowOutcome<MakerBand>> {
        match self.batch_served(pos_ids).await {
            Err(outcomes) => outcomes,
            Ok(()) => {
                self.rows(
                    pos_ids,
                    MAX_ROW_BATCH,
                    |pos_id| [v1::Perp::makerDetailsCall { posId: pos_id }.abi_encode()],
                    |pos_id, [row]| {
                        let maker = decode_exact_row::<v1::Perp::makerDetailsCall>(
                            pos_id,
                            row,
                            "maker details",
                        )?;
                        band(maker.tickLower, maker.tickUpper, maker.liquidity)
                    },
                )
                .await
            }
        }
    }

    /// The module in force for each kind at this block: `modules()`.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve; the pinned read's error.
    pub async fn modules(&self) -> Result<v1::Modules> {
        self.served().await?;
        v1::Perp::new(self.market.perp, self.market.chain.provider())
            .modules()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))
    }

    /// The rates the last touch set at this block: `rates()`.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve; [`ValidationError::Overflow`] if the funding rate does not
    /// fit `i128`, which an `int88` always does.
    pub async fn rates(&self) -> Result<MarketRates> {
        self.served().await?;
        let rates = v1::Perp::new(self.market.perp, self.market.chain.provider())
            .rates()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        let funding =
            i128::try_from(rates.fundingPerDay).map_err(|_| ValidationError::Overflow {
                context: "funding per day".into(),
            })?;
        Ok(MarketRates {
            funding_per_day: FundingRate::from_wad(funding),
            util_fee_per_day: PerSide::new(
                UtilizationRate::from_wad(rates.longUtilFeePerDay),
                UtilizationRate::from_wad(rates.shortUtilFeePerDay),
            ),
            last_touch: rates.lastTouch.to::<u64>(),
            last_mark: Price::from_x96(rates.lastMark),
        })
    }

    /// The stored EMA pair and the touch it is current as of, at this
    /// block: the pair from its storage word (slot 23), the touch from
    /// `rates()`. The same `Emas` the `RatesAndEmasRefreshed` event
    /// carries, before any advance to a later timestamp; [`Self::mark`] is
    /// the advanced form.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve; the pinned read's error.
    pub async fn emas(&self) -> Result<Emas> {
        let chain = &self.market.chain;
        self.served().await?;
        let (rates, stored) = tokio::try_join!(self.rates(), async {
            chain
                .v1_stored_emas_at(self.market.perp, self.id())
                .await
                .map_err(|e| pinned_read_error(e, self.block.number))
        })?;
        Ok(Emas {
            amm_price: Price::from_x96(U256::from(stored.amm)),
            index: Price::from_x96(U256::from(stored.index)),
            last_touch: rates.last_touch,
        })
    }

    /// The pool's current tick.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve; the pinned read's error.
    pub async fn pool_tick(&self) -> Result<i32> {
        Ok(i24_to_i32(self.pool_state().await?.tick))
    }

    /// The pool's current sqrt price at this block.
    ///
    /// # Errors
    ///
    /// As [`Self::pool_tick`].
    pub async fn pool_sqrt_price(&self) -> Result<SqrtPrice> {
        Ok(SqrtPrice::from_x96(
            self.pool_state().await?.sqrtPrice.to::<U256>(),
        ))
    }

    async fn pool_state(&self) -> Result<v1::Perp::poolStateReturn> {
        self.served().await?;
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        perp.poolState()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))
    }

    /// The USDC the perp holds, which backs its positions' margin and also
    /// its insurance fund and uncollected fees.
    ///
    /// # Errors
    ///
    /// [`ValidationError::Overflow`] if the balance does not fit `u128`.
    pub async fn collateral(&self) -> Result<UsdcAtoms> {
        let chain = &self.market.chain;
        let raw: U256 = IERC20::new(chain.deployments().usdc, chain.provider())
            .balanceOf(self.market.perp)
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        Ok(UsdcAtoms::try_from(raw)?)
    }

    /// The market's taker capacity, the open interest drawing on it and
    /// its physical close capacity, in one multicall: `capacity()`,
    /// `openInterest()` and `physicalCloseCapacity()`.
    ///
    /// [`MarketCapacity`] derives each side's headroom and utilization as
    /// the contract computes them.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve; the pinned read's error.
    pub async fn capacity(&self) -> Result<MarketCapacity> {
        self.served().await?;
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        let (capacity, oi, close) = self
            .market
            .chain
            .multicall_at(self.id())
            .add(perp.capacity())
            .add(perp.openInterest())
            .add(perp.physicalCloseCapacity())
            .aggregate()
            .await
            .map_err(|e| self.multicall_read_error(e))?;
        Ok(MarketCapacity {
            block: self.block,
            capacity: Capacity::new(
                PerpAtoms::new(capacity.long),
                PerpAtoms::new(capacity.short),
            ),
            open_interest: PerSide::new(PerpAtoms::new(oi.long), PerpAtoms::new(oi.short)),
            close_capacity: Capacity::new(
                PerpAtoms::new(close.longClose),
                PerpAtoms::new(close.shortClose),
            ),
        })
    }

    /// The `IMarginRatios` module's maker and taker init / liquidation /
    /// backstop thresholds, as fractions.
    ///
    /// `modules()` and the two getters are read at this block, so a
    /// governance module swap or ratio update cannot straddle the result.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve; [`ContractError::ModuleNotRegistered`] when
    /// `modules().marginRatios` is the zero address.
    pub async fn margin_ratios(&self) -> Result<MarginRatios> {
        self.served().await?;
        let provider = self.market.chain.provider();
        let perp = v1::Perp::new(self.market.perp, provider);
        let modules = perp
            .modules()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        let ratios = registered_module(modules.marginRatios, "IMarginRatios")?;
        let (maker, taker) = self
            .market
            .chain
            .call_pair(
                self.market.perp,
                self.id(),
                (ratios, v1::IMarginRatios::makerMarginRatiosCall {}),
                (ratios, v1::IMarginRatios::takerMarginRatiosCall {}),
            )
            .await
            .map_err(|e| pinned_read_error(e, self.block.number))?;
        let triple = |init, liq, backstop| -> Result<MarginRatioTriple> {
            Ok(MarginRatioTriple {
                init: Ratio::from_e6(u24_to_u32(init))?,
                liquidation: Ratio::from_e6(u24_to_u32(liq))?,
                backstop: Ratio::from_e6(u24_to_u32(backstop))?,
            })
        };
        Ok(MarginRatios {
            maker: triple(maker.init, maker.liq, maker.backstop)?,
            taker: triple(taker.init, taker.liq, taker.backstop)?,
        })
    }

    /// What the contract marks from at this block: the pool price, the
    /// beacon index, and the stored EMAs advanced to the block timestamp,
    /// with the mark the market's pricing module makes of them.
    /// The views, index and stored EMAs are pinned to this block. The
    /// market reads and checks the index through `readBeaconIndex`, and
    /// its pricing module prices the accepted index and advanced EMAs.
    ///
    /// # Errors
    ///
    /// [`ContractError::ModuleNotRegistered`] when the perp has no beacon
    /// or no pricing module; [`ContractError::UnknownBuild`] for a market
    /// this crate does not serve.
    pub async fn mark(&self) -> Result<Mark> {
        self.served().await?;
        let views = self.v1_views().await?;
        Ok(self.v1_mark_from(&views).await?.0)
    }

    /// The pool at this block: its price and active liquidity,
    /// its initialized ticks from the PoolManager's bitmap, and the swap
    /// bounds the price-impact module sets at this block's [`Mark`]. What
    /// a taker swap is quoted against.
    ///
    /// # Errors
    ///
    /// [`ContractError::ModuleNotRegistered`] when the perp has no beacon
    /// or no price-impact module; [`ContractError::StorageReadFailed`]
    /// when the tick map does not reproduce the pool's active liquidity.
    pub async fn pool(&self) -> Result<PoolSnapshot> {
        Ok(self.pool_at_mark().await?.0)
    }

    /// [`Self::pool`] with the [`Mark`] its bounds were set at and the
    /// views both were built from.
    pub(super) async fn pool_at_mark(&self) -> Result<(PoolSnapshot, Mark, V1Views)> {
        let immutables = self.market.immutables().await?;
        let views = self.v1_views().await?;
        let (mark, _) = self.v1_mark_from(&views).await?;
        let bounds = self.v1_impact_bounds(&views, &mark).await?;
        let (impact_sqrt_min, impact_sqrt_max) = (bounds.sqrtMin, bounds.sqrtMax);
        let ticks = self.tick_map(&immutables).await?;

        let pool = &views.pool_state;
        let (sqrt_price, liquidity) = (pool.sqrtPrice, pool.liquidity);
        let tick = i24_to_i32(pool.tick);
        let reconstructed = active_liquidity(&ticks, tick)?;
        if reconstructed != LUnits::new(liquidity) {
            return Err(ContractError::StorageReadFailed {
                context: format!(
                    "tick map liquidity mismatch: reconstructed {}, pool {}",
                    reconstructed.units(),
                    liquidity
                ),
                source: None,
            }
            .into());
        }
        let protocol_sqrt_min = SqrtPrice::from_x96(V1_MIN_SWAP_SQRT_PRICE_X96);
        let protocol_sqrt_max = SqrtPrice::from_x96(V1_MAX_SWAP_SQRT_PRICE_X96);
        let pool = PoolSnapshot {
            block: self.block,
            sqrt_price: SqrtPrice::from_x96(sqrt_price.to::<U256>()),
            tick,
            liquidity: LUnits::new(liquidity),
            ticks,
            protocol_sqrt_min,
            protocol_sqrt_max,
            impact_sqrt_min: SqrtPrice::from_x96(impact_sqrt_min),
            impact_sqrt_max: SqrtPrice::from_x96(impact_sqrt_max),
        };
        Ok((pool, mark, views))
    }

    /// A `v1.0.0` market's mark-input views in one multicall at this block:
    /// `modules()`, `poolState()`, `rates()` and `emaWindow()`.
    pub(super) async fn v1_views(&self) -> Result<V1Views> {
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        let (modules, pool_state, rates, ema_window) = self
            .market
            .chain
            .multicall_at(self.id())
            .add(perp.modules())
            .add(perp.poolState())
            .add(perp.rates())
            .add(perp.emaWindow())
            .aggregate()
            .await
            .map_err(|e| self.multicall_read_error(e))?;
        Ok(V1Views {
            modules,
            pool_state,
            last_touch: rates.lastTouch.to::<u64>(),
            ema_window: u64::from(u24_to_u32(ema_window)),
        })
    }

    /// A `v1.0.0` market's mark from its views, as `_previewAccrue` makes
    /// it: the beacon's index and the stored EMAs (slot 23) read together
    /// at this block, the pair advanced to the block's timestamp, then the
    /// market's pricing module's `fairPrice` of the spots and the advanced
    /// pair by `eth_call` here. The stored pair comes back beside it.
    pub(super) async fn v1_mark_from(&self, views: &V1Views) -> Result<(Mark, PricePair)> {
        let beacon = registered_module(views.modules.beacon, "IBeacon")?;
        let pricing = registered_module(views.modules.pricing, "IPricing")?;
        let chain = &self.market.chain;
        let (index, stored) = tokio::try_join!(
            chain.v1_market_index_at(self.market.perp, beacon, self.id()),
            chain.v1_stored_emas_at(self.market.perp, self.id()),
        )
        .map_err(|e| pinned_read_error(e, self.block.number))?;
        let pool_price = Price::from_x96(views.pool_state.ammPrice);
        let index = Price::from_x96(index);
        let spot = PricePair::try_from_x96(pool_price.x96(), index.x96())?;
        let emas = calculate_emas(
            stored,
            spot,
            views.last_touch,
            self.block.timestamp,
            views.ema_window,
        )?;
        let price = v1::IPricing::new(pricing, chain.provider())
            .fairPrice(
                pool_price.x96(),
                index.x96(),
                U256::from(emas.amm),
                U256::from(emas.index),
            )
            .from(self.market.perp)
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        let mark = Mark {
            block: self.block,
            pool_price,
            index,
            emas,
            price: Price::from_x96(price),
        };
        Ok((mark, stored))
    }

    /// A `v1.0.0` price-impact module's swap bounds at this mark: its
    /// five-argument `sqrtPriceBounds`, whose last argument is the mark.
    async fn v1_impact_bounds(
        &self,
        views: &V1Views,
        mark: &Mark,
    ) -> Result<v1::IPriceImpact::sqrtPriceBoundsReturn> {
        let module = registered_module(views.modules.priceImpact, "IPriceImpact")?;
        v1::IPriceImpact::new(module, self.market.chain.provider())
            .sqrtPriceBounds(
                mark.pool_price.x96(),
                mark.index.x96(),
                U256::from(mark.emas.amm),
                U256::from(mark.emas.index),
                mark.price.x96(),
            )
            .from(self.market.perp)
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))
    }

    /// The pool's initialized ticks at this block: the PoolManager's tick
    /// bitmap over the whole tick range, then the tick word of every set
    /// bit, both by pinned `extsload`.
    async fn tick_map(
        &self,
        immutables: &MarketImmutables,
    ) -> Result<BTreeMap<i32, TickLiquidity>> {
        let MarketImmutables {
            pool_id,
            tick_spacing: spacing,
            ..
        } = *immutables;
        let chain = &self.market.chain;
        let manager = IPoolManagerState::new(chain.deployments().pool_manager, chain.provider());

        let min_word = MIN_TICK.div_euclid(spacing).div_euclid(256);
        let max_word = MAX_TICK.div_euclid(spacing).div_euclid(256);
        let bitmap_slots: Vec<B256> = (min_word..=max_word)
            .map(|word| B256::from(v4_tick_bitmap_slot(pool_id, word)))
            .collect();
        let bitmaps = manager
            .extsload_1(bitmap_slots)
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        let initialized: Vec<i32> = bitmaps
            .into_iter()
            .enumerate()
            .flat_map(|(offset, bitmap)| {
                let word = min_word + offset as i32;
                let bits = U256::from_be_bytes(bitmap.0);
                (0..256i32)
                    .filter(move |&bit| bits.bit(bit as usize))
                    .map(move |bit| (word * 256 + bit) * spacing)
            })
            .filter(|tick| (MIN_TICK..=MAX_TICK).contains(tick))
            .collect();
        if initialized.is_empty() {
            return Ok(BTreeMap::new());
        }

        let tick_slots: Vec<B256> = initialized
            .iter()
            .map(|&tick| B256::from(v4_tick_slot(pool_id, tick)))
            .collect();
        let words = manager
            .extsload_1(tick_slots)
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        Ok(initialized
            .into_iter()
            .zip(words)
            .map(|(tick, word)| {
                // `liquidityNet` in the high half, `liquidityGross` in the low.
                let raw = U256::from_be_bytes(word.0);
                let gross = LUnits::new((raw & U256::from(u128::MAX)).to::<u128>());
                let net = LDelta::new((raw >> 128usize).to::<u128>() as i128);
                (tick, TickLiquidity { gross, net })
            })
            .collect())
    }

    /// A multicall's failure, classified as [`multicall_error`] does and
    /// then typed for this handle's block by [`pinned_read_error`].
    pub(super) fn multicall_read_error(&self, error: MulticallError) -> PerpCityError {
        pinned_read_error(multicall_error(error), self.block.number)
    }
}

impl StateAt {
    /// The rates a taker trade's fee bound is sized from, at this block: the
    /// fees module's `maxSwapFee()` and the perp's `protocolFee()`, in one
    /// JSON-RPC batch after `modules()`. Governance can change the module and
    /// the perp syncs its protocol fee.
    ///
    /// # Errors
    ///
    /// [`ContractError::ModuleNotRegistered`] for a missing fees module;
    /// for a rate no contract produces, [`ValidationError::Overflow`] past
    /// `uint32` and [`ValidationError::InvalidMarginRatio`] past the
    /// `uint24` a [`Ratio`] holds (a rate past 100% within it is read as
    /// it is); the pinned read's error.
    pub async fn taker_fee_rates(&self) -> Result<TakerFeeRates> {
        self.served().await?;
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        let modules = perp
            .modules()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        let fees = registered_module(modules.fees, "IFees")?;
        let (max, protocol) = self
            .market
            .chain
            .call_pair(
                self.market.perp,
                self.id(),
                (fees, v1::IFees::maxSwapFeeCall {}),
                (self.market.perp, v1::Perp::protocolFeeCall {}),
            )
            .await
            .map_err(|e| pinned_read_error(e, self.block.number))?;
        Ok(TakerFeeRates::new(
            fee_ratio(max, "maxSwapFee")?,
            fee_ratio(protocol, "protocolFee")?,
        ))
    }

    /// The stock v1 Fees contract's creator and insurance shares and LP curve.
    /// Custom IFees modules may omit these getters. General snapshots use only IFees.
    ///
    /// # Errors
    ///
    /// Returns the pinned read's error if the module lacks these stock getters.
    pub async fn standard_fees(&self) -> Result<StandardFees> {
        let address = registered_module(self.modules().await?.fees, "IFees")?;
        let module = v1::IFees::new(address, self.market.chain.provider());
        let (creator, insurance, curve) = self
            .market
            .chain
            .multicall_at(self.id())
            .add(module.cFee())
            .add(module.insFee())
            .add(module.lpFeeConfig())
            .aggregate()
            .await
            .map_err(|e| self.multicall_read_error(e))?;
        let ratio = |e6| Ratio::from_e6(u24_to_u32(e6));
        Ok(StandardFees {
            creator_fee: ratio(creator)?,
            insurance_fee: ratio(insurance)?,
            lp_fee: LpFeeCurve {
                start_fee: ratio(curve.startFee)?,
                target_fee: ratio(curve.targetFee)?,
                liquidity_decay: LUnits::new(curve.liquidityDecay),
                volatility_scaler: ratio(curve.volatilityScaler)?,
                max_fee_multiplier: ratio(curve.maxFeeMultiplier)?,
            },
        })
    }

    /// The market's accumulators at this block: its eight-word
    /// `cumulatives()`.
    ///
    /// # Errors
    ///
    /// The pinned read's error.
    pub async fn cumulatives(&self) -> Result<V1Cumulatives> {
        self.served().await?;
        v1::Perp::new(self.market.perp, self.market.chain.provider())
            .cumulatives()
            .block(self.id())
            .call()
            .await
            .map(Into::into)
            .map_err(|e| self.read_error(e))
    }

    /// The raw beacon observation and the market's latency at this block.
    /// A caller-sensitive beacon can return a different index to the market.
    /// One multicall for `modules()` and
    /// `latency()`, then the beacon's `index()`, both pinned here.
    ///
    /// # Errors
    ///
    /// [`ContractError::ModuleNotRegistered`] when the perp has no beacon;
    /// the pinned read's error.
    pub async fn beacon_index(&self) -> Result<BeaconIndex> {
        self.served().await?;
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        let (modules, latency) = self
            .market
            .chain
            .multicall_at(self.id())
            .add(perp.modules())
            .add(perp.latency())
            .aggregate()
            .await
            .map_err(|e| self.multicall_read_error(e))?;
        let beacon = registered_module(modules.beacon, "IBeacon")?;
        let (index, updated_at) = self
            .market
            .chain
            .v1_index_at(beacon, self.id())
            .await
            .map_err(|e| pinned_read_error(e, self.block.number))?;
        if index.is_zero() {
            return Err(ValidationError::InvalidPrice {
                reason: "beacon returned zero index".into(),
            }
            .into());
        }
        let updated_at = u64::try_from(updated_at).map_err(|_| ValidationError::Overflow {
            context: "beacon updatedAt exceeds u64".into(),
        })?;
        Ok(BeaconIndex {
            block: self.block,
            index: Price::from_x96(index),
            updated_at,
            latency,
        })
    }
}

/// A stored band as a [`MakerBand`], or `None` when it holds no liquidity;
/// the ticks pass through [`TickRange::new`].
fn band(lower: Signed<24, 1>, upper: Signed<24, 1>, liquidity: u128) -> Result<Option<MakerBand>> {
    if liquidity == 0 {
        return Ok(None);
    }
    let range = TickRange::new(i24_to_i32(lower), i24_to_i32(upper))?;
    Ok(Some(MakerBand::new(range, LUnits::new(liquidity))))
}

/// One `aggregate3` row decoded as `C`'s return, or why not: a reverted
/// row is [`ContractError::MulticallFailed`], one that does not decode is
/// [`ValidationError::DecodeFailed`]; neither is transient.
pub(super) fn decode_row<C: SolCall>(
    pos_id: U256,
    row: &IMulticall3::Result,
    what: &str,
) -> Result<C::Return> {
    if !row.success {
        return Err(ContractError::MulticallFailed {
            reason: format!("{what} {pos_id} row read reverted"),
        }
        .into());
    }
    C::abi_decode_returns(&row.returnData).map_err(|e| {
        ValidationError::DecodeFailed {
            context: format!("{what} {pos_id}: {e}"),
        }
        .into()
    })
}

/// [`decode_row`] for a row that must also be exactly its return's width
/// ([`decode_exact`]).
fn decode_exact_row<C: SolCall>(
    pos_id: U256,
    row: &IMulticall3::Result,
    what: &str,
) -> Result<C::Return> {
    if row.success {
        exact_width::<C>(pos_id, &row.returnData, what)?;
    }
    decode_row::<C>(pos_id, row, what)
}

/// `data` decoded as `C`'s return only when it is exactly that return's
/// width. The decode reads a static return's words and ignores any after
/// them, so without this check a longer answer, from an implementation
/// the market was upgraded to, would read as this build's row. A wrong
/// width is [`ValidationError::DecodeFailed`], as is an answer that does
/// not decode.
pub(super) fn decode_exact<C: SolCall>(pos_id: U256, data: &[u8], what: &str) -> Result<C::Return> {
    exact_width::<C>(pos_id, data, what)?;
    C::abi_decode_returns(data).map_err(|e| {
        ValidationError::DecodeFailed {
            context: format!("{what} {pos_id}: {e}"),
        }
        .into()
    })
}

/// Fails unless `data` is exactly the width of `C`'s static return.
fn exact_width<C: SolCall>(pos_id: U256, data: &[u8], what: &str) -> Result<()> {
    match <C::ReturnTuple<'_> as SolType>::ENCODED_SIZE {
        Some(width) if data.len() != width => Err(ValidationError::DecodeFailed {
            context: format!(
                "{what} {pos_id}: the answer is {} bytes, the row is {width}",
                data.len()
            ),
        }
        .into()),
        _ => Ok(()),
    }
}

/// A pinned read's failure, with the two answers a node gives about the
/// block itself typed for block `number`: its refusal to serve pruned
/// state is [`ContractError::StateUnavailable`], which is not transient,
/// and its not having the block at all is
/// [`ContractError::BlockUnavailable`], which is — a replica behind the
/// one that named the block will catch up. Every other failure passes
/// through.
pub(super) fn pinned_read_error(error: PerpCityError, number: u64) -> PerpCityError {
    let payload = match &error {
        PerpCityError::Abi(alloy::contract::Error::TransportError(RpcError::ErrorResp(
            payload,
        )))
        | PerpCityError::Rpc(RpcError::ErrorResp(payload)) => payload,
        _ => return error,
    };
    match pinned_block_failure(&payload.message, number) {
        Some(block) => block.into(),
        None => error,
    }
}

/// The failure a node's error `message` names about block `number`
/// itself, as [`pinned_read_error`] types it, or `None` for any other.
pub(super) fn pinned_block_failure(message: &str, number: u64) -> Option<ContractError> {
    if state_pruned(message) {
        Some(ContractError::StateUnavailable { number })
    } else if lacks_block(message) {
        Some(ContractError::BlockUnavailable { number })
    } else {
        None
    }
}

/// The market's views a mark and the pool are built from, read together
/// at one block.
pub(super) struct V1Views {
    /// `modules()`.
    pub(super) modules: v1::Modules,
    /// `poolState()`.
    pub(super) pool_state: v1::Perp::poolStateReturn,
    /// `rates().lastTouch`.
    pub(super) last_touch: u64,
    /// `emaWindow()`, in seconds.
    pub(super) ema_window: u64,
}

#[cfg(test)]
mod tests {
    use alloy::hex;
    use alloy::primitives::{Address, I256, Uint};
    use alloy::sol_types::SolError;
    use alloy::transports::TransportErrorKind;
    use serde_json::json;

    use super::preview::MAX_PREVIEW_BATCH;
    use super::*;
    use crate::client::mock::{self, PERP, Rpc, e6, returns, x96};
    use crate::constants::SNAPSHOT_BLOCK_LAG;
    use crate::contracts::v1::{
        IMarginRatios, IPriceImpact, IPricing, Modules, Perp, PerpGuardHook, Rates,
    };
    use crate::math::capacity::Capacity;
    use crate::units::{PerSide, PerpAtoms};

    const TIMESTAMP: u64 = 1_700_000_000;

    /// The deployed HORMUZ-TRAFFIC module values (2026-09-07): maker
    /// 1.0 / 0.9 / 0.8, taker 0.1 / 0.05 / 0.02. The ratios are stored as
    /// the module's own `uint24`, so the fractions are derived and nothing
    /// round-trips through a float.
    #[test]
    fn margin_ratio_triple_holds_the_modules_own_integers() {
        let triple = |init, liquidation, backstop| MarginRatioTriple {
            init: Ratio::from_e6(init).unwrap(),
            liquidation: Ratio::from_e6(liquidation).unwrap(),
            backstop: Ratio::from_e6(backstop).unwrap(),
        };
        let maker = triple(1_000_000, 900_000, 800_000);
        assert_eq!(
            (
                maker.init.fraction(),
                maker.liquidation.fraction(),
                maker.backstop.fraction()
            ),
            (1.0, 0.9, 0.8)
        );
        let taker = triple(100_000, 50_000, 20_000);
        assert_eq!(
            (
                taker.init.fraction(),
                taker.liquidation.fraction(),
                taker.backstop.fraction()
            ),
            (0.1, 0.05, 0.02)
        );
        for e6 in [0u32, 1, 3, 333_333, 999_999, (1 << 24) - 1] {
            assert_eq!(triple(e6, e6, e6).init.e6(), e6);
        }

        let ratios = MarginRatios { maker, taker };
        let json = serde_json::to_string(&ratios).unwrap();
        let recovered: MarginRatios = serde_json::from_str(&json).unwrap();
        assert_eq!(ratios, recovered);
    }

    /// A handle pinned to block 92 by name, over a mocked reader.
    async fn state() -> (StateAt, Rpc) {
        let (client, rpc) = mock::client();
        rpc.block(92, TIMESTAMP);
        let state = client.market().state_at(92).await.unwrap();
        (state, rpc)
    }

    #[tokio::test]
    async fn state_at_head_pins_the_block_the_endpoint_names() {
        let (client, rpc) = mock::client();
        let hash = rpc.block(100, TIMESTAMP);

        let state = client.market().state_at_head().await.unwrap();
        assert_eq!((state.block().number, state.block().hash), (100, hash));
        assert_eq!(rpc.params("eth_getBlockByNumber")[0][0], "latest");
        assert_eq!(rpc.methods(), ["eth_getBlockByNumber"]);
    }

    #[tokio::test]
    async fn missing_head_is_retryable_without_inventing_a_block_number() {
        let (client, rpc) = mock::client();
        rpc.no_block();
        let err = client.market().state_at_head().await.unwrap_err();
        assert!(matches!(
            err,
            PerpCityError::Contract(ContractError::HeadUnavailable)
        ));
        assert!(err.is_transient());
    }

    #[tokio::test]
    async fn a_reverted_identity_read_stays_permanent_on_every_batch_row() {
        let (state, rpc) = state().await;
        rpc.reverts(&[0x12, 0x34, 0x56, 0x78]);
        for row in state.owners(&[U256::ONE, U256::from(2)]).await {
            let error = row.row.unwrap_err();
            assert!(!error.is_transient(), "{error}");
        }
    }

    #[tokio::test]
    async fn state_pins_the_lagged_snapshot_block() {
        let (client, rpc) = mock::client();
        rpc.quantity(100);
        let hash = rpc.block(100 - SNAPSHOT_BLOCK_LAG, TIMESTAMP);

        let state = client.market().state().await.unwrap();
        assert_eq!(
            state.block(),
            BlockContext {
                number: 100 - SNAPSHOT_BLOCK_LAG,
                hash,
                timestamp: TIMESTAMP,
            }
        );
        assert_eq!(state.market().perp(), PERP);
        assert!(rpc.is_drained(), "blockNumber and the header, nothing else");
    }

    #[tokio::test]
    async fn state_at_pins_the_named_block_without_asking_for_the_head() {
        let (state, rpc) = state().await;
        assert_eq!(state.block().number, 92);
        assert!(rpc.is_drained(), "the header alone");
    }

    #[tokio::test]
    async fn a_missing_header_is_a_failed_read_not_the_head() {
        let (client, rpc) = mock::client();
        rpc.no_block();
        let Err(PerpCityError::Contract(ContractError::BlockUnavailable { number })) =
            client.market().state_at(7).await
        else {
            panic!("an absent header must fail the handle");
        };
        assert_eq!(number, 7);
    }

    /// A full node keeps the header and prunes the state: the handle is
    /// handed out and the read names the condition, which no retry fixes.
    #[tokio::test]
    async fn pruned_state_is_a_typed_permanent_failure() {
        for message in [
            "historical state 1682db2b34068813264a4d89e2d8d02b0703b6f0e6acd8437d8080d98a5db56b is not available",
            "missing trie node 0x1682db2b (path ) state 0x1682db2b is not available",
        ] {
            let (state, rpc) = state().await;
            rpc.immutables();
            rpc.fails(message);
            let error = state.solvency().await.unwrap_err();
            let PerpCityError::Contract(ContractError::StateUnavailable { number }) = error else {
                panic!("{message:?} must type as StateUnavailable, got {error}");
            };
            assert_eq!(number, 92);
            assert!(
                !error.is_transient(),
                "an archive endpoint is the fix, not a retry"
            );
        }
    }

    /// Any other node failure keeps its own shape.
    #[tokio::test]
    async fn other_read_failures_pass_through() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.fails("execution aborted (timeout = 5s)");
        assert!(matches!(
            state.pool_tick().await.unwrap_err(),
            PerpCityError::Abi(_)
        ));
    }

    /// The direct views refuse a market of another build before reading
    /// it, as the batched reads do.
    #[tokio::test]
    async fn direct_views_refuse_a_market_of_another_build() {
        let (state, rpc) = state().await;
        for _ in 0..7 {
            rpc.immutables_with_hook(Address::repeat_byte(0x99));
        }
        for refused in [
            state.solvency().await.map(drop),
            state.next_pos_id().await.map(drop),
            state.modules().await.map(drop),
            state.rates().await.map(drop),
            state.pool_tick().await.map(drop),
            state.pool_sqrt_price().await.map(drop),
            state.margin_ratios().await.map(drop),
        ] {
            assert!(matches!(
                refused,
                Err(PerpCityError::Contract(ContractError::UnknownBuild { .. }))
            ));
        }
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn solvency_is_the_contracts_atoms() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.call::<Perp::solvencyStateCall>(&mock::solvency(1_500_000, 250_000_000));
        assert_eq!(
            state.solvency().await.unwrap(),
            SolvencyState {
                bad_debt: UsdcAtoms::new(1_500_000),
                total_margin: UsdcAtoms::new(250_000_000),
            }
        );
    }

    #[tokio::test]
    async fn next_pos_id_is_a_count_and_refuses_a_broken_one() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.call::<Perp::nextPosIdCall>(&U256::from(1_717));
        assert_eq!(state.next_pos_id().await.unwrap(), 1_717);

        rpc.call::<Perp::nextPosIdCall>(&U256::from(u64::MAX).saturating_add(U256::from(1)));
        let Err(PerpCityError::Validation(ValidationError::Overflow { .. })) =
            state.next_pos_id().await
        else {
            panic!("a count past u64 is a broken read, not a saturated one");
        };
    }

    /// One id's two rows: its stored position, then its owner.
    fn position_rows(position: v1::Position, owner: Address) -> [IMulticall3::Result; 2] {
        [
            mock::ok_row(returns::<Perp::positionsCall>(&position)),
            owner_row(owner),
        ]
    }

    fn owner_row(owner: Address) -> IMulticall3::Result {
        mock::ok_row(returns::<Perp::positionOwnerCall>(&owner))
    }

    /// `None` for an id the contract records no owner for, closed or never
    /// opened, where `get_position` fails — the two callers want different
    /// things from the same rows.
    #[tokio::test]
    async fn an_ownerless_position_is_none_here_and_not_found_there() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.aggregate3(position_rows(mock::position(0), Address::ZERO).to_vec());
        assert!(state.position(U256::from(3)).await.unwrap().is_none());

        rpc.aggregate3(position_rows(mock::position(5_000_000), PERP).to_vec());
        let position = state.position(U256::from(4)).await.unwrap().unwrap();
        assert_eq!(position.margin, UsdcAtoms::new(5_000_000));

        rpc.aggregate3(position_rows(mock::position(0), Address::ZERO).to_vec());
        let Err(PerpCityError::Contract(ContractError::PositionNotFound { pos_id })) =
            state.market().get_position(U256::from(3)).await
        else {
            panic!("get_position keeps its error");
        };
        assert_eq!(pos_id, U256::from(3));
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn maker_band_is_none_without_liquidity() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.call::<Perp::makerDetailsCall>(&mock::maker(-60, 60, 0));
        assert_eq!(state.maker_band(U256::from(1)).await.unwrap(), None);

        rpc.call::<Perp::makerDetailsCall>(&mock::maker(38_340, 38_430, 97_506_535));
        assert_eq!(
            state.maker_band(U256::from(1_691)).await.unwrap(),
            Some(MakerBand::new(
                TickRange::new(38_340, 38_430).unwrap(),
                LUnits::new(97_506_535)
            ))
        );
    }

    /// A range the contract could never store still cannot reach the
    /// math: it fails here, as the chain boundary.
    #[tokio::test]
    async fn a_malformed_range_fails_at_the_read() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.call::<Perp::makerDetailsCall>(&mock::maker(60, -60, 5));
        assert!(matches!(
            state.maker_band(U256::from(2)).await,
            Err(PerpCityError::Validation(
                ValidationError::InvalidTickRange { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn pool_tick_is_the_slot_tick() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.call::<Perp::poolStateCall>(&mock::pool_state_at_tick(38_340));
        assert_eq!(state.pool_tick().await.unwrap(), 38_340);
    }

    #[tokio::test]
    async fn pool_sqrt_price_is_the_slot_price() {
        let (state, rpc) = state().await;
        rpc.immutables();
        let mut slot = mock::pool_state_at_tick(38_340);
        slot.sqrtPrice = (U256::from(7u8) << 96usize).to();
        rpc.call::<Perp::poolStateCall>(&slot);
        assert_eq!(
            state.pool_sqrt_price().await.unwrap(),
            SqrtPrice::from_x96(U256::from(7u8) << 96)
        );
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn collateral_is_the_perps_usdc_balance() {
        let (state, rpc) = state().await;
        rpc.call::<IERC20::balanceOfCall>(&U256::from(3_265_080_000u64));
        assert_eq!(
            state.collateral().await.unwrap(),
            UsdcAtoms::new(3_265_080_000)
        );
        assert!(rpc.is_drained());
    }

    // ── One handle, one block ─────────────────────────────────────────

    /// The `IMarginRatios` module's two triples, as the mock serves them.
    fn margin_ratio_answers(rpc: &Rpc) {
        rpc.call::<Perp::modulesCall>(&mock::modules());
        rpc.call::<IMarginRatios::makerMarginRatiosCall>(&IMarginRatios::makerMarginRatiosReturn {
            init: e6(1_000_000),
            liq: e6(900_000),
            backstop: e6(800_000),
        });
        rpc.call::<IMarginRatios::takerMarginRatiosCall>(&IMarginRatios::takerMarginRatiosReturn {
            init: e6(100_000),
            liq: e6(50_000),
            backstop: e6(20_000),
        });
    }

    /// The capacity batch at `block`: the utilization band, the open
    /// interest and the close depth.
    fn capacity_answers(rpc: &Rpc, block: u64) {
        rpc.aggregate(
            block,
            [
                returns::<Perp::capacityCall>(&mock::capacity(10, 20)),
                returns::<Perp::openInterestCall>(&mock::open_interest(3, 4)),
                returns::<Perp::physicalCloseCapacityCall>(&Perp::physicalCloseCapacityReturn {
                    longClose: 30,
                    shortClose: 40,
                }),
            ],
        );
    }

    /// The point of the handle: several reads resolve the header once
    /// and every result is from that block.
    #[tokio::test]
    async fn one_handle_resolves_the_header_once_for_every_read() {
        let (state, rpc) = state().await;
        rpc.immutables();
        capacity_answers(&rpc, 92);
        margin_ratio_answers(&rpc);

        let capacity = state.capacity().await.unwrap();
        let ratios = state.margin_ratios().await.unwrap();
        assert_eq!(capacity.block, state.block());
        assert_eq!(capacity.block.number, 92);
        assert_eq!(ratios.maker.init, Ratio::ONE);
        assert!(
            rpc.is_drained(),
            "the header once at construction, then one multicall and three calls"
        );
    }

    /// A replica that has the header but not the block a read is pinned
    /// to — the one that named the block is ahead of it — is a transient
    /// failure that names the block, the same as a missing header at
    /// construction.
    #[tokio::test]
    async fn a_replica_without_the_block_is_block_unavailable_and_transient() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.fails("header not found");

        let error = state.solvency().await.unwrap_err();
        let PerpCityError::Contract(ContractError::BlockUnavailable { number }) = error else {
            panic!(
                "a pinned read at a block the replica lacks must type as BlockUnavailable, got {error}"
            );
        };
        assert_eq!(number, 92);
        assert!(error.is_transient());
    }

    /// A pruned block fails a multicall read the same way it fails a
    /// single call: typed, and not transient.
    #[tokio::test]
    async fn pruned_state_fails_a_multicall_read_the_same_way() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.fails("historical state 1682db2b is not available");

        let error = state.capacity().await.unwrap_err();
        let PerpCityError::Contract(ContractError::StateUnavailable { number }) = error else {
            panic!("a multicall over pruned state must type as StateUnavailable, got {error}");
        };
        assert_eq!(number, 92);
        assert!(!error.is_transient());
    }

    // ── A position's row ──────────────────────────────────────────────

    /// The row is three words: the packed delta, the margin and the
    /// funding checkpoint.
    #[test]
    fn a_position_row_is_three_words() {
        let position = mock::position_with(-2_500_000, 3_000_000, 7_000_000, -42);
        assert_eq!(returns::<Perp::positionsCall>(&position).len(), 3 * 32);
        assert_eq!(
            PositionRow::from(position),
            PositionRow {
                perp: PerpDelta::new(-2_500_000),
                usd: UsdcDelta::new(3_000_000),
                margin: UsdcAtoms::new(7_000_000),
                last_cuml_funding: Funding::from_x96(I256::try_from(-42).unwrap()),
            }
        );
    }

    /// One identity read per market, then the row and its owner in one
    /// multicall; a closed taker, whose row the contract deletes, is
    /// `None`.
    #[tokio::test]
    async fn position_reads_the_row_and_its_owner() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.aggregate3(
            position_rows(
                mock::position_with(-2_500_000, 3_000_000, 7_000_000, 0),
                PERP,
            )
            .to_vec(),
        );
        let row = state.position(U256::from(4)).await.unwrap().unwrap();
        assert_eq!(
            (row.perp, row.usd, row.margin),
            (
                PerpDelta::new(-2_500_000),
                UsdcDelta::new(3_000_000),
                UsdcAtoms::new(7_000_000),
            )
        );
        rpc.aggregate3(position_rows(mock::position(0), Address::ZERO).to_vec());
        assert!(state.position(U256::from(5)).await.unwrap().is_none());
        assert_eq!(
            rpc.selectors(),
            [
                Perp::poolKeyCall::SELECTOR,
                PerpGuardHook::perpsCall::SELECTOR,
                Perp::positionsCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
                Perp::positionsCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
            ]
        );
        assert!(rpc.is_drained());
    }

    /// An all-zero row is a position when it has an owner, absent when the
    /// owner is zero, and a failed read when the owner row reverts.
    #[tokio::test]
    async fn a_zero_row_follows_its_owner() {
        let (state, rpc) = state().await;
        rpc.immutables();
        for latest in [true, false] {
            for owner in [Some(PERP), None, Some(Address::ZERO)] {
                rpc.aggregate3(vec![
                    mock::ok_row(returns::<Perp::positionsCall>(&mock::position(0))),
                    owner.map_or_else(mock::failed_row, owner_row),
                ]);
                let result = if latest {
                    state.market().get_position(U256::ONE).await.map(Some)
                } else {
                    state.position(U256::ONE).await
                };
                match owner {
                    None => assert!(matches!(
                        result,
                        Err(PerpCityError::Contract(
                            ContractError::MulticallFailed { .. }
                        ))
                    )),
                    Some(a) if a == Address::ZERO && latest => assert!(matches!(
                        result,
                        Err(PerpCityError::Contract(
                            ContractError::PositionNotFound { .. }
                        ))
                    )),
                    Some(a) if a == Address::ZERO => assert!(result.unwrap().is_none()),
                    Some(_) => assert_eq!(result.unwrap().unwrap().margin, UsdcAtoms::ZERO),
                }
            }
        }
        assert!(rpc.is_drained());
    }

    /// Whether a read failed as a row that does not decode.
    fn decode_failed<T>(read: &Result<T>) -> bool {
        matches!(
            read,
            Err(PerpCityError::Validation(
                ValidationError::DecodeFailed { .. }
            ))
        )
    }

    /// A position answer two words too long, and a maker answer three.
    fn wider_rows() -> (Vec<u8>, Vec<u8>) {
        let mut position = returns::<Perp::positionsCall>(&mock::position(5_000_000));
        position.extend([0u8; 2 * 32]);
        let mut maker = returns::<Perp::makerDetailsCall>(&mock::maker(-600, 1_200, 7));
        maker.extend([0u8; 3 * 32]);
        (position, maker)
    }

    /// Alloy's decode of a static return reads its words and ignores any
    /// after them, so a longer answer decodes as the row without error.
    /// The rows are therefore read only at their exact width, three words
    /// for `positions` and seven for `makerDetails`.
    #[test]
    fn a_row_is_decoded_only_at_its_exact_width() {
        let (wide_position, wide_maker) = wider_rows();
        assert!(Perp::positionsCall::abi_decode_returns(&wide_position).is_ok());
        assert!(Perp::makerDetailsCall::abi_decode_returns(&wide_maker).is_ok());

        let id = U256::ONE;
        assert!(decode_failed(&decode_exact::<Perp::positionsCall>(
            id,
            &wide_position,
            "position"
        )));
        assert!(decode_failed(&decode_exact::<Perp::makerDetailsCall>(
            id,
            &wide_maker,
            "maker details"
        )));
        let exact = returns::<Perp::positionsCall>(&mock::position_with(1, 2, 3, 4));
        let mut short = exact.clone();
        short.pop();
        assert!(decode_failed(&decode_exact::<Perp::positionsCall>(
            id, &short, "position"
        )));
        let row = decode_exact::<Perp::positionsCall>(id, &exact, "position").unwrap();
        assert_eq!(row.margin, 3);
        let maker = decode_exact::<Perp::makerDetailsCall>(
            id,
            &returns::<Perp::makerDetailsCall>(&mock::maker(-600, 1_200, 7)),
            "maker details",
        )
        .unwrap();
        assert_eq!(maker.liquidity, 7);
    }

    /// Every row read, single and batched, refuses an answer of another
    /// width with the row's decode error, never a row.
    #[tokio::test]
    async fn row_reads_refuse_an_answer_of_another_width() {
        let (wide_position, wide_maker) = wider_rows();
        let wide_rows = || vec![mock::ok_row(wide_position.clone()), owner_row(PERP)];
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.aggregate3(wide_rows());
        assert!(decode_failed(&state.position(U256::ONE).await));
        rpc.raw(&wide_maker);
        assert!(decode_failed(&state.maker_band(U256::ONE).await));
        rpc.aggregate3(wide_rows());
        let rows = state.positions(&[U256::ONE]).await;
        assert!(decode_failed(&rows[0].row), "{:?}", rows[0].row);
        rpc.aggregate3(vec![mock::ok_row(wide_maker)]);
        let rows = state.maker_bands(&[U256::ONE]).await;
        assert!(decode_failed(&rows[0].row), "{:?}", rows[0].row);
        rpc.aggregate3(wide_rows());
        assert!(decode_failed(&state.market().get_position(U256::ONE).await));
        assert!(rpc.is_drained());
    }

    /// A hook the chain does not name is refused after the pool key, on
    /// every position read: no row is read and no shape is guessed. A
    /// batch gives every id the typed refusal.
    #[tokio::test]
    async fn every_position_read_refuses_an_unknown_build() {
        let unknown = Address::repeat_byte(0x0e);
        let refused = |err: &PerpCityError| {
            matches!(
                err,
                PerpCityError::Contract(ContractError::UnknownBuild { perp, hook })
                    if *perp == PERP && *hook == unknown
            ) && !err.is_transient()
        };
        let (state, rpc) = state().await;
        let ids = [U256::ONE, U256::from(2u8)];
        for read in 0..7 {
            rpc.call::<Perp::poolKeyCall>(&mock::pool_key_with_hook(30, unknown));
            let errors: Vec<PerpCityError> = match read {
                0 => vec![state.position(U256::ONE).await.unwrap_err()],
                1 => vec![state.maker_band(U256::ONE).await.unwrap_err()],
                5 => vec![state.preview_position(U256::ONE).await.unwrap_err()],
                6 => state
                    .preview_positions(&ids)
                    .await
                    .into_iter()
                    .map(|o| o.row.unwrap_err())
                    .collect(),
                2 => state
                    .positions(&ids)
                    .await
                    .into_iter()
                    .map(|o| o.row.unwrap_err())
                    .collect(),
                3 => state
                    .owners(&ids)
                    .await
                    .into_iter()
                    .map(|o| o.row.unwrap_err())
                    .collect(),
                _ => state
                    .maker_bands(&ids)
                    .await
                    .into_iter()
                    .map(|o| o.row.unwrap_err())
                    .collect(),
            };
            assert!(errors.iter().all(refused), "read {read}: {errors:?}");
            assert!(rpc.is_drained(), "read {read}: the pool key only");
        }
        assert_eq!(rpc.selectors(), [Perp::poolKeyCall::SELECTOR; 7]);
    }

    #[tokio::test]
    async fn stale_preview_row_keeps_its_selector() {
        let (state, rpc) = state().await;
        rpc.immutables();
        let mut row = mock::failed_row();
        row.returnData = Perp::StaleBeaconIndex::SELECTOR.to_vec().into();
        rpc.aggregate3(vec![row]);
        let rows = state.preview_positions(&[U256::from(1)]).await;
        let error = rows[0].row.as_ref().err().unwrap();
        assert!(error.is_transient());
        assert!(
            matches!(error, PerpCityError::Transaction(e) if e.is_revert::<Perp::StaleBeaconIndex>())
        );
    }

    /// The single preview reads a revert as a batch row does: a stale
    /// beacon keeps its selector and is transient, also nested in a data
    /// envelope of its own, a missing position is `None`, a fifteen-word
    /// answer decodes, and a revert without data is the batch's empty row.
    #[tokio::test]
    async fn single_preview_matches_the_batch_row() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.reverts(&Perp::StaleBeaconIndex::SELECTOR);
        let error = state.preview_position(U256::ONE).await.err().unwrap();
        assert!(error.is_transient(), "{error}");
        assert!(
            matches!(&error, PerpCityError::Transaction(e) if e.is_revert::<Perp::StaleBeaconIndex>()),
            "{error}"
        );
        rpc.reverts(&Perp::PositionDoesNotExist::SELECTOR);
        assert!(state.preview_position(U256::ONE).await.unwrap().is_none());
        let wrapped = json!({
            "originalError": {
                "code": 3,
                "data": hex::encode_prefixed(Perp::PositionDoesNotExist::SELECTOR)
            }
        });
        rpc.answers_error(-32_603, "Internal error", Some(&wrapped.to_string()));
        assert!(state.preview_position(U256::ONE).await.unwrap().is_none());
        let nested = json!({ "data": hex::encode_prefixed(Perp::StaleBeaconIndex::SELECTOR) });
        rpc.answers_error(
            3,
            "execution reverted: unknown block",
            Some(&nested.to_string()),
        );
        let error = state.preview_position(U256::ONE).await.err().unwrap();
        assert!(
            matches!(&error, PerpCityError::Transaction(e) if e.is_revert::<Perp::StaleBeaconIndex>()),
            "{error}"
        );
        let mut words = vec![0u8; 15 * 32];
        words[31] = 1;
        rpc.raw(&words);
        let preview = state.preview_position(U256::ONE).await.unwrap().unwrap();
        assert!(preview.isMaker);
        rpc.fails("execution reverted");
        let single = state.preview_position(U256::ONE).await.err().unwrap();
        rpc.aggregate3(vec![mock::failed_row()]);
        let rows = state.preview_positions(&[U256::ONE]).await;
        for error in [&single, rows[0].row.as_ref().err().unwrap()] {
            assert!(
                matches!(
                    error,
                    PerpCityError::Contract(ContractError::RevertedWithoutSelector { data })
                        if data.is_empty()
                ),
                "{error}"
            );
        }
        assert_eq!(
            rpc.selectors()[2..],
            [Perp::previewPositionCall::SELECTOR; 7]
        );
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn preview_batches_split_at_the_preview_limit_and_preserve_order() {
        let (state, rpc) = state().await;
        rpc.immutables();
        let ids: Vec<_> = (0..=MAX_PREVIEW_BATCH).map(U256::from).collect();
        let preview = mock::ok_row(vec![0u8; 15 * 32]);
        rpc.aggregate3(vec![preview.clone(); MAX_PREVIEW_BATCH]);
        rpc.aggregate3(vec![preview]);
        let rows = state.preview_positions(&ids).await;
        assert_eq!(rows.len(), ids.len());
        for (row, id) in rows.into_iter().zip(ids) {
            assert_eq!(row.pos_id, id);
            assert!(row.row.unwrap().is_some());
        }
        let chunk_sizes: Vec<_> = rpc.calls()[2..]
            .iter()
            .map(|call| {
                IMulticall3::aggregate3Call::abi_decode(call)
                    .unwrap()
                    .calls
                    .len()
            })
            .collect();
        assert_eq!(chunk_sizes, [MAX_PREVIEW_BATCH, 1]);
        assert!(rpc.is_drained());
    }

    /// The X64 close depth comes from the two `physicalCap` words at the
    /// handle's block, and the maker total from `fundingState()`.
    #[tokio::test]
    async fn removal_inputs_read_the_market() {
        let (client, rpc) = mock::client();
        let hash = rpc.block(92, TIMESTAMP);
        let state = client.market().state_at(92).await.unwrap();
        rpc.immutables();
        let long = (U256::from(9u8) << 64) + U256::from(3u8);
        let short = U256::from(7u8) << 64;
        rpc.storage(long);
        rpc.storage(short);
        assert_eq!(
            state.physical_close_capacity_x64().await.unwrap(),
            PerSide::new(long, short)
        );
        assert_eq!(rpc.slots(), [U256::from(21u8), U256::from(22u8)]);
        assert_eq!(rpc.storage_blocks(), [BlockId::hash(hash); 2]);
        let funding = v1::FundingState {
            baseX96: -I256::ONE,
            inventoryX96: I256::ONE,
            makerLiquidity: U256::from(42u8),
        };
        rpc.call::<Perp::fundingStateCall>(&funding);
        let actual = state.funding_state().await.unwrap();
        assert_eq!(actual.baseX96, funding.baseX96);
        assert_eq!(actual.inventoryX96, funding.inventoryX96);
        assert_eq!(actual.makerLiquidity, funding.makerLiquidity);
        rpc.call::<Perp::fundingStateCall>(&funding);
        assert_eq!(state.maker_liquidity().await.unwrap(), U256::from(42u8));
        assert!(rpc.call_blocks().ends_with(&[BlockId::hash(hash); 2]));
        assert!(rpc.is_drained());
    }

    /// An empty preview batch is an empty answer with no request, as
    /// `positions`, `owners` and `maker_bands` give.
    #[tokio::test]
    async fn an_empty_preview_batch_is_no_request() {
        let (state, rpc) = state().await;
        assert!(state.preview_positions(&[]).await.is_empty());
        assert!(rpc.is_drained());
    }

    // ── The batched row read ──────────────────────────────────────────

    /// Every id gets its rows from one multicall, in input order: a
    /// position, a closed taker's deleted row as `None`, an owner row that
    /// reverted failing alone and deterministically, and a zero row with
    /// an owner.
    #[tokio::test]
    async fn positions_read_every_row_in_one_multicall() {
        let (state, rpc) = state().await;
        let pos_ids = [1, 2, 3, 4].map(U256::from);
        rpc.immutables();
        let zero = || mock::ok_row(returns::<Perp::positionsCall>(&mock::position(0)));
        rpc.aggregate3(
            [
                position_rows(mock::position_with(0, -9_000, 100_000_000, 3), PERP),
                position_rows(mock::position(0), Address::ZERO),
                [zero(), mock::failed_row()],
                position_rows(mock::position(0), PERP),
            ]
            .concat(),
        );
        let rows = state.positions(&pos_ids).await;
        assert_eq!(rows.iter().map(|r| r.pos_id).collect::<Vec<_>>(), pos_ids);
        let maker = rows[0].row.as_ref().unwrap().unwrap();
        assert_eq!(
            (maker.usd, maker.margin),
            (UsdcDelta::new(-9_000), UsdcAtoms::new(100_000_000))
        );
        assert!(rows[1].row.as_ref().unwrap().is_none(), "the closed taker");
        let Err(err) = &rows[2].row else {
            panic!("pos 3's owner row reverted");
        };
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::MulticallFailed { .. })
            ),
            "{err}"
        );
        assert!(!err.is_transient(), "a reverted row reverts again");
        assert_eq!(
            rows[3].row.as_ref().unwrap().unwrap().margin,
            UsdcAtoms::ZERO
        );
        assert_eq!(
            rpc.selectors()[..4],
            [
                Perp::poolKeyCall::SELECTOR,
                PerpGuardHook::perpsCall::SELECTOR,
                Perp::positionsCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
            ]
        );
        assert!(rpc.is_drained(), "poolKey, poolId, one multicall");
    }

    /// A market's holders come from `positionOwner`: the zero address is
    /// an inactive id, `None`, and a reverted row fails alone.
    #[tokio::test]
    async fn owners_ask_position_owner() {
        let (state, rpc) = state().await;
        let holder = Address::repeat_byte(0xaa);
        rpc.immutables();
        rpc.aggregate3(vec![
            owner_row(holder),
            owner_row(Address::ZERO),
            mock::failed_row(),
        ]);
        let ids = [U256::ONE, U256::from(2u8), U256::from(3u8)];
        let rows = state.owners(&ids).await;
        assert_eq!(*rows[0].row.as_ref().unwrap(), Some(holder));
        assert!(rows[1].row.as_ref().unwrap().is_none(), "inactive");
        assert!(rows[2].row.is_err(), "a reverted row is not inactive");
        assert_eq!(
            rpc.selectors(),
            [
                Perp::poolKeyCall::SELECTOR,
                PerpGuardHook::perpsCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
            ]
        );
        assert!(rpc.is_drained());
    }

    /// A band is the first three of the maker's seven words, singly and in
    /// a batch; an empty band is `None`.
    #[tokio::test]
    async fn maker_bands_read_the_maker_row() {
        let band = Some(MakerBand::new(
            TickRange::new(38_400, 39_840).unwrap(),
            LUnits::new(100_000_000),
        ));
        let row =
            |liquidity| returns::<Perp::makerDetailsCall>(&mock::maker(38_400, 39_840, liquidity));
        assert_eq!(row(1).len(), 7 * 32);
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.raw(&row(100_000_000));
        assert_eq!(state.maker_band(U256::ONE).await.unwrap(), band);
        rpc.aggregate3(vec![mock::ok_row(row(100_000_000)), mock::ok_row(row(0))]);
        let rows = state.maker_bands(&[U256::ONE, U256::from(2u8)]).await;
        assert_eq!(*rows[0].row.as_ref().unwrap(), band);
        assert!(rows[1].row.as_ref().unwrap().is_none(), "the taker");
        assert!(rpc.is_drained());
    }

    /// An identity read the endpoint fails gives every id of the batch the
    /// failure, kept transient; no id is dropped.
    #[tokio::test]
    async fn a_failed_identity_read_fails_every_id_of_the_batch() {
        let (state, rpc) = state().await;
        rpc.fails("connection reset");
        let rows = state.owners(&[U256::ONE, U256::from(2u8)]).await;
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let Err(err) = &row.row else {
                panic!("every id fails");
            };
            assert!(err.is_transient(), "{err}");
        }
        assert!(rpc.is_drained());
    }

    /// A multicall the replica cannot serve fails every id of the chunk
    /// with the typed, transient answer; no id is dropped.
    #[tokio::test]
    async fn a_failed_row_multicall_fails_every_id_of_the_chunk_naming_the_block() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.fails("header not found");

        let rows = state.positions(&[U256::ONE, U256::from(2u8)]).await;
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let Err(err) = &row.row else {
                panic!("every id of the chunk fails");
            };
            assert!(
                matches!(
                    err,
                    PerpCityError::Contract(ContractError::BlockUnavailable { number: 92 })
                ),
                "{err}"
            );
            assert!(err.is_transient());
        }
        assert!(rpc.is_drained());
    }

    /// A multicall answering the wrong number of rows fails the chunk
    /// rather than misaligning ids and rows.
    #[tokio::test]
    async fn a_short_multicall_answer_fails_the_chunk() {
        let (state, rpc) = state().await;
        rpc.immutables();
        rpc.aggregate3(position_rows(mock::position(1), PERP).to_vec());

        let rows = state.positions(&[U256::ONE, U256::from(2u8)]).await;
        for row in &rows {
            let Err(err) = &row.row else {
                panic!("a short answer fails the chunk");
            };
            assert!(
                matches!(
                    err,
                    PerpCityError::Contract(ContractError::StorageReadFailed { source: None, .. })
                ),
                "{err}"
            );
            assert!(!err.is_transient());
        }
    }

    #[tokio::test]
    async fn no_ids_is_no_request() {
        let (state, rpc) = state().await;
        assert!(state.positions(&[]).await.is_empty());
        assert!(rpc.is_drained());
    }

    /// A chunk-wide failure fans out to every id keeping what a retry loop
    /// needs: a transport cause stays transient, a block the replica lacks
    /// stays `BlockUnavailable`, pruned state stays `StateUnavailable`, and
    /// a deterministic failure stays non-transient.
    #[test]
    fn a_chunk_failure_keeps_its_classification_on_every_id() {
        let transport = ChunkReadFailure::new(
            "row multicall",
            PerpCityError::Abi(alloy::contract::Error::TransportError(
                TransportErrorKind::custom_str("replica timed out"),
            )),
        );
        let (first, second) = (transport.error(), transport.error());
        assert!(first.is_transient() && second.is_transient(), "{first}");
        assert!(first.to_string().contains("row multicall"));

        let behind = ChunkReadFailure::new(
            "row multicall",
            ContractError::BlockUnavailable { number: 92 }.into(),
        );
        assert!(matches!(
            behind.error(),
            PerpCityError::Contract(ContractError::BlockUnavailable { number: 92 })
        ));
        assert!(behind.error().is_transient());

        let pruned = ChunkReadFailure::new(
            "row multicall",
            ContractError::StateUnavailable { number: 92 }.into(),
        );
        assert!(matches!(
            pruned.error(),
            PerpCityError::Contract(ContractError::StateUnavailable { number: 92 })
        ));
        assert!(!pruned.error().is_transient());

        let deterministic = ChunkReadFailure::new(
            "row multicall",
            ContractError::MulticallFailed {
                reason: "3 results, expected 4".into(),
            }
            .into(),
        );
        let err = deterministic.error();
        assert!(!err.is_transient(), "{err}");
        assert!(err.to_string().contains("3 results, expected 4"));
    }

    // ── The single-read conveniences: a fresh lagged handle each ──────

    /// Both triples come back as fractions. The two reads share one ABI
    /// shape, so distinct values are what pin their order.
    #[tokio::test]
    async fn margin_ratios_decode_both_triples_as_fractions() {
        let (client, rpc) = mock::client();
        rpc.quantity(100);
        rpc.block(100 - SNAPSHOT_BLOCK_LAG, TIMESTAMP);
        rpc.immutables();
        margin_ratio_answers(&rpc);

        let ratios = client.market().get_margin_ratios().await.unwrap();
        assert_eq!(
            (
                ratios.maker.init.e6(),
                ratios.maker.liquidation.e6(),
                ratios.maker.backstop.e6()
            ),
            (1_000_000, 900_000, 800_000)
        );
        assert_eq!(
            (
                ratios.taker.init.e6(),
                ratios.taker.liquidation.e6(),
                ratios.taker.backstop.e6()
            ),
            (100_000, 50_000, 20_000)
        );
        assert!(rpc.is_drained());
        let module = mock::modules().marginRatios;
        assert_eq!(
            rpc.call_routes()
                .iter()
                .filter(|(from, to)| *from == Some(PERP) && *to == Some(module))
                .count(),
            2
        );
    }

    /// The pinned block is the head less the lag, and a replica that has
    /// no header for it is a failed read that names the block — and is
    /// transient, since the replica will catch up.
    #[tokio::test]
    async fn a_missing_lagged_header_is_block_unavailable_at_head_minus_lag() {
        let (client, rpc) = mock::client();
        rpc.quantity(100);
        rpc.no_block();

        let err = client.market().get_margin_ratios().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::BlockUnavailable { number })
                    if number == 100 - SNAPSHOT_BLOCK_LAG
            ),
            "{err}"
        );
        assert!(err.is_transient());
        assert!(
            rpc.is_drained(),
            "nothing is read at a block that is missing"
        );
    }

    /// A market with no ratios module fails after the modules read, not
    /// with an opaque decode error from the zero address.
    #[tokio::test]
    async fn margin_ratios_without_a_module_fail_after_the_modules_read() {
        let (client, rpc) = mock::client();
        rpc.quantity(100);
        rpc.block(100 - SNAPSHOT_BLOCK_LAG, TIMESTAMP);
        rpc.immutables();
        rpc.call::<Perp::modulesCall>(&Modules {
            marginRatios: Address::ZERO,
            ..mock::modules()
        });

        let err = client.market().get_margin_ratios().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::ModuleNotRegistered { ref module })
                    if module == "IMarginRatios"
            ),
            "{err}"
        );
        assert!(rpc.is_drained());
    }

    /// Capacity, open interest and the close depth are read in one batch
    /// at the lagged block, and the result carries that block.
    #[tokio::test]
    async fn capacity_carries_the_lagged_block_it_was_read_at() {
        let (client, rpc) = mock::client();
        rpc.quantity(100);
        let hash = rpc.block(100 - SNAPSHOT_BLOCK_LAG, TIMESTAMP);
        rpc.immutables();
        capacity_answers(&rpc, 100 - SNAPSHOT_BLOCK_LAG);

        assert_eq!(
            client.market().get_capacity().await.unwrap(),
            MarketCapacity {
                block: BlockContext {
                    number: 100 - SNAPSHOT_BLOCK_LAG,
                    hash,
                    timestamp: TIMESTAMP,
                },
                capacity: Capacity {
                    long: PerpAtoms::new(10),
                    short: PerpAtoms::new(20),
                },
                open_interest: PerSide::new(PerpAtoms::new(3), PerpAtoms::new(4)),
                close_capacity: Capacity::new(PerpAtoms::new(30), PerpAtoms::new(40)),
            }
        );
        assert!(rpc.is_drained(), "blockNumber, block, one multicall");
    }

    // ── The pool: immutables, pinned views, and the tick map ──────────

    /// When the market was last touched, and the block time in these
    /// tests, so the stored EMAs need no advancing.
    const TOUCHED_AT: u64 = TIMESTAMP;
    /// Bitmap words the tick map covers at this spacing:
    /// `MIN_TICK.div_euclid(30) = -4606`, `.div_euclid(256) = -18`, up to
    /// `4606.div_euclid(256) = 17` — 36 words, word `w` at offset `w + 18`.
    const BITMAP_WORDS: usize = 36;

    /// Pool geometry and its matching guard registration for a cold snapshot.
    fn immutables_answers(rpc: &Rpc) {
        rpc.immutables();
    }

    /// Everything after the immutables: the lagged block, the views
    /// multicall, the accepted index and the EMA slot, the pricing
    /// module's mark, the impact bounds, then the bitmap and — if any tick
    /// is set — the tick words. Pool price 1.0, last touched at
    /// [`TOUCHED_AT`]. Returns the pinned block's hash.
    fn snapshot_answers(
        rpc: &Rpc,
        liquidity: u128,
        bitmap: Vec<B256>,
        tick_words: Option<Vec<B256>>,
    ) -> B256 {
        let one = x96(1, 0);
        rpc.quantity(100);
        let hash = rpc.block(100 - SNAPSHOT_BLOCK_LAG, TOUCHED_AT);
        rpc.aggregate(
            100 - SNAPSHOT_BLOCK_LAG,
            [
                returns::<Perp::modulesCall>(&mock::modules()),
                returns::<Perp::poolStateCall>(&Perp::poolStateReturn {
                    sqrtPrice: Uint::from(1u8) << 96,
                    liquidity,
                    ..mock::pool_state(one)
                }),
                returns::<Perp::ratesCall>(&Rates {
                    lastTouch: Uint::from(TOUCHED_AT),
                    ..mock::rates(0)
                }),
                returns::<Perp::emaWindowCall>(&e6(3_600)),
            ],
        );
        rpc.aggregate3(vec![mock::ok_row(returns::<Perp::readBeaconIndexCall>(
            &one.to::<u128>(),
        ))]);
        rpc.storage(mock::emas_word(one.to::<u128>(), one.to::<u128>()));
        rpc.call::<IPricing::fairPriceCall>(&one);
        rpc.call::<IPriceImpact::sqrtPriceBoundsCall>(&IPriceImpact::sqrtPriceBoundsReturn {
            sqrtMin: one >> 1,
            sqrtMax: one << 1,
        });
        rpc.call::<IPoolManagerState::extsload_1Call>(&bitmap);
        if let Some(words) = tick_words {
            rpc.call::<IPoolManagerState::extsload_1Call>(&words);
        }
        hash
    }

    /// A bitmap with these `(offset, bit)`s set.
    fn bitmap(set: &[(usize, usize)]) -> Vec<B256> {
        let mut words = vec![U256::ZERO; BITMAP_WORDS];
        for &(offset, bit) in set {
            words[offset] |= U256::from(1u8) << bit;
        }
        words.into_iter().map(B256::from).collect()
    }

    /// A tick's storage word: `liquidityNet` in the high half,
    /// `liquidityGross` in the low.
    fn tick_word(gross: u128, net: i128) -> B256 {
        B256::from((U256::from(net as u128) << 128) | U256::from(gross))
    }

    /// Liquidity standing at a tick, gross then net.
    fn tick_liquidity(gross: u128, net: i128) -> TickLiquidity {
        TickLiquidity {
            gross: LUnits::new(gross),
            net: LDelta::new(net),
        }
    }

    fn expected_snapshot(hash: B256, liquidity: LUnits) -> PoolSnapshot {
        let one = x96(1, 0);
        PoolSnapshot {
            block: BlockContext {
                number: 100 - SNAPSHOT_BLOCK_LAG,
                hash,
                timestamp: TOUCHED_AT,
            },
            sqrt_price: SqrtPrice::from_x96(one),
            tick: 0,
            liquidity,
            ticks: BTreeMap::new(),
            protocol_sqrt_min: SqrtPrice::from_x96(V1_MIN_SWAP_SQRT_PRICE_X96),
            protocol_sqrt_max: SqrtPrice::from_x96(V1_MAX_SWAP_SQRT_PRICE_X96),
            impact_sqrt_min: SqrtPrice::from_x96(one >> 1),
            impact_sqrt_max: SqrtPrice::from_x96(one << 1),
        }
    }

    /// An empty bitmap means no tick words are asked for, and the empty
    /// tick map reconciles with a pool holding no liquidity.
    #[tokio::test]
    async fn an_empty_pool_skips_the_tick_words() {
        let (client, rpc) = mock::client();
        immutables_answers(&rpc);
        let hash = snapshot_answers(&rpc, 0, bitmap(&[]), None);

        assert_eq!(
            client.market().get_pool_snapshot().await.unwrap(),
            expected_snapshot(hash, LUnits::ZERO)
        );
        assert!(rpc.is_drained(), "every answer taken, none left over");
    }

    /// Set bits become ticks at `compressed * spacing`, their words are
    /// read in bitmap order, and the net liquidity of every tick at or
    /// below the pool's must add up to what the pool reports.
    #[tokio::test]
    async fn the_pool_rebuilds_its_tick_map_from_the_bitmap() {
        const L: u128 = 1_000;
        let (client, rpc) = mock::client();
        immutables_answers(&rpc);
        // Tick -60 is compressed -2: word -1 (offset 17), bit 254.
        // Tick 60 is compressed 2: word 0 (offset 18), bit 2.
        let hash = snapshot_answers(
            &rpc,
            L,
            bitmap(&[(17, 254), (18, 2)]),
            Some(vec![tick_word(L, L as i128), tick_word(L, -(L as i128))]),
        );

        let snapshot = client.market().get_pool_snapshot().await.unwrap();
        for module in [mock::modules().pricing, mock::modules().priceImpact] {
            assert!(rpc.call_routes().contains(&(Some(PERP), Some(module))));
        }
        assert_eq!(
            snapshot,
            PoolSnapshot {
                ticks: BTreeMap::from([
                    (-60, tick_liquidity(L, L as i128)),
                    (60, tick_liquidity(L, -(L as i128))),
                ]),
                ..expected_snapshot(hash, LUnits::new(L))
            }
        );
        assert!(rpc.is_drained(), "the tick words too");
    }

    /// A tick map whose ticks do not add up to the pool's active liquidity
    /// is a wrong read, not a snapshot.
    #[tokio::test]
    async fn a_tick_map_that_does_not_reconcile_with_the_pool_is_rejected() {
        const L: u128 = 1_000;
        let (client, rpc) = mock::client();
        immutables_answers(&rpc);
        snapshot_answers(
            &rpc,
            L + 1,
            bitmap(&[(17, 254), (18, 2)]),
            Some(vec![tick_word(L, L as i128), tick_word(L, -(L as i128))]),
        );

        let err = client.market().get_pool_snapshot().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::StorageReadFailed { ref context, source: None })
                    if context.contains("liquidity mismatch")
            ),
            "{err}"
        );
        assert!(
            !err.is_transient(),
            "at a pinned hash a mismatch is the layout, not the replica"
        );
    }

    /// The immutables are read once per market: a second snapshot starts
    /// at the lagged block.
    #[tokio::test]
    async fn immutables_are_read_once_per_market() {
        let (client, rpc) = mock::client();
        immutables_answers(&rpc);
        snapshot_answers(&rpc, 0, bitmap(&[]), None);
        client.market().get_pool_snapshot().await.unwrap();

        let hash = snapshot_answers(&rpc, 0, bitmap(&[]), None);
        assert_eq!(
            client.market().get_pool_snapshot().await.unwrap(),
            expected_snapshot(hash, LUnits::ZERO)
        );
        assert!(rpc.is_drained(), "no immutables the second time");
    }

    /// The immutables belong to the market, not the reader: a second
    /// reader of the same market over one chain reader inherits them, and
    /// a reader of another market reads its own.
    #[tokio::test]
    async fn immutables_are_shared_per_market_across_readers() {
        let (chain, rpc) = mock::chain();
        let (first, second) = (chain.market(PERP), chain.market(PERP));
        immutables_answers(&rpc);
        snapshot_answers(&rpc, 0, bitmap(&[]), None);
        first.get_pool_snapshot().await.unwrap();

        snapshot_answers(&rpc, 0, bitmap(&[]), None);
        second.get_pool_snapshot().await.unwrap();
        assert!(rpc.is_drained(), "the second reader skipped the immutables");

        let other = chain.market(Address::repeat_byte(0x12));
        rpc.immutables_with_hook(mock::V1_HOOK);
        rpc.registration(other.perp());
        snapshot_answers(&rpc, 0, bitmap(&[]), None);
        other.get_pool_snapshot().await.unwrap();
        assert!(rpc.is_drained(), "another market reads its own");
    }

    /// A non-positive spacing is rejected when the immutables are first
    /// read, and the rejection is not cached: the next snapshot asks again.
    #[tokio::test]
    async fn a_non_positive_tick_spacing_is_rejected_and_asked_again() {
        let (client, rpc) = mock::client();
        for spacing in [0, -30] {
            rpc.call::<Perp::poolKeyCall>(&mock::pool_key(spacing));

            let err = client.market().get_pool_snapshot().await.unwrap_err();
            assert!(
                matches!(
                    err,
                    PerpCityError::Validation(ValidationError::InvalidConfig { .. })
                ),
                "{err}"
            );
            assert!(rpc.is_drained(), "one answer each time");
        }
    }
}
