//! The market's event vocabulary: what a `Perp`, its withdrawal
//! controller, its beacon or its pool emitted, decoded once for either
//! tense.
//!
//! Decodes a raw [`Log`] into a typed [`MarketEvent`], whatever transport
//! delivered it: [`crate::feeds`] streams the present over a WebSocket,
//! [`crate::history`] replays the past from log scans, and both speak this
//! vocabulary. Every quantity carries its unit as a type, holding the
//! contract's own integer, so a consumer folds exact integers and converts
//! once, at the end, rather than being handed a rounded `f64` per event.
//!
//! Each `Perp` contract is a single market, so the emitting log's `address`
//! identifies the market (there is no `perp_id`). A market's own events and
//! its controller's are a [`V1Event`], every event of both ABIs. Two more
//! sources complete its record: its beacon's `IndexUpdated`, and the
//! PoolManager's `Initialize`, `Swap` and `ModifyLiquidity` for its pool
//! (perp pools are vanilla V4 pools, so a maker's liquidity change is
//! logged by the PoolManager, `salt == posId`).
//!
//! # Usage
//!
//! ```rust,no_run
//! use perpcity_sdk::events::{MarketEvent, V1Event, decode_log};
//! # use alloy::rpc::types::Log;
//! # fn example(log: &Log) {
//! match decode_log(log) {
//!     Ok(Some(MarketEvent::V1(V1Event::TakerOpened { pos_id, owner, swap, .. }))) => {
//!         // The pool price, not the price the contract marks at.
//!         println!("taker {pos_id} of {owner} opened at {:?}", swap.pool_price.to_f64());
//!     }
//!     Ok(Some(MarketEvent::IndexUpdated { index })) => println!("index {:?}", index.to_f64()),
//!     Ok(Some(_)) => {}
//!     // Not one of ours: another contract's log. Skip it.
//!     Ok(None) => {}
//!     // One of ours that would not decode, so this market's history has a
//!     // gap here. Worth saying out loud rather than skipping.
//!     Err(e) => eprintln!("undecodable market log: {e}"),
//! }
//! # }
//! ```

#![doc = "\n\nThe design of this module: [`src/events/DESIGN.md`](https://github.com/StrobeLabs/perpcity-rust-sdk/blob/main/src/events/DESIGN.md)."]

pub mod receipt;
pub mod v1;

pub use v1::{
    V1Event, V1MakerChange, V1MakerFunding, V1PositionState, V1Swap, V1TakerChange,
    decode_v1_controller_log, decode_v1_perp_log,
};

use alloy::primitives::{Address, B256, I256, LogData, U256};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEvent;
use serde::{Deserialize, Serialize};

use crate::contracts::{IPoolManagerState, v1 as v1_abi};
use crate::errors::ValidationError;
use crate::units::{
    Earnings, FeeGrowth, Funding, FundingCorrection, FundingPerSqrtPriceX192, LDelta, LUnits,
    PerSide, Price, SqrtPrice, UsdcAtoms, UsdcDelta,
};

/// A `v1.0.0` market's cumulative accumulators, its eight words.
///
/// Levels, not growth: what a position owes or has earned is the difference
/// between one of these and the position's own checkpoint. The utilization
/// payments are what takers
/// on each side have paid; the reserve payments the part of them held
/// back from makers; LP fees accrue to the market's own fee growth, not
/// to Uniswap's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1Cumulatives {
    /// `fundingX96`.
    pub funding: Funding,
    /// `fundingDivSqrtPX192`.
    pub funding_div_sqrt_p: FundingPerSqrtPriceX192,
    /// `lpFeeGrowthGlobalX128`.
    pub lp_fee_growth: FeeGrowth,
    /// `longUtilPaymentsX96` and `shortUtilPaymentsX96`.
    pub util_payments: PerSide<Earnings>,
    /// `longReserveUtilPaymentsX96` and `shortReserveUtilPaymentsX96`.
    pub reserve_util_payments: PerSide<Earnings>,
    /// `fundingCorrectionX128`.
    pub funding_correction: FundingCorrection,
}

