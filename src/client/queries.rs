//! Reads of the market as it is now.
//!
//! Every read here is independently current — served from the state cache
//! within its TTL, or from the chain head at the moment of the call — and
//! makes no promise about agreeing with any other read on the block it came
//! from. Reads that must agree, or that name a block, are on
//! [`StateAt`](super::StateAt): the handle is the block.
//!
//! The client is bound to a single `Perp` market, the one it was built with,
//! identified by its contract address. Positions are keyed by `posId` within
//! that `Perp`, a plain id with one recorded owner.

use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, keccak256};
use alloy::providers::{MulticallError, Provider};
use alloy::rpc::types::{Filter, Log};
use alloy::sol_types::{SolEvent, SolValue};
use serde::{Deserialize, Serialize};

use crate::constants::MIN_OPENING_MARGIN;
use crate::contracts::v1;
use crate::convert::{price_x96_to_f64, scale_from_6dec};
use crate::errors::{ContractError, PerpCityError, Result, ValidationError};
use crate::events::decode_raw;
use crate::hft::state_cache::CachedBounds;
use crate::history::{ChainPoint, TapeAddresses};
use crate::math::BlockContext;
use crate::math::pricing::{Emas, Mark};
use crate::math::swap::TakerFeeRates;
use crate::units::{FundingRate, LUnits, PerSide, PerpAtoms, Price, Ratio, UsdcAtoms};

use super::market::{MarketReader, market_read_error};
use super::state::{
    CHUNK_READ_CONCURRENCY, MAX_ROW_BATCH, PositionRow, V1Views, pinned_read_error,
};
use super::{ChainDeployments, PerpClient, i24_to_i32, now_secs, u24_to_u32};

/// A market's configuration: what deployment fixed and what governance
/// sets, read once per market.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarketConfig {
    /// The market's `Perp` contract address (the market identifier).
    pub perp: Address,
    /// Tick spacing for the underlying Uniswap V4 pool.
    pub tick_spacing: i32,
    /// The EMA window, in seconds: the time constant the contract smooths
    /// the pool price and the index with, and what [`Emas::advanced`]
    /// takes. The owner can change it (`emaWindow()`, `setEmaWindow`), so
    /// it is the window at the read.
    pub ema_window: u64,
    /// The pool's (AMM spot) price at the read — not the contract's mark,
    /// which is the fair price ([`crate::math::pricing`]).
    pub pool_price: Price,
    /// Beacon contract address.
    pub beacon: Address,
    /// Leverage and margin constraints.
    pub bounds: Bounds,
    /// Fee structure.
    pub fees: Fees,
}

/// Leverage and margin constraints for a perpetual market.
///
/// All values are human-readable: leverage as a multiplier (e.g. `10.0`),
/// margin in USDC (e.g. `5.0`), and ratios as fractions (e.g. `0.005`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bounds {
    /// Minimum margin to open a position, in USDC (e.g. `5.0`).
    pub min_margin: f64,
    /// Maximum taker leverage (e.g. `100.0`).
    pub max_taker_leverage: f64,
    /// Margin ratio at which taker liquidation occurs.
    pub liquidation_taker_ratio: Ratio,
}

/// Fee bounds exposed by every v1 fees module, in millionths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fees {
    /// Maximum combined creator, insurance and LP fee, excluding the protocol fee.
    pub max_swap_fee: Ratio,
    /// Nominal liquidation fee.
    pub liquidation_fee: Ratio,
}

/// Configuration exposed by the stock v1 Fees implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandardFees {
    /// Share paid to the perp creator.
    pub creator_fee: Ratio,
    /// Share that goes to the insurance fund.
    pub insurance_fee: Ratio,
    /// Share earned by liquidity providers: a curve, not one rate.
    pub lp_fee: LpFeeCurve,
}

/// The stock fees module's LP fee curve (`lpFeeConfig()`). Each swap segment's
/// rate depends on its liquidity
/// and the pool price's distance from its EMA (`Fees._lpFee`), so no one
/// rate is the market's. A segment pays `targetFee + (startFee −
/// targetFee) · decay / (liquidity + decay)` as its base, plus the squared
/// relative distance of the pool price from its EMA times the volatility
/// scaler, at most the base times the multiplier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LpFeeCurve {
    /// The base rate at no liquidity.
    pub start_fee: Ratio,
    /// The base rate the curve tends to as liquidity grows.
    pub target_fee: Ratio,
    /// The liquidity at which the base rate is halfway between the two.
    pub liquidity_decay: LUnits,
    /// The weight of the squared price distance, at 1e6.
    pub volatility_scaler: Ratio,
    /// The cap on a segment's rate as a multiple of its base, at 1e6
    /// (`1_500_000` is 1.5 times); never below one.
    pub max_fee_multiplier: Ratio,
}

/// Taker open interest, per side, as the contract accumulates it: the sum
/// of `|perp_delta|` over the open positions on that side, in perp atoms.
/// [`PerpAtoms::value_at`] prices it.
pub type OpenInterest = PerSide<PerpAtoms>;

impl From<v1::OpenInterest> for OpenInterest {
    fn from(oi: v1::OpenInterest) -> Self {
        Self::new(PerpAtoms::new(oi.long), PerpAtoms::new(oi.short))
    }
}

/// The market's live state at the lagged snapshot block, in the chain's
/// units.
///
/// Pure market state — no configuration. Returned alongside
/// [`MarketConfig`] from [`MarketReader::get_snapshot`].
/// What a live cache seeds from before it follows the feed: the prices,
/// the contract's mark, and the stored EMAs it needs to keep marking
/// between touches, each the same type the events then carry.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MarketSnapshot {
    /// The block every field was read at: the lagged snapshot block, with
    /// its hash, so further reads can pin to it.
    pub block: BlockContext,
    /// The pool's (AMM spot) price — not a TWAP, and not the contract's
    /// mark, which is the fair price ([`crate::math::pricing`]).
    pub pool_price: Price,
    /// The beacon's index.
    pub index_price: Price,
    /// The contract's mark at the block: the fair price of the pool price,
    /// the index and the EMAs advanced to the block's timestamp, exact.
    /// What every health check, `valPnl` and liquidation prices at, so the
    /// basis the contract sees is this against the index, not the pool
    /// price against it.
    pub mark: Price,
    /// The stored EMAs as of the market's last touch.
    /// [`StateAt::mark`](super::StateAt::mark) asks the market's pricing
    /// module for the advanced pair's mark.
    pub emas: Emas,
    /// Daily funding as a fraction of the mark at the touch that set it.
    pub funding_rate_daily: f64,
    /// Taker open interest.
    pub open_interest: OpenInterest,
}

/// A price from a chain word, refusing zero: no market has a zero price, so
/// one is a read of an uninitialised pool or beacon, and it must not reach
/// a cache that would mark from it.
fn read_price(x96: U256, what: &str) -> Result<Price> {
    let price = Price::from_x96(x96);
    if price.is_zero() {
        return Err(ValidationError::InvalidPrice {
            reason: format!("{what} read as zero"),
        }
        .into());
    }
    Ok(price)
}

/// A module address from `modules()`, rejecting the zero address (an
/// unregistered module) with a typed error naming the interface.
pub(super) fn registered_module(addr: Address, module: &str) -> Result<Address> {
    if addr == Address::ZERO {
        return Err(ContractError::ModuleNotRegistered {
            module: module.into(),
        }
        .into());
    }
    Ok(addr)
}

/// Map a failed `ChainReader::multicall_at` batch onto the SDK's errors.
///
/// A transport failure keeps the classification a contract call gets
/// ([`PerpCityError::Abi`]): a view that reverts reaches the client as a
/// node error response, and retrying it cannot help.
pub(super) fn multicall_error(e: MulticallError) -> PerpCityError {
    match e {
        MulticallError::TransportError(e) => alloy::contract::Error::TransportError(e).into(),
        MulticallError::DecodeError(e) => ValidationError::DecodeFailed {
            context: format!("failed to decode a multicall result: {e}"),
        }
        .into(),
        e => ContractError::MulticallFailed {
            reason: e.to_string(),
        }
        .into(),
    }
}