impl From<v1_abi::Cumulatives> for V1Cumulatives {
    fn from(c: v1_abi::Cumulatives) -> Self {
        Self {
            funding: Funding::from_x96(c.fundingX96),
            funding_div_sqrt_p: FundingPerSqrtPriceX192::from_x192(c.fundingDivSqrtPX192),
            lp_fee_growth: FeeGrowth::from_x128(c.lpFeeGrowthGlobalX128),
            util_payments: PerSide::new(
                Earnings::from_x96(c.longUtilPaymentsX96),
                Earnings::from_x96(c.shortUtilPaymentsX96),
            ),
            reserve_util_payments: PerSide::new(
                Earnings::from_x96(c.longReserveUtilPaymentsX96),
                Earnings::from_x96(c.shortReserveUtilPaymentsX96),
            ),
            funding_correction: FundingCorrection::from_x128(c.fundingCorrectionX128),
        }
    }
}

/// A decoded market event, every quantity carrying its unit as a type.
///
/// Each event belongs to a single `Perp` market: its own contract's and its
/// withdrawal controller's are [`Self::V1`]; the rest come from its beacon
/// and from the PoolManager for its pool.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
// Nearly every event is the large variant, so a box would cost an
// allocation per event to shrink the rare ones.
#[allow(clippy::large_enum_variant)]
pub enum MarketEvent {
    /// An event of the market's `Perp` or of its `WithdrawalController`.
    V1(V1Event),

    // ── Oracle ───────────────────────────────────────────────────────
    /// Index price updated (from the Beacon contract).
    IndexUpdated { index: Price },

    // ── Pool (Uniswap V4 PoolManager) ────────────────────────────────
    /// The pool created, at its first exact price and tick. Emitted by the
    /// PoolManager, in the factory's creation transaction.
    PoolInitialized {
        pool_id: B256,
        sqrt_price: SqrtPrice,
        tick: i32,
    },
    /// A swap through the pool, with its exact price, active liquidity and
    /// tick after it: the state a later liquidity change's amounts are
    /// computed at. Emitted by the PoolManager; for a perp's own swap
    /// `sender` is the Perp, whose taker event carries the amounts.
    PoolSwapped {
        pool_id: B256,
        sender: Address,
        sqrt_price: SqrtPrice,
        liquidity: LUnits,
        tick: i32,
    },
    /// Liquidity added to (`liquidity_delta > 0`) or removed from a pool's
    /// tick range. Emitted by the PoolManager, not the Perp: it reaches a
    /// consumer only through a subscription to the PoolManager address.
    /// For a perp pool `sender` is the Perp and `salt` is the position id.
    ModifyLiquidity {
        pool_id: B256,
        sender: Address,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: LDelta,
        salt: B256,
    },
}

/// The six modules a market delegates to; what a [`V1Event::ModuleSet`]
/// names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModuleKind {
    /// The index source.
    Beacon,
    /// Swap, insurance, creator and utilization fee rates.
    Fees,
    /// The funding rate rule.
    Funding,
    /// Initial, liquidation and backstop margin ratios, per kind.
    MarginRatios,
    /// The price band a swap may move the pool within.
    PriceImpact,
    /// The fair price the contract marks at.
    Pricing,
}

/// Decode a raw Alloy [`Log`] into a [`MarketEvent`] by its topic.
///
/// `Ok(None)` is a log this vocabulary does not cover: another contract's
/// event. There is nothing wrong with it and a caller skips it. The
/// emitter is not checked: a scan that knows a market's addresses decodes
/// through [`TapeAddresses::decode`](crate::history::TapeAddresses::decode),
/// which also reports a topic the market's own contract emits and this
/// vocabulary lacks. Nor is its build: every log is read as `v1.0.0`'s,
/// and an earlier build's event under the same topic decodes without an
/// error and in the wrong scale (its `TickInitialized` carries an X96
/// word where `v1.0.0`'s carries an X192), so a log of a market this crate
/// does not serve is not for this decoder.
///
/// # Errors
///
/// [`ValidationError::DecodeFailed`] when the topic *is* one of ours and
/// the log still will not decode: the binding disagrees with the shape on
/// chain, or a value is too wide to hold. That is a gap in what a caller
/// can see, so it is an error rather than another `None`.
pub fn decode_log(log: &Log) -> Result<Option<MarketEvent>, ValidationError> {
    if let Some(event) = decode_v1_perp_log(log)? {
        return Ok(Some(MarketEvent::V1(event)));
    }
    if let Some(event) = decode_v1_controller_log(log)? {
        return Ok(Some(MarketEvent::V1(event)));
    }
    decode_shared_log(log)
}