/// Perp/pool values fixed at deployment, cached after the first read that
/// needs one and verifies the pool's factory registration.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MarketImmutables {
    /// Uniswap V4 `PoolId` of the market's pool.
    pub(super) pool_id: B256,
    /// Pool tick spacing (validated positive at load).
    pub(super) tick_spacing: i32,
}

impl MarketImmutables {
    /// Read the candidate's pool key and the immutable registration from the chain's guard.
    pub(crate) async fn registration<P: Provider>(
        provider: &P,
        perp: Address,
        deployments: ChainDeployments,
    ) -> Result<(Self, Address)> {
        let key = v1::Perp::new(perp, provider)
            .poolKey()
            .call()
            .await
            .map_err(|error| market_read_error(error.into()))?;
        if !deployments.serves(key.hooks) {
            return Err(ContractError::UnknownBuild {
                perp,
                hook: key.hooks,
            }
            .into());
        }
        let tick_spacing = i24_to_i32(key.tickSpacing);
        if tick_spacing <= 0 {
            return Err(ValidationError::InvalidConfig {
                reason: format!("invalid tick spacing {tick_spacing}"),
            }
            .into());
        }
        let pool_id = keccak256(key.abi_encode());
        let registered = v1::PerpGuardHook::new(deployments.v1_perp_guard_hook, provider)
            .perps(pool_id)
            .call()
            .await
            .map_err(|error| market_read_error(error.into()))?;
        Ok((
            Self {
                pool_id,
                tick_spacing,
            },
            registered,
        ))
    }
}

/// The same last touch supplies both funding and its normalizing mark.
fn funding_fraction(rates: &v1::Rates) -> Result<f64> {
    let wad = i128::try_from(rates.fundingPerDay).expect("an int88 fits i128");
    Ok(FundingRate::from_wad(wad).fraction_per_day(Price::from_x96(rates.lastMark))?)
}

impl MarketReader {
    // ── Read operations ──────────────────────────────────────────────

    /// Cache key for this market: the `Perp` address left-padded to 32 bytes.
    fn market_key(&self) -> [u8; 32] {
        self.perp.into_word().0
    }

    /// Pool geometry whose registration with this chain's guard hook has been verified.
    pub(super) async fn immutables(&self) -> Result<MarketImmutables> {
        self.chain.history().registered_market(self.perp).await
    }

    /// The addresses this market's tape is read from
    /// ([`History::market_tape`](crate::history::History::market_tape)),
    /// the perp, the beacon it is configured with now, the chain's
    /// PoolManager with this market's pool id, and the withdrawal
    /// controller it routes payouts through now.
    ///
    /// Includes every withdrawal controller configured through this read, so
    /// claims on retired controllers remain identifiable by their emitter.
    /// Includes the chain points at which each beacon began serving the market.
    ///
    /// The reader keeps the inventory and extends it from the block it was
    /// resolved through while that block is canonical; a provider behind
    /// that block gets the kept inventory, since it cannot contradict it. A
    /// cold read scans from the deployment's factory block.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for an unknown build;
    /// [`ContractError::ModuleNotRegistered`] when the perp has no beacon;
    /// the transport error from any read.
    pub async fn tape_addresses(&self) -> Result<TapeAddresses> {
        let immutables = self.immutables().await?;
        let provider = self.chain.provider();
        let header = provider
            .get_block_by_number(Default::default())
            .await?
            .ok_or(ContractError::HeadUnavailable)?
            .header;
        let head = header.number;
        let mut previous = None;
        if let Some((hash, inventory)) = self.chain.cached_inventory(self.perp)
            && let Some(number) = inventory.controller_block
        {
            if hash == header.hash || head < number {
                return Ok(inventory);
            }
            if number < head
                && (number + 1 == head && hash == header.parent_hash
                    || provider
                        .get_block_by_number(number.into())
                        .await?
                        .is_some_and(|block| block.header.hash == hash))
            {
                previous = Some((number, inventory));
            }
        }
        let perp = v1::Perp::new(self.perp, provider);
        let mut topics = TapeAddresses::ROTATION_TOPICS.to_vec();
        topics.push(v1::Perp::Initialized::SIGNATURE_HASH);
        let filter = Filter::new().address(self.perp).event_signature(topics);
        let initialized = |log: &Log| {
            log.topic0() == Some(&v1::Perp::Initialized::SIGNATURE_HASH)
                && decode_raw::<v1::Perp::Initialized>(log).is_ok_and(|event| event.version == 1)
        };
        let history = self.chain.history();
        let start = self.chain.deployments().v1_perp_factory_block;
        let batch = self
            .chain
            .multicall_at(BlockId::hash(header.hash))
            .add(perp.modules())
            .add(perp.withdrawalController());
        let ((modules, current), logs) = tokio::try_join!(
            biased;
            async { batch.aggregate().await.map_err(multicall_error) },
            async {
                if let Some((number, _)) = &previous {
                    history.logs(&filter, number + 1, Some(head)).await
                } else {
                    history
                        .configuration_logs(&filter, start, head, initialized)
                        .await
                }
            },
        )?;
        let beacon = registered_module(modules.beacon, "IBeacon")?;
        let mut addresses = previous
            .map(|(_, inventory)| inventory)
            .unwrap_or(TapeAddresses {
                perp: self.perp,
                beacon,
                beacon_history: Default::default(),
                pool_manager: self.chain.deployments().pool_manager,
                pool_id: immutables.pool_id,
                withdrawal_controller: None,
                controller_starts: Default::default(),
                last_controller_rotation: None,
                controller_block: None,
            });
        if addresses.controller_block.is_none() {
            let first = logs.iter().find(|log| initialized(log)).ok_or_else(|| {
                ValidationError::DecodeFailed {
                    context: format!("missing v1 initialization for market {}", self.perp),
                }
            })?;
            let point = ChainPoint::from_log(first)?;
            let rotated = logs.iter().any(|log| {
                log.topic0()
                    .is_some_and(|topic| TapeAddresses::ROTATION_TOPICS.contains(topic))
            });
            let (initial_beacon, initial_controller) = if rotated {
                let (block, index) =
                    first
                        .block_hash
                        .zip(first.transaction_index)
                        .ok_or_else(|| ValidationError::DecodeFailed {
                            context: format!(
                                "missing initialization transaction for {}",
                                self.perp
                            ),
                        })?;
                self.factory_initial_configuration(block, point.block, index)
                    .await?
            } else {
                (beacon, current)
            };
            addresses.set_initial_beacon(point, initial_beacon);
            if !initial_controller.is_zero() {
                addresses
                    .controller_starts
                    .insert(initial_controller, point);
            }
        }
        for log in &logs {
            addresses.follow_rotation(log)?;
        }
        if addresses.beacon != beacon {
            return Err(ValidationError::DecodeFailed {
                context: format!(
                    "beacon history for {} disagrees with block {head}",
                    self.perp
                ),
            }
            .into());
        }
        addresses.withdrawal_controller = (!current.is_zero()).then_some(current);
        addresses.controller_block = Some(head);
        self.chain.cache_inventory(header.hash, &addresses);
        Ok(addresses)
    }

    /// [`StateAt::mark`](super::StateAt::mark) at the lagged snapshot
    /// block: what the contract marks from, and through
    /// [`Mark::fair_price`] the price it marks at.
    ///
    /// That is the price every health check, `valPnl` and utilization
    /// accrual uses. [`Self::get_pool_price`] is the pool's spot price
    /// instead.
    ///
    /// # Errors
    ///
    /// [`ContractError::ModuleNotRegistered`] when the perp has no beacon;
    /// [`ContractError::BlockUnavailable`] when the pinned header is missing
    /// from the serving replica.
    pub async fn get_mark(&self) -> Result<Mark> {
        self.state().await?.mark().await
    }