/// [`decode_log`] for the logs that are no market's own: the beacon's
/// print and the PoolManager's three. A perp's or a controller's event is
/// `Ok(None)` here, so a log from neither is never read as theirs.
pub(crate) fn decode_shared_log(log: &Log) -> Result<Option<MarketEvent>, ValidationError> {
    let Some(topic0) = log.topic0().copied() else {
        return Ok(None);
    };
    let event = if topic0 == v1_abi::IBeacon::IndexUpdated::SIGNATURE_HASH {
        let d = decode_raw::<v1_abi::IBeacon::IndexUpdated>(log)?;
        MarketEvent::IndexUpdated {
            index: Price::from_x96(d.index),
        }
    } else if topic0 == IPoolManagerState::Initialize::SIGNATURE_HASH {
        let d = decode_raw::<IPoolManagerState::Initialize>(log)?;
        MarketEvent::PoolInitialized {
            pool_id: d.id,
            sqrt_price: SqrtPrice::from_x96(U256::from(d.sqrtPriceX96)),
            tick: d.tick.as_i32(),
        }
    } else if topic0 == IPoolManagerState::Swap::SIGNATURE_HASH {
        let d = decode_raw::<IPoolManagerState::Swap>(log)?;
        MarketEvent::PoolSwapped {
            pool_id: d.id,
            sender: d.sender,
            sqrt_price: SqrtPrice::from_x96(U256::from(d.sqrtPriceX96)),
            liquidity: LUnits::new(d.liquidity),
            tick: d.tick.as_i32(),
        }
    } else if topic0 == IPoolManagerState::ModifyLiquidity::SIGNATURE_HASH {
        let d = decode_raw::<IPoolManagerState::ModifyLiquidity>(log)?;
        MarketEvent::ModifyLiquidity {
            pool_id: d.id,
            sender: d.sender,
            tick_lower: d.tickLower.as_i32(),
            tick_upper: d.tickUpper.as_i32(),
            liquidity_delta: LDelta::new(narrow_i128(
                d.liquidityDelta.to_string(),
                d.liquidityDelta.try_into(),
                "liquidity delta",
            )?),
            salt: d.salt,
        }
    } else {
        return Ok(None);
    };
    Ok(Some(event))
}

/// Decode a typed event from a raw log's topics + data.
///
/// The topic already said which event this is, so a failure here is a log
/// whose shape disagrees with the binding, or a value we cannot hold, and
/// the error names the signature it was read as.
pub(crate) fn decode_raw<E: SolEvent>(log: &Log) -> Result<E, ValidationError> {
    let event = E::decode_raw_log(
        log.inner.data.topics().iter().copied(),
        log.inner.data.data.as_ref(),
    )
    .map_err(|e| ValidationError::DecodeFailed {
        context: format!("{}: {e}", E::SIGNATURE),
    })?;
    check_log_encoding(log, &event.encode_log_data(), E::SIGNATURE)?;
    Ok(event)
}

fn check_log_encoding(log: &Log, encoded: &LogData, event: &str) -> Result<(), ValidationError> {
    if log.inner.data != *encoded {
        return Err(ValidationError::DecodeFailed {
            context: format!("{event}: topics or data do not match the ABI encoding"),
        });
    }
    Ok(())
}

/// A signed USDC word, narrowed to the width the SDK holds a delta in.
fn i256_usdc(v: I256, what: &str) -> Result<UsdcDelta, ValidationError> {
    Ok(UsdcDelta::new(narrow_i128(
        v.to_string(),
        v.try_into(),
        what,
    )?))
}

/// An unsigned USDC word, narrowed to the width the contracts store it in.
fn u256_usdc(v: U256, what: &str) -> Result<UsdcAtoms, ValidationError> {
    Ok(UsdcAtoms::new(narrow_u128(
        v.to_string(),
        v.try_into(),
        what,
    )?))
}