    /// The market's configuration: its pool's tick spacing, the EMA window,
    /// the beacon it takes its index from, and the bounds and fees its
    /// modules set.
    ///
    /// Uses the [`crate::hft::state_cache::StateCache`] for bounds (60s TTL).
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for an unknown build, before any
    /// view is read; [`ContractError::ModuleNotRegistered`] for a missing
    /// fees or margin-ratio module; the transport error from any read.
    pub async fn get_config(&self) -> Result<MarketConfig> {
        let immutables = self.immutables().await?;
        let perp = v1::Perp::new(self.perp, self.chain.provider());
        let (modules, pool_state, ema_window) = self
            .chain
            .multicall_at(BlockId::latest())
            .add(perp.modules())
            .add(perp.poolState())
            .add(perp.emaWindow())
            .aggregate()
            .await
            .map_err(multicall_error)?;
        let pool_price = read_price(pool_state.ammPrice, "pool price")?;
        let (fees, bounds) = tokio::try_join!(
            self.fetch_fees(modules.fees, BlockId::latest()),
            self.get_or_fetch_bounds(modules.marginRatios),
        )?;

        Ok(MarketConfig {
            perp: self.perp,
            tick_spacing: immutables.tick_spacing,
            ema_window: u64::from(u24_to_u32(ema_window)),
            pool_price,
            beacon: modules.beacon,
            bounds,
            fees,
        })
    }

    /// [`StateAt::taker_fee_rates`](super::StateAt::taker_fee_rates) at the
    /// head block.
    pub async fn get_taker_fee_rates(&self) -> Result<TakerFeeRates> {
        self.immutables().await?;
        self.state_at_head().await?.taker_fee_rates().await
    }

    /// One position's stored row, read now.
    ///
    /// # Errors
    ///
    /// [`ContractError::PositionNotFound`] for an id never opened or since
    /// closed; [`ContractError::UnknownBuild`] for a market this crate does
    /// not serve, before the row is read; the transport error from any
    /// read.
    pub async fn get_position(&self, pos_id: U256) -> Result<PositionRow> {
        self.immutables().await?;
        self.v1_position(pos_id, Default::default())
            .await?
            .ok_or_else(|| ContractError::PositionNotFound { pos_id }.into())
    }

    /// Every active position id held by `owner` at the current head.
    /// The counter and batched owner reads share one block hash.
    ///
    /// `positionOwner` answers the zero address for an inactive id, which
    /// is skipped as [`StateAt::owners`](super::StateAt::owners) skips it
    /// (so the zero address holds nothing), and it never reverts, so any
    /// failure there is an error, never a skipped id.
    ///
    /// The scan is linear in total positions ever opened, with one multicall
    /// per [`MAX_ROW_BATCH`] ids.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve. [`ContractError::BlockUnavailable`] means the pinned block is
    /// missing, and [`ContractError::StateUnavailable`] means its state was
    /// pruned. A failed owner row returns [`ContractError::MulticallFailed`]
    /// and malformed owner data returns [`ValidationError::DecodeFailed`].
    /// A failed owner batch returns [`ContractError::StorageReadFailed`]
    /// with its transport cause when available. A counter beyond `u64`
    /// returns [`ValidationError::Overflow`]. Identity, head and counter RPC
    /// errors are propagated.
    pub async fn get_positions_by_owner(&self, owner: Address) -> Result<Vec<U256>> {
        self.immutables().await?;
        let state = self.state_at_head().await?;
        let next_pos_id = state.next_pos_id().await?;
        let window = MAX_ROW_BATCH * CHUNK_READ_CONCURRENCY;
        let mut owned = Vec::new();
        for start in (1..next_pos_id).step_by(window) {
            let end = start.saturating_add(window as u64).min(next_pos_id);
            let ids: Vec<_> = (start..end).map(U256::from).collect();
            for outcome in state.owners(&ids).await {
                if outcome.row? == Some(owner) {
                    owned.push(outcome.pos_id);
                }
            }
        }

        Ok(owned)
    }

    /// The pool's spot price, `poolState().ammPrice`, from the fast cache
    /// layer (2s TTL) or the head.
    ///
    /// Not the price the contract marks at: every health check and
    /// `valPnl` prices at the fair price of the pool price, the index and
    /// the EMAs ([`crate::math::pricing`]), which [`Self::get_mark`] reads.
    ///
    /// # Errors
    ///
    /// [`ContractError::UnknownBuild`] for a market this crate does not
    /// serve, before the cache is asked; the read's error.
    pub async fn get_pool_price(&self) -> Result<f64> {
        self.immutables().await?;
        let now_ts = now_secs();
        let key = self.market_key();

        // Check cache
        {
            let cache = self.chain.state_cache().lock().unwrap();
            if let Some(price) = cache.get_pool_price(&key, now_ts) {
                tracing::trace!(price, "pool price cache hit");
                return Ok(price);
            }
        }

        // Fetch from chain
        let perp = v1::Perp::new(self.perp, self.chain.provider());
        let pool_state = perp.poolState().call().await?;
        let price = price_x96_to_f64(pool_state.ammPrice)?;

        tracing::debug!(price, "pool price fetched");

        // Update cache
        {
            let mut cache = self.chain.state_cache().lock().unwrap();
            cache.put_pool_price(key, price, now_ts);
        }

        Ok(price)
    }

    /// Get taker open interest for the market.
    ///
    /// Reads the latest block. For open interest at a known block, next to
    /// the capacity it draws on, use
    /// [`StateAt::capacity`](super::StateAt::capacity).
    ///
    /// # Errors
    ///
    /// As [`Self::get_pool_price`].
    pub async fn get_open_interest(&self) -> Result<OpenInterest> {
        self.immutables().await?;
        let perp = v1::Perp::new(self.perp, self.chain.provider());
        Ok(perp.openInterest().call().await?.into())
    }

    /// Get the current daily funding rate for the market.
    ///
    /// Divides funding in USD per perp per day by the mark from the same
    /// `rates()` read. Positive funding charges longs. Cached for 2s.
    ///
    /// # Errors
    ///
    /// As [`Self::get_pool_price`].
    pub async fn get_funding_rate(&self) -> Result<f64> {
        self.immutables().await?;
        let now_ts = now_secs();
        let key = self.market_key();

        // Check cache
        {
            let cache = self.chain.state_cache().lock().unwrap();
            if let Some(rate) = cache.get_funding_rate(&key, now_ts) {
                tracing::trace!(rate, "funding rate cache hit");
                return Ok(rate);
            }
        }

        let perp = v1::Perp::new(self.perp, self.chain.provider());
        let rates = perp.rates().call().await?;
        let daily_rate = funding_fraction(&rates)?;

        tracing::debug!(daily_rate, "funding rate fetched");

        // Update cache
        {
            let mut cache = self.chain.state_cache().lock().unwrap();
            cache.put_funding_rate(key, daily_rate, now_ts);
        }

        Ok(daily_rate)
    }

    /// The market's configuration and its state at the lagged block.
    ///
    /// Resolves the lagged snapshot block (see
    /// [`SNAPSHOT_BLOCK_LAG`](crate::constants::SNAPSHOT_BLOCK_LAG)) from the
    /// node's header, batches the `Perp`'s views at it, then reads `index()`
    /// on the beacon the batch named and the EMA slot together at the same
    /// block: every field of the snapshot is from that one block, which it
    /// carries. The stored pair is in slot 23. The pricing module prices
    /// the advanced pair at that block, and the fee and margin-ratio
    /// modules return their configuration at the same hash, concurrently
    /// with the mark.
    ///
    /// The block comes from the header, not from Multicall3's
    /// `blockAndAggregate`: on Arbitrum `block.number` inside the EVM is the
    /// L1 block number and `blockhash` of it is zero, so it names no block
    /// on the chain being read.
    ///
    /// Both come back because one batch answers both; a caller that wants
    /// only the configuration takes [`Self::get_config`].
    ///
    /// # Errors
    ///
    /// [`ContractError::ModuleNotRegistered`] when the perp has no beacon;
    /// [`ContractError::BlockUnavailable`] (transient) when a read lands on
    /// a replica that does not have the snapshot block.
    pub async fn get_snapshot(&self) -> Result<(MarketConfig, MarketSnapshot)> {
        let immutables = self.immutables().await?;
        let perp = v1::Perp::new(self.perp, self.chain.provider());
        let state = self.state().await?;
        let block = state.block();
        let (modules, pool_state, rates, oi, ema_window) = self
            .chain
            .multicall_at(state.id())
            .add(perp.modules())
            .add(perp.poolState())
            .add(perp.rates())
            .add(perp.openInterest())
            .add(perp.emaWindow())
            .aggregate()
            .await
            .map_err(|e| pinned_read_error(multicall_error(e), block.number))?;

        let pool_price = read_price(pool_state.ammPrice, "pool price")?;
        let funding_rate_daily = funding_fraction(&rates)?;
        let views = V1Views {
            modules,
            pool_state,
            last_touch: rates.lastTouch.to::<u64>(),
            ema_window: u64::from(u24_to_u32(ema_window)),
        };
        let modules = &views.modules;
        let ((mark, stored_emas), fees, bounds) = tokio::try_join!(
            state.v1_mark_from(&views),
            async {
                self.fetch_fees(modules.fees, state.id())
                    .await
                    .map_err(|e| pinned_read_error(e, block.number))
            },
            async {
                self.fetch_bounds(modules.marginRatios, state.id())
                    .await
                    .map_err(|e| pinned_read_error(e, block.number))
            },
        )?;
        let config = MarketConfig {
            perp: self.perp,
            tick_spacing: immutables.tick_spacing,
            ema_window: views.ema_window,
            pool_price,
            beacon: modules.beacon,
            bounds,
            fees,
        };
        let snapshot = MarketSnapshot {
            block,
            pool_price,
            index_price: mark.index,
            mark: mark.price,
            emas: Emas::stored(stored_emas, views.last_touch),
            funding_rate_daily,
            open_interest: OpenInterest::new(PerpAtoms::new(oi.long), PerpAtoms::new(oi.short)),
        };
        Ok((config, snapshot))
    }

    // ── Cache helpers ───────────────────────────────────────────────

    /// Get bounds from cache or fetch from the `IMarginRatios` module at `ratios_addr`.
    async fn get_or_fetch_bounds(&self, ratios_addr: Address) -> Result<Bounds> {
        let now_ts = now_secs();
        let key = (self.perp.into(), Some(ratios_addr.into()));

        let cached = {
            let cache = self.chain.state_cache().lock().unwrap();
            cache.scoped_bounds(key, now_ts).cloned()
        };

        match cached {
            Some(cached) => Ok(Bounds::from(cached)),
            None => {
                let bounds = self.fetch_bounds(ratios_addr, BlockId::latest()).await?;
                let mut cache = self.chain.state_cache().lock().unwrap();
                cache.put_scoped_bounds(key, CachedBounds::from(bounds), now_ts);
                Ok(bounds)
            }
        }
    }

    /// The two bounds guaranteed by IFees, read with the market as caller.
    async fn fetch_fees(&self, fees_addr: Address, block: BlockId) -> Result<Fees> {
        let fees = registered_module(fees_addr, "IFees")?;
        let (max, liquidation) = self
            .chain
            .call_pair(
                self.perp,
                block,
                (fees, v1::IFees::maxSwapFeeCall {}),
                (fees, v1::IFees::liqFeeCall {}),
            )
            .await?;
        Ok(Fees {
            max_swap_fee: fee_ratio(max, "maxSwapFee")?,
            liquidation_fee: Ratio::from_e6(u24_to_u32(liquidation))?,
        })
    }

    /// Fetch taker margin-ratio bounds from the `IMarginRatios` module contract.
    async fn fetch_bounds(&self, ratios_addr: Address, block: BlockId) -> Result<Bounds> {
        let ratios_contract = v1::IMarginRatios::new(
            registered_module(ratios_addr, "IMarginRatios")?,
            self.chain.provider(),
        );
        let taker = ratios_contract
            .takerMarginRatios()
            .from(self.perp)
            .block(block)
            .call()
            .await?;

        Ok(Bounds {
            min_margin: scale_from_6dec(MIN_OPENING_MARGIN as i128),
            // The initial margin ratio is the minimum margin → maximum leverage.
            max_taker_leverage: Ratio::from_e6(u24_to_u32(taker.init))?.leverage()?,
            liquidation_taker_ratio: Ratio::from_e6(u24_to_u32(taker.liq))?,
        })
    }
}

pub(super) fn fee_ratio(value: U256, name: &str) -> Result<Ratio> {
    let value = u32::try_from(value).map_err(|_| ValidationError::Overflow {
        context: format!("{name} exceeds uint32"),
    })?;
    Ok(Ratio::from_e6(value)?)
}

impl PerpClient {
    /// The signer's USDC balance:
    /// [`ChainReader::balance_of`](super::ChainReader::balance_of) at this
    /// client's address. Every other read is on [`Self::market`] or
    /// [`Self::chain`]; this one stays here because only the client knows
    /// whose balance "mine" is.
    pub async fn get_usdc_balance(&self) -> Result<UsdcAtoms> {
        self.chain().balance_of(self.address).await
    }
}

/// Characterisation of the reads as deployed: each test pins what a read
/// asks the chain, what it makes of the answer, and what it keeps.
#[cfg(test)]
mod tests {
    use alloy::primitives::Uint;
    use alloy::sol_types::SolCall;

    use super::*;
    use crate::client::Balances;
    use crate::client::mock::{self, BEACON, Rpc, e6, failed_row, ok_row, returns, x96};
    use crate::constants::SNAPSHOT_BLOCK_LAG;
    use crate::contracts::v1::{
        IBeacon, IFees, IMarginRatios, IPricing, Modules, Perp, PerpGuardHook, Rates,
    };
    use crate::contracts::{IERC20, IMulticall3};
    use crate::errors::PerpCityError;
    use crate::math::BlockContext;
    use crate::math::pricing::PricePair;
    use crate::units::{PerpDelta, Side, UsdcDelta};

    /// The market's tick spacing in these tests.
    const SPACING: i32 = 30;

    /// The `IFees` module's views, in one batch, and what they decode to.
    fn fees_answers(rpc: &Rpc) {
        rpc.call::<IFees::maxSwapFeeCall>(&U256::from(8_600u32));
        rpc.call::<IFees::liqFeeCall>(&e6(50_000));
    }

    /// A ratio from its millionths, as the modules store one.
    fn ratio(value: u32) -> Ratio {
        Ratio::from_e6(value).unwrap()
    }

    fn expected_fees() -> Fees {
        Fees {
            max_swap_fee: ratio(8_600),
            liquidation_fee: ratio(50_000),
        }
    }

    /// The `IMarginRatios` module's taker read, and what it decodes to.
    fn bounds_answers(rpc: &Rpc) {
        rpc.call::<IMarginRatios::takerMarginRatiosCall>(&IMarginRatios::takerMarginRatiosReturn {
            init: e6(100_000),
            liq: e6(50_000),
            backstop: e6(20_000),
        });
    }

    fn expected_bounds() -> Bounds {
        Bounds {
            min_margin: 5.0,
            max_taker_leverage: 10.0,
            liquidation_taker_ratio: ratio(50_000),
        }
    }

    // ── Narrowing a helper to the reads it makes ──────────────────────

    /// What a downstream read helper looks like once it says it only
    /// reads: bounded on the market reader, not the client.
    async fn pool_price_of(market: impl AsRef<MarketReader>) -> Result<f64> {
        market.as_ref().get_pool_price().await
    }

    /// A helper narrowed to `impl AsRef<MarketReader>` still takes the
    /// client a caller already holds, and takes the bare reader too — so
    /// narrowing costs the caller nothing.
    #[tokio::test]
    async fn a_helper_narrowed_to_the_market_reader_accepts_the_client() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<Perp::poolStateCall>(&mock::pool_state(x96(3, 1)));