/// A contract word narrowed to the width the SDK holds an amount in, naming
/// the field when it does not fit: a value this wide is a log the decoder
/// recognised and cannot represent, which is an error rather than a gap.
fn narrow_i128<E>(
    shown: String,
    narrowed: Result<i128, E>,
    what: &str,
) -> Result<i128, ValidationError> {
    narrowed.map_err(|_| ValidationError::DecodeFailed {
        context: format!("{what} {shown} exceeds i128"),
    })
}

/// The unsigned twin of [`narrow_i128`].
fn narrow_u128<E>(
    shown: String,
    narrowed: Result<u128, E>,
    what: &str,
) -> Result<u128, ValidationError> {
    narrowed.map_err(|_| ValidationError::DecodeFailed {
        context: format!("{what} {shown} exceeds u128"),
    })
}

/// An RPC log carrying `event`, emitted by `address`, as a receipt returns
/// it: the shape the decoders take, for tests.
#[cfg(test)]
pub(crate) fn rpc_log<E: SolEvent>(event: &E, address: Address) -> Log {
    Log {
        inner: alloy::primitives::Log {
            address,
            data: event.encode_log_data(),
        },
        block_hash: None,
        block_number: None,
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: None,
        removed: false,
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::Signed;

    use super::*;
    use crate::contracts::v1::{IBeacon, Perp, WithdrawalController};

    const EMITTER: Address = Address::repeat_byte(0x11);

    /// One topic, one meaning: no event of the market, its controller, its
    /// beacon or the pool shares a topic with another's, so the topic alone
    /// says which it is.
    #[test]
    fn no_two_sources_share_a_topic() {
        let perp = Perp::PerpEvents::SELECTORS;
        let controller = WithdrawalController::WithdrawalControllerEvents::SELECTORS;
        let others = [
            IBeacon::IndexUpdated::SIGNATURE_HASH,
            IPoolManagerState::Initialize::SIGNATURE_HASH,
            IPoolManagerState::Swap::SIGNATURE_HASH,
            IPoolManagerState::ModifyLiquidity::SIGNATURE_HASH,
        ];
        for topic in others {
            assert!(!perp.contains(&topic.0) && !controller.contains(&topic.0));
        }
        assert!(controller.iter().all(|topic| !perp.contains(topic)));
    }

    /// Each source decodes by its topic, and another contract's log is
    /// `None`.
    #[test]
    fn a_log_decodes_by_its_topic() {
        let tick = Perp::TickDeleted {
            tick: Signed::<24, 1>::try_from(-60).unwrap(),
        };
        assert_eq!(
            decode_log(&rpc_log(&tick, EMITTER)).unwrap(),
            Some(MarketEvent::V1(V1Event::TickDeleted { tick: -60 }))
        );
        let paused = WithdrawalController::ReleasesPaused {};
        assert_eq!(
            decode_log(&rpc_log(&paused, EMITTER)).unwrap(),
            Some(MarketEvent::V1(V1Event::ReleasesPaused))
        );
        let print = IBeacon::IndexUpdated {
            index: U256::from(7u8) << 96,
        };
        assert_eq!(
            decode_log(&rpc_log(&print, EMITTER)).unwrap(),
            Some(MarketEvent::IndexUpdated {
                index: Price::from_x96(U256::from(7u8) << 96)
            })
        );
        let foreign = crate::contracts::IERC20::Approval {
            owner: EMITTER,
            spender: EMITTER,
            value: U256::ZERO,
        };
        assert_eq!(decode_log(&rpc_log(&foreign, EMITTER)).unwrap(), None);
    }

    /// A liquidity change wider than `i128` is a log of this vocabulary
    /// that cannot be held: an error naming the field, not `None`.
    #[test]
    fn a_value_too_wide_is_an_error_not_a_skip() {
        let change = IPoolManagerState::ModifyLiquidity {
            id: B256::repeat_byte(0x77),
            sender: EMITTER,
            tickLower: Signed::<24, 1>::try_from(-60).unwrap(),
            tickUpper: Signed::<24, 1>::try_from(60).unwrap(),
            liquidityDelta: I256::MAX,
            salt: B256::ZERO,
        };
        let err = decode_log(&rpc_log(&change, EMITTER)).unwrap_err();
        assert!(
            matches!(&err, ValidationError::DecodeFailed { context } if context.contains("liquidity delta")),
            "{err}"
        );
    }
}