        assert_eq!(pool_price_of(&client).await.unwrap(), 1.5);
        assert_eq!(
            pool_price_of(client.market()).await.unwrap(),
            1.5,
            "cache hit"
        );
        assert!(rpc.is_drained());
    }

    // ── Fast layer: pool price, funding, balance ──────────────────────

    /// `poolState().ammPrice` is Q96; the read hands back the plain price.
    #[tokio::test]
    async fn pool_price_is_pool_state_scaled_from_x96() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<Perp::poolStateCall>(&mock::pool_state(x96(3, 1)));

        assert_eq!(client.market().get_pool_price().await.unwrap(), 1.5);
        assert!(rpc.is_drained(), "one eth_call");
    }

    /// The fast layer answers a second read without an RPC — the queue is
    /// empty, so an RPC would fail — until the caller invalidates it.
    #[tokio::test]
    async fn pool_price_is_served_from_the_fast_layer_until_invalidated() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<Perp::poolStateCall>(&mock::pool_state(x96(3, 1)));
        assert_eq!(client.market().get_pool_price().await.unwrap(), 1.5);

        assert_eq!(
            client.market().get_pool_price().await.unwrap(),
            1.5,
            "cache hit"
        );

        client.chain().invalidate_fast_cache();
        rpc.call::<Perp::poolStateCall>(&mock::pool_state(x96(1, 0)));
        assert_eq!(client.market().get_pool_price().await.unwrap(), 1.0);
        assert!(rpc.is_drained());
    }

    /// `rates().fundingPerDay` is an `int88` scaled by 1e18; the sign is
    /// the contract's (positive: longs pay shorts).
    #[tokio::test]
    async fn funding_rate_divides_by_the_mark_at_the_same_touch() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<Perp::ratesCall>(&Rates {
            lastMark: x96(25, 0),
            ..mock::rates(-125_000_000_000_000_000)
        });

        assert_eq!(client.market().get_funding_rate().await.unwrap(), -0.005);
        assert_eq!(
            client.market().get_funding_rate().await.unwrap(),
            -0.005,
            "cache hit"
        );

        client.chain().invalidate_fast_cache();
        rpc.call::<Perp::ratesCall>(&Rates {
            lastMark: x96(25, 0),
            ..mock::rates(50_000_000_000_000_000)
        });
        assert_eq!(client.market().get_funding_rate().await.unwrap(), 0.002);
        assert!(rpc.is_drained());
    }

    /// The signer's USDC balance, exact to the atom, and cached in the fast
    /// layer alongside the prices.
    #[tokio::test]
    async fn usdc_balance_is_exact_and_cached() {
        let (client, rpc) = mock::client();
        rpc.call::<IERC20::balanceOfCall>(&U256::from(1_234_567u32));

        let balance = UsdcAtoms::new(1_234_567);
        assert_eq!(client.get_usdc_balance().await.unwrap(), balance);
        assert_eq!(
            client.get_usdc_balance().await.unwrap(),
            balance,
            "cache hit"
        );

        client.chain().invalidate_fast_cache();
        rpc.call::<IERC20::balanceOfCall>(&U256::ZERO);
        assert_eq!(client.get_usdc_balance().await.unwrap(), UsdcAtoms::ZERO);
        assert!(rpc.is_drained());
    }

    /// A balance beyond `u128` is an overflow, not a saturated number.
    #[tokio::test]
    async fn usdc_balance_beyond_u128_is_an_overflow() {
        let (client, rpc) = mock::client();
        rpc.call::<IERC20::balanceOfCall>(&(U256::from(u128::MAX) + U256::from(1u8)));

        let err = client.get_usdc_balance().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Validation(ValidationError::Overflow { .. })
            ),
            "{err}"
        );
    }

    // ── Failure surface ───────────────────────────────────────────────

    /// A transport failure in the market's identity read is transient,
    /// since the node gave no answer. One inside a later contract call
    /// surfaces as an ABI error wrapping the transport error — which
    /// [`PerpCityError::is_transient`] does not classify as transient.
    /// Recorded as is; the classification is #115.
    #[tokio::test]
    async fn a_transport_failure_in_a_contract_call_is_an_abi_error() {
        let (client, rpc) = mock::client();
        rpc.fails("connection reset");
        let err = client.market().get_pool_price().await.unwrap_err();
        assert!(matches!(err, PerpCityError::Rpc(_)), "{err}");
        assert!(err.is_transient());

        rpc.immutables();
        rpc.fails("connection reset");
        let err = client.market().get_pool_price().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Abi(alloy::contract::Error::TransportError(_))
            ),
            "{err}"
        );
        assert!(!err.is_transient(), "not classified transient today");
    }

    // ── Uncached single reads ─────────────────────────────────────────

    /// The beacon's `index()` is Q96, read by `eth_call` without sending.
    #[tokio::test]
    async fn index_price_is_the_beacon_index_scaled_from_x96() {
        let (client, rpc) = mock::client();
        rpc.call::<IBeacon::indexCall>(&IBeacon::indexReturn {
            index: x96(5, 2),
            updatedAt: U256::from(1u8),
        });

        assert_eq!(client.chain().get_index_price(BEACON).await.unwrap(), 1.25);
        assert!(rpc.is_drained(), "one eth_call, nothing cached");
    }

    /// A zero index is a beacon with nothing to say, not a price of zero.
    #[tokio::test]
    async fn a_zero_index_is_an_invalid_price() {
        let (client, rpc) = mock::client();
        rpc.call::<IBeacon::indexCall>(&IBeacon::indexReturn {
            index: U256::ZERO,
            updatedAt: U256::from(1u8),
        });

        let err = client.chain().get_index_price(BEACON).await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Validation(ValidationError::InvalidPrice { .. })
            ),
            "{err}"
        );
    }

    /// The head reads refuse a market of another build before reading it
    /// or answering from the cache.
    #[tokio::test]
    async fn head_reads_refuse_a_market_of_another_build() {
        let (client, rpc) = mock::client();
        for _ in 0..3 {
            rpc.immutables_with_hook(Address::repeat_byte(0x99));
        }
        let market = client.market();
        for refused in [
            market.get_pool_price().await.map(drop),
            market.get_open_interest().await.map(drop),
            market.get_funding_rate().await.map(drop),
        ] {
            assert!(matches!(
                refused,
                Err(PerpCityError::Contract(ContractError::UnknownBuild { .. }))
            ));
        }
        assert!(rpc.is_drained());
    }

    /// Open interest is stored in perp atoms (six decimals).
    #[tokio::test]
    async fn open_interest_is_the_contracts_pair_of_counts() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.call::<Perp::openInterestCall>(&mock::open_interest(1_500_000, 250_000));

        let oi = client.market().get_open_interest().await.unwrap();
        assert_eq!(
            (oi.long, oi.short),
            (PerpAtoms::new(1_500_000), PerpAtoms::new(250_000))
        );
        assert_eq!(*oi.on(Side::Short), oi.short);
        assert_eq!(oi.total(), PerpAtoms::new(1_750_000));
        assert!(rpc.is_drained());
    }

    // ── Positions ─────────────────────────────────────────────────────

    /// A position's row is read with its owner; a closed taker's deleted
    /// row, which no one owns, is `PositionNotFound`.
    #[tokio::test]
    async fn get_position_reads_the_row_and_its_owner() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.aggregate3(vec![
            ok_row(returns::<Perp::positionsCall>(&mock::position_with(
                -400_000, 9_000_000, 10_000_000, 0,
            ))),
            ok_row(returns::<Perp::positionOwnerCall>(&BEACON)),
        ]);
        let row = client.market().get_position(U256::from(2u8)).await.unwrap();
        assert_eq!(
            (row.perp, row.usd, row.margin),
            (
                PerpDelta::new(-400_000),
                UsdcDelta::new(9_000_000),
                UsdcAtoms::new(10_000_000),
            )
        );

        rpc.aggregate3(vec![
            ok_row(returns::<Perp::positionsCall>(&mock::position(0))),
            ok_row(returns::<Perp::positionOwnerCall>(&Address::ZERO)),
        ]);
        let err = client
            .market()
            .get_position(U256::from(3u8))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::PositionNotFound { pos_id })
                    if pos_id == U256::from(3u8)
            ),
            "{err}"
        );
        assert!(rpc.is_drained(), "poolKey, poolId, then one row per read");
    }

    /// An unknown build reads its pool key and nothing more.
    #[tokio::test]
    async fn get_position_refuses_an_unknown_build() {
        let (client, rpc) = mock::client();
        rpc.call::<Perp::poolKeyCall>(&mock::pool_key_with_hook(30, Address::repeat_byte(0x0e)));
        let err = client.market().get_position(U256::ONE).await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::UnknownBuild { .. })
            ),
            "{err}"
        );
        assert!(rpc.is_drained());
        rpc.call::<Perp::poolKeyCall>(&mock::pool_key_with_hook(30, Address::repeat_byte(0x0e)));
        let err = client
            .market()
            .get_positions_by_owner(Address::repeat_byte(0xaa))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::UnknownBuild { .. })
            ),
            "{err}"
        );
        assert!(rpc.is_drained(), "no nextPosId, no owner read");
    }

    /// The walk asks `positionOwner` for every id below `nextPosId`: the
    /// zero address is an inactive id (a closed taker), another owner's
    /// id is skipped, and the owner's position is found. A revert is an
    /// error, since `positionOwner` never reverts.
    #[tokio::test]
    async fn positions_by_owner_asks_position_owner() {
        let owner = Address::repeat_byte(0xaa);
        let (client, rpc) = mock::client();
        rpc.immutables();
        let head = rpc.block(100, 1_700_000_000);
        rpc.call::<Perp::nextPosIdCall>(&U256::from(4u8));
        rpc.aggregate3(vec![
            ok_row(returns::<Perp::positionOwnerCall>(&owner)),
            ok_row(returns::<Perp::positionOwnerCall>(&Address::ZERO)),
            ok_row(returns::<Perp::positionOwnerCall>(&Address::repeat_byte(
                0xbb,
            ))),
        ]);
        let owned = client.market().get_positions_by_owner(owner).await.unwrap();
        assert_eq!(owned, vec![U256::ONE]);
        assert_eq!(
            rpc.selectors(),
            [
                Perp::poolKeyCall::SELECTOR,
                PerpGuardHook::perpsCall::SELECTOR,
                Perp::nextPosIdCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
                Perp::positionOwnerCall::SELECTOR,
            ]
        );
        assert_eq!(rpc.call_blocks()[2..], [BlockId::hash(head); 2]);
        assert!(rpc.is_drained(), "nextPosId and one owner multicall");

        rpc.block(101, 1_700_000_001);
        rpc.call::<Perp::nextPosIdCall>(&U256::from(2u8));
        rpc.aggregate3(vec![failed_row()]);
        let err = client
            .market()
            .get_positions_by_owner(owner)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::MulticallFailed { .. })
            ),
            "{err}"
        );
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn positions_by_owner_stays_pinned_across_batch_windows() {
        let owner = Address::repeat_byte(0xaa);
        let (client, rpc) = mock::client();
        rpc.immutables();
        let head = rpc.block(100, 1_700_000_000);
        let last = U256::from(MAX_ROW_BATCH * CHUNK_READ_CONCURRENCY + 1);
        rpc.call::<Perp::nextPosIdCall>(&(last + U256::ONE));
        let inactive = ok_row(returns::<Perp::positionOwnerCall>(&Address::ZERO));
        let active = ok_row(returns::<Perp::positionOwnerCall>(&owner));
        for chunk in 0..CHUNK_READ_CONCURRENCY {
            let mut rows = vec![inactive.clone(); MAX_ROW_BATCH];
            if chunk == 0 {
                rows[0] = active.clone();
            }
            rpc.aggregate3(rows);
        }
        rpc.aggregate3(vec![active]);

        let owned = client.market().get_positions_by_owner(owner).await.unwrap();
        assert_eq!(owned, [U256::ONE, last]);
        assert_eq!(
            rpc.call_blocks()[2..],
            [BlockId::hash(head); CHUNK_READ_CONCURRENCY + 2],
        );
        assert!(rpc.is_drained());
    }

    /// The zero address is an inactive id, never a holder: a walk for
    /// `Address::ZERO` finds no closed id, and a walk for the holder finds
    /// only its active one.
    #[tokio::test]
    async fn positions_by_owner_never_finds_a_closed_id() {
        let holder = Address::repeat_byte(0xaa);
        let (client, rpc) = mock::client();
        rpc.immutables();
        for owner in [Address::ZERO, holder] {
            rpc.block(100, 1_700_000_000);
            rpc.call::<Perp::nextPosIdCall>(&U256::from(3u8));
            rpc.aggregate3(vec![
                ok_row(returns::<Perp::positionOwnerCall>(&holder)),
                ok_row(returns::<Perp::positionOwnerCall>(&Address::ZERO)),
            ]);
            let owned = client.market().get_positions_by_owner(owner).await.unwrap();
            let expected = if owner == holder {
                vec![U256::ONE]
            } else {
                vec![]
            };
            assert_eq!(owned, expected, "{owner}");
            assert!(rpc.is_drained(), "{owner}");
        }
    }

    /// Ids start at 1, so a `nextPosId` of 0 or 1 means nothing was ever
    /// opened, and the counter is the only read after the identity.
    #[tokio::test]
    async fn positions_by_owner_of_an_empty_market_reads_the_counter_alone() {
        let owner = Address::repeat_byte(0xaa);
        for next in [0u8, 1] {
            let (client, rpc) = mock::client();
            rpc.immutables();
            rpc.block(100, 1_700_000_000);
            rpc.call::<Perp::nextPosIdCall>(&U256::from(next));

            assert!(
                client
                    .market()
                    .get_positions_by_owner(owner)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(rpc.is_drained());
        }
    }

    /// The walk is bounded by `u64`; a counter beyond it is an overflow,
    /// not a walk that never ends.
    #[tokio::test]
    async fn positions_by_owner_rejects_a_counter_beyond_u64() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        rpc.block(100, 1_700_000_000);
        rpc.call::<Perp::nextPosIdCall>(&(U256::from(u64::MAX) + U256::from(1u8)));

        let err = client
            .market()
            .get_positions_by_owner(Address::repeat_byte(0xaa))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Validation(ValidationError::Overflow { .. })
            ),
            "{err}"
        );
    }

    // ── Fee reads and cached market-specific margin bounds ──────────

    /// The `Perp` batch that opens `get_config`: these modules, a pool at
    /// this price, and the EMA window.
    fn config_batch(rpc: &Rpc, modules: Modules, pool_price: U256) {
        rpc.aggregate(
            0,
            [
                returns::<Perp::modulesCall>(&modules),
                returns::<Perp::poolStateCall>(&mock::pool_state(pool_price)),
                returns::<Perp::emaWindowCall>(&e6(3_600)),
            ],
        );
    }

    /// [`config_batch`] for the mocked modules and pool price 3.
    fn config_answers(rpc: &Rpc) {
        config_batch(rpc, mock::modules(), x96(3, 1));
    }

    /// A pool whose price reads as zero is uninitialised, not a market at
    /// price zero: the read refuses it rather than seeding a cache with it.
    #[tokio::test]
    async fn a_zero_pool_price_is_an_invalid_price() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        config_batch(&rpc, mock::modules(), U256::ZERO);

        let err = client.market().get_config().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Validation(ValidationError::InvalidPrice { .. })
            ),
            "{err}"
        );
    }

    /// The config read asks the `Perp` for its modules, then asks the
    /// modules it named: the fees batch and the taker ratios, decoded
    /// into fractions.
    #[tokio::test]
    async fn perp_config_reads_the_perp_then_the_modules_it_names() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        config_answers(&rpc);
        fees_answers(&rpc);
        bounds_answers(&rpc);

        let config = client.market().get_config().await.unwrap();
        assert_eq!(
            config,
            MarketConfig {
                perp: mock::PERP,
                tick_spacing: SPACING,
                ema_window: 3_600,
                pool_price: Price::from_x96(x96(3, 1)),
                beacon: BEACON,
                bounds: expected_bounds(),
                fees: expected_fees(),
            }
        );
        assert!(
            rpc.is_drained(),
            "the perp batch, the fees batch, takerMarginRatios"
        );
    }

    #[tokio::test]
    async fn a_shared_margin_module_can_set_different_bounds_for_each_market() {
        let (chain, rpc) = mock::chain();
        let module = mock::modules().marginRatios;
        for (address, initial) in [(mock::PERP, 100_000), (Address::repeat_byte(0x92), 250_000)] {
            rpc.immutables_with_hook(mock::V1_HOOK);
            rpc.registration(address);
            config_answers(&rpc);
            fees_answers(&rpc);
            rpc.call::<IMarginRatios::takerMarginRatiosCall>(
                &IMarginRatios::takerMarginRatiosReturn {
                    init: e6(initial),
                    liq: e6(50_000),
                    backstop: e6(20_000),
                },
            );
            let config = chain.market(address).get_config().await.unwrap();
            assert_eq!(
                config.bounds.max_taker_leverage,
                1_000_000.0 / f64::from(initial)
            );
            assert!(rpc.call_routes().contains(&(Some(address), Some(module))));
            assert!(rpc.is_drained());
        }
    }

    /// The bounds live in the slow layer: a second config read asks the
    /// `Perp` and its fees but not the margin ratios, `invalidate_fast_cache`
    /// leaves them in place, and `invalidate_all_cache` is what evicts them.
    #[tokio::test]
    async fn bounds_survive_a_fast_invalidation_but_not_a_full_one() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        config_answers(&rpc);
        fees_answers(&rpc);
        bounds_answers(&rpc);
        let first = client.market().get_config().await.unwrap();

        config_answers(&rpc);
        fees_answers(&rpc);
        assert_eq!(client.market().get_config().await.unwrap(), first);
        assert!(rpc.is_drained(), "the margin ratios were not asked again");

        client.chain().invalidate_fast_cache();
        config_answers(&rpc);
        fees_answers(&rpc);
        assert_eq!(client.market().get_config().await.unwrap(), first);
        assert!(rpc.is_drained(), "the slow layer is untouched");

        client.chain().invalidate_all_cache();
        config_answers(&rpc);
        fees_answers(&rpc);
        bounds_answers(&rpc);
        assert_eq!(client.market().get_config().await.unwrap(), first);
        assert!(
            rpc.is_drained(),
            "evicted: the margin ratios are asked again"
        );
    }

    /// A zero module address is rejected by name before it is called, so
    /// no RPC goes to the zero address.
    #[tokio::test]
    async fn an_unregistered_module_is_named_before_it_is_asked() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        let modules = Modules {
            fees: Address::ZERO,
            ..mock::modules()
        };
        config_batch(&rpc, modules, x96(3, 1));

        let err = client.market().get_config().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::ModuleNotRegistered { ref module })
                    if module == "IFees"
            ),
            "{err}"
        );
        assert!(
            rpc.is_drained(),
            "the perp was read; the fees module was not"
        );
    }

    // ── Multicall reads ───────────────────────────────────────────────

    /// N addresses cost one RPC: N `balanceOf` rows then N `getEthBalance`
    /// rows, paired back up in input order.
    #[tokio::test]
    async fn balances_batch_bundles_usdc_then_eth_into_one_multicall() {
        let holders = [Address::repeat_byte(0xa1), Address::repeat_byte(0xa2)];
        let (client, rpc) = mock::client();
        rpc.aggregate3(vec![
            ok_row(returns::<IERC20::balanceOfCall>(&U256::from(1_000_000u32))),
            ok_row(returns::<IERC20::balanceOfCall>(&U256::from(2_500_000u32))),
            ok_row(returns::<IMulticall3::getEthBalanceCall>(&U256::from(5u8))),
            ok_row(returns::<IMulticall3::getEthBalanceCall>(&U256::ZERO)),
        ]);

        let balances = client.chain().get_balances_batch(&holders).await.unwrap();
        let expected = [
            Balances {
                usdc: UsdcAtoms::new(1_000_000),
                eth_wei: U256::from(5u8),
            },
            Balances {
                usdc: UsdcAtoms::new(2_500_000),
                eth_wei: U256::ZERO,
            },
        ];
        assert_eq!(balances, expected);
        assert!(rpc.is_drained(), "one eth_call for four sub-calls");
    }

    /// No addresses, no RPC.
    #[tokio::test]
    async fn balances_batch_of_nobody_makes_no_rpc() {
        let (client, rpc) = mock::client();

        assert!(
            client
                .chain()
                .get_balances_batch(&[])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(rpc.is_drained());
    }

    /// A multicall that answers with the wrong number of rows, or a row
    /// that reverted, is a multicall failure rather than a partial answer.
    #[tokio::test]
    async fn a_short_or_reverted_balance_row_is_a_multicall_failure() {
        let holders = [Address::repeat_byte(0xa1), Address::repeat_byte(0xa2)];
        let usdc = || ok_row(returns::<IERC20::balanceOfCall>(&U256::ZERO));
        let eth = || ok_row(returns::<IMulticall3::getEthBalanceCall>(&U256::ZERO));

        let (client, rpc) = mock::client();
        rpc.aggregate3(vec![usdc(), usdc(), eth()]);
        let err = client
            .chain()
            .get_balances_batch(&holders)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::MulticallFailed { .. })
            ),
            "short: {err}"
        );

        rpc.aggregate3(vec![usdc(), failed_row(), eth(), eth()]);
        let err = client
            .chain()
            .get_balances_batch(&holders)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::MulticallFailed { .. })
            ),
            "reverted row: {err}"
        );
        assert!(rpc.is_drained());
    }

    /// The block time of every snapshot in these tests, and the market's
    /// last touch, so the stored EMAs need no advancing.
    const SNAPSHOT_TIME: u64 = 1_700_000_000;

    /// The five `Perp` views the snapshot batches: pool price 1.5, last
    /// touched at the block time.
    fn snapshot_views() -> [Vec<u8>; 5] {
        [
            returns::<Perp::modulesCall>(&mock::modules()),
            returns::<Perp::poolStateCall>(&mock::pool_state(x96(3, 1))),
            returns::<Perp::ratesCall>(&Rates {
                lastTouch: Uint::from(SNAPSHOT_TIME),
                lastMark: x96(25, 0),
                ..mock::rates(-125_000_000_000_000_000)
            }),
            returns::<Perp::openInterestCall>(&mock::open_interest(1_500_000, 250_000)),
            returns::<Perp::emaWindowCall>(&e6(3_600)),
        ]
    }

    /// The mark the pricing module answers in these tests.
    fn module_mark() -> U256 {
        x96(11, 3)
    }

    /// The accepted index and the stored EMAs' word, read together after
    /// the batch, then the pricing module's mark: index 1.25, both EMAs
    /// 1.0.
    fn mark_answers(rpc: &Rpc) {
        let one = x96(1, 0).to::<u128>();
        rpc.aggregate3(vec![ok_row(returns::<Perp::readBeaconIndexCall>(
            &x96(5, 2).to::<u128>(),
        ))]);
        rpc.storage(mock::emas_word(one, one));
        rpc.call::<IPricing::fairPriceCall>(&module_mark());
    }

    /// Answer the head and the lagged header the snapshot pins to, so the
    /// snapshot's block is `number`; returns the header's hash.
    fn snapshot_block(rpc: &Rpc, number: u64) -> B256 {
        rpc.quantity(number + SNAPSHOT_BLOCK_LAG);
        rpc.block(number, SNAPSHOT_TIME)
    }

    /// The snapshot is the lagged block, one multicall for the `Perp`'s
    /// views, then the index, the EMA slot, the pricing module's mark, the
    /// fees and the taker margin ratios, every one at that block (each
    /// call and the storage read checked), a second snapshot included: a ratio change at the same module address cannot
    /// leak in from another block. It carries that block, the module's
    /// mark, and the stored pair itself.
    #[tokio::test]
    async fn perp_snapshot_is_one_block() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        let hash = snapshot_block(&rpc, 100);
        rpc.aggregate(100, snapshot_views());
        mark_answers(&rpc);
        fees_answers(&rpc);
        bounds_answers(&rpc);

        let (data, snapshot) = client.market().get_snapshot().await.unwrap();
        assert_eq!(
            data,
            MarketConfig {
                perp: mock::PERP,
                tick_spacing: SPACING,
                ema_window: 3_600,
                pool_price: Price::from_x96(x96(3, 1)),
                beacon: BEACON,
                bounds: expected_bounds(),
                fees: expected_fees(),
            }
        );
        let one = Price::from_x96(x96(1, 0));
        assert_eq!(
            snapshot,
            MarketSnapshot {
                block: BlockContext {
                    number: 100,
                    hash,
                    timestamp: SNAPSHOT_TIME,
                },
                pool_price: Price::from_x96(x96(3, 1)),
                index_price: Price::from_x96(x96(5, 2)),
                mark: Price::from_x96(module_mark()),
                emas: Emas {
                    amm_price: one,
                    index: one,
                    last_touch: SNAPSHOT_TIME,
                },
                funding_rate_daily: -0.005,
                open_interest: OpenInterest {
                    long: PerpAtoms::new(1_500_000),
                    short: PerpAtoms::new(250_000),
                },
            }
        );
        assert!(
            rpc.is_drained(),
            "blockNumber, header, multicall, index, emas, mark, fees, ratios"
        );
        // Every read after the cold pool and registration checks names the block.
        let calls = rpc.call_blocks();
        assert!(
            calls[2..].iter().all(|block| *block == BlockId::hash(hash)),
            "{calls:?}"
        );
        assert_eq!(rpc.storage_blocks(), [BlockId::hash(hash)]);

        let first = calls.len();
        let hash = snapshot_block(&rpc, 101);
        rpc.aggregate(101, snapshot_views());
        mark_answers(&rpc);
        fees_answers(&rpc);
        bounds_answers(&rpc);
        assert_eq!(
            client.market().get_snapshot().await.unwrap(),
            (
                data,
                MarketSnapshot {
                    block: BlockContext {
                        number: 101,
                        hash,
                        timestamp: SNAPSHOT_TIME,
                    },
                    ..snapshot
                }
            )
        );
        assert!(rpc.is_drained(), "the ratios read again");
        let calls = rpc.call_blocks();
        assert!(
            calls[first..]
                .iter()
                .all(|block| *block == BlockId::hash(hash)),
            "{calls:?}"
        );
        assert_eq!(rpc.storage_blocks()[1..], [BlockId::hash(hash)]);
    }

    /// The block is the node's header, never Multicall3's own
    /// `block.number`: on Arbitrum that is the L1 block number, and a read
    /// pinned to it names no block on the chain.
    #[tokio::test]
    async fn perp_snapshot_block_is_the_header_not_the_evm_block_number() {
        const L1_BLOCK: u64 = 26_090_712;
        let (client, rpc) = mock::client();
        rpc.immutables();
        snapshot_block(&rpc, 510_368_453);
        rpc.aggregate(L1_BLOCK, snapshot_views());
        mark_answers(&rpc);
        fees_answers(&rpc);
        bounds_answers(&rpc);

        let (_, snapshot) = client.market().get_snapshot().await.unwrap();
        assert_eq!(snapshot.block.number, 510_368_453);
        assert!(rpc.is_drained());
    }

    /// Every read is pinned to the snapshot block, so a replica behind the
    /// one that served the header refuses it: a transient failure naming
    /// the block, not an opaque one a retry loop would give up on.
    #[tokio::test]
    async fn perp_snapshot_on_a_lagging_replica_is_block_unavailable() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        snapshot_block(&rpc, 100);
        rpc.aggregate(100, snapshot_views());
        rpc.fails("header not found");

        let err = client.market().get_snapshot().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::BlockUnavailable { number: 100 })
            ),
            "{err}"
        );
        assert!(err.is_transient());
        assert!(rpc.is_drained());
    }

    /// A perp with no beacon fails by name after the batch, before the
    /// index read that would decode nothing from the zero address.
    #[tokio::test]
    async fn perp_snapshot_without_a_beacon_names_the_missing_interface() {
        let (client, rpc) = mock::client();
        rpc.immutables();
        let [_, pool_state, rates, oi, window] = snapshot_views();
        let modules = returns::<Perp::modulesCall>(&Modules {
            beacon: Address::ZERO,
            ..mock::modules()
        });
        snapshot_block(&rpc, 100);
        rpc.aggregate(100, [modules, pool_state, rates, oi, window]);

        let err = client.market().get_snapshot().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::ModuleNotRegistered { ref module })
                    if module == "IBeacon"
            ),
            "{err}"
        );
        assert!(rpc.is_drained());
    }

    /// With no time since the last touch the EMAs are the stored pair, and
    /// the mark is the pricing module's answer: the plumbing is pinned
    /// without re-deriving the EMA math, which has its own tests.
    #[tokio::test]
    async fn the_mark_is_read_at_the_lagged_block() {
        const TOUCHED_AT: u64 = 1_700_000_000;
        let one = x96(1, 0);
        let (client, rpc) = mock::client();
        rpc.quantity(100);
        let hash = rpc.block(100 - SNAPSHOT_BLOCK_LAG, TOUCHED_AT);
        rpc.immutables();
        rpc.aggregate(
            100 - SNAPSHOT_BLOCK_LAG,
            [
                returns::<Perp::modulesCall>(&mock::modules()),
                returns::<Perp::poolStateCall>(&mock::pool_state(one)),
                returns::<Perp::ratesCall>(&Rates {
                    lastTouch: Uint::from(TOUCHED_AT),
                    ..mock::rates(0)
                }),
                returns::<Perp::emaWindowCall>(&e6(3_600)),
            ],
        );
        rpc.aggregate3(vec![ok_row(returns::<Perp::readBeaconIndexCall>(
            &one.to::<u128>(),
        ))]);
        rpc.storage(mock::emas_word(one.to::<u128>(), one.to::<u128>()));
        rpc.call::<IPricing::fairPriceCall>(&module_mark());

        let mark = client.market().get_mark().await.unwrap();
        assert_eq!(
            mark,
            Mark {
                block: BlockContext {
                    number: 100 - SNAPSHOT_BLOCK_LAG,
                    hash,
                    timestamp: TOUCHED_AT,
                },
                pool_price: Price::from_x96(one),
                index: Price::from_x96(one),
                emas: PricePair {
                    amm: one.to::<u128>(),
                    index: one.to::<u128>(),
                },
                price: Price::from_x96(module_mark()),
            }
        );
        assert_eq!(mark.fair_price(), mark.price);
        assert!(
            rpc.is_drained(),
            "blockNumber, block, multicall, index, emas, fairPrice"
        );
    }

    /// A perp with no beacon fails by name after the batch, before the
    /// index read that would otherwise decode nothing from the zero
    /// address.
    #[tokio::test]
    async fn a_mark_without_a_beacon_names_the_missing_interface() {
        let one = x96(1, 0);
        let (client, rpc) = mock::client();
        rpc.quantity(100);
        rpc.block(100 - SNAPSHOT_BLOCK_LAG, 1_700_000_000);
        rpc.immutables();
        rpc.aggregate(
            100 - SNAPSHOT_BLOCK_LAG,
            [
                returns::<Perp::modulesCall>(&Modules {
                    beacon: Address::ZERO,
                    ..mock::modules()
                }),
                returns::<Perp::poolStateCall>(&mock::pool_state(one)),
                returns::<Perp::ratesCall>(&mock::rates(0)),
                returns::<Perp::emaWindowCall>(&e6(3_600)),
            ],
        );

        let err = client.market().get_mark().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::ModuleNotRegistered { ref module })
                    if module == "IBeacon"
            ),
            "{err}"
        );
        assert!(rpc.is_drained());
    }
}
