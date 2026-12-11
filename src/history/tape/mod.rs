//! The market-event tape: a perp's event history, replayed through the
//! same decoder the live feed uses.
//!
//! A [`TapeEvent`] is a [`MarketEvent`] with its chain position, so a
//! stored tape row and a live feed event carry the same vocabulary — the
//! only difference is which transport delivered the log. A market's own
//! contracts emit nothing outside the vocabulary.
//!
//! [`market_events`] covers what the perp itself emits. That includes who
//! owns each position: a position has one recorded owner, stated by
//! [`V1Event::PositionOwnerUpdated`](crate::events::V1Event::PositionOwnerUpdated)
//! at its open, its close and a backstop, so who held a position at
//! a given block is a fold of the tape: [`OwnershipLog`]. A market's state
//! has more sources, at other addresses: its index,
//! [`MarketEvent::IndexUpdated`] from the beacon; its liquidity,
//! [`MarketEvent::ModifyLiquidity`] from the PoolManager, which logs every
//! perp pool's liquidity change under the pool's id; and its
//! payouts, from the withdrawal controller. [`market_tape`] reads them all
//! in one chain order, so a fold that rebuilds the market from its events
//! has everything the chain said about it; [`market_events`] stays the
//! one-address scan.
//!
//! Chain order has two sources: within one response, every production
//! client returns `eth_getLogs` results by block then log index; across
//! responses, the scan reads its windows in range order. Folds that
//! depend on it say so — [`OwnershipLog::fold`] debug-asserts each
//! position's owner updates arrive strictly increasing.

mod custody;
mod lenses;
mod read;
mod view;

use std::borrow::Borrow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;
use std::result::Result as StdResult;
use std::slice;

use alloy::primitives::{Address, B256};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEvent;
use serde::{Deserialize, Serialize};

use crate::contracts::v1::{IBeacon, Perp};
use crate::errors::ValidationError;
use crate::events::{
    MarketEvent, decode_raw, decode_shared_log, decode_v1_controller_log, decode_v1_perp_log,
};

use super::fold::{Arrival, Sample};

pub use self::custody::{OwnershipLog, Positioned, Wallets};
pub use self::lenses::{Swap, SwapAction};
pub use self::read::{latest_market_events, market_events, market_tape};

pub(in crate::history) use self::read::{
    check_perp, latest_market_events_with, market_events_with, market_logs_with, market_tape_with,
    markets_tape_with, stamp_timestamps,
};

/// A position in the chain's total order: a block, then a log's index
/// within it.
///
/// Two events in the same block still compare, which is what a join
/// across series (a fill against the index print before it, a trade
/// against the backstop that handed the position over) needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ChainPoint {
    /// Block the log landed in.
    pub block: u64,
    /// Position of the log within its block.
    pub log_index: u64,
}

impl ChainPoint {
    const FIRST: Self = Self {
        block: 0,
        log_index: 0,
    };

    pub(crate) fn from_log(log: &Log) -> StdResult<Self, ValidationError> {
        log.block_number
            .zip(log.log_index)
            .map(|(block, log_index)| Self { block, log_index })
            .ok_or_else(|| ValidationError::DecodeFailed {
                context: format!("event from {} has no mined position", log.address()),
            })
    }
}

/// Which beacon served the market at each chain point. Ordered by the
/// market's initialization and `SetBeacon` logs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    from = "Vec<(ChainPoint, Address)>",
    into = "Vec<(ChainPoint, Address)>"
)]
pub struct BeaconHistory(BTreeMap<ChainPoint, Address>);

impl From<Vec<(ChainPoint, Address)>> for BeaconHistory {
    fn from(entries: Vec<(ChainPoint, Address)>) -> Self {
        Self(entries.into_iter().collect())
    }
}

impl From<BeaconHistory> for Vec<(ChainPoint, Address)> {
    fn from(history: BeaconHistory) -> Self {
        history.0.into_iter().collect()
    }
}

impl BeaconHistory {
    /// The beacon configured at `point`, if the history reaches that far.
    pub fn at(&self, point: ChainPoint) -> Option<Address> {
        self.0
            .range(..=point)
            .next_back()
            .map(|(_, beacon)| *beacon)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One market event with its chain position.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TapeEvent {
    /// Address that emitted the log. Claim IDs are local to this controller.
    pub emitter: Address,
    /// Block the event landed in.
    pub block_number: u64,
    /// Hash of that block, so a state rebuilt from the tape carries the
    /// same block identity a pinned read does.
    pub block_hash: B256,
    /// Position of the event's log in its block.
    pub log_index: u64,
    /// Unix timestamp of the block.
    pub timestamp: u64,
    /// Transaction that emitted the event.
    pub tx_hash: B256,
    /// The decoded event, as the live feed would have streamed it.
    pub event: MarketEvent,
}

impl TapeEvent {
    /// Where this event sits in the chain's total order.
    pub fn point(&self) -> ChainPoint {
        ChainPoint {
            block: self.block_number,
            log_index: self.log_index,
        }
    }

    /// `value` as a sample at this event's point and time.
    pub fn sample<T>(&self, value: T) -> Sample<T> {
        Sample {
            point: self.point(),
            timestamp: self.timestamp,
            value,
        }
    }

    /// `mark` as an arrival at this event's point, time and transaction.
    pub fn arrival<M>(&self, mark: M) -> Arrival<M> {
        Arrival {
            point: self.point(),
            timestamp: self.timestamp,
            tx: self.tx_hash,
            mark,
        }
    }

    /// `event`, decoded from `log`, stamped with the log's mined position
    /// and `timestamp`: the one constructor both tenses use, so a feed's
    /// event and a scan's are the same row.
    ///
    /// # Errors
    ///
    /// [`ValidationError::DecodeFailed`] for a log without a mined
    /// position — a pending log, which neither tense should hand here.
    pub(crate) fn stamped(
        log: &Log,
        event: MarketEvent,
        timestamp: u64,
    ) -> StdResult<Self, ValidationError> {
        let position = log
            .block_number
            .zip(log.block_hash)
            .zip(log.log_index)
            .zip(log.transaction_hash);
        let (((block_number, block_hash), log_index), tx_hash) =
            position.ok_or_else(|| ValidationError::DecodeFailed {
                context: format!(
                    "market event log from {} in tx {:?} has no mined position",
                    log.address(),
                    log.transaction_hash
                ),
            })?;
        Ok(Self {
            emitter: log.address(),
            block_number,
            block_hash,
            log_index,
            timestamp,
            tx_hash,
            event,
        })
    }
}

/// The addresses a market's tape is read from.
///
/// A market's events come from its own contract; its payouts from its
/// withdrawal controller; its index from the beacon it is configured with;
/// its liquidity from the shared PoolManager, which logs every pool's
/// liquidity under the pool's id. The client knows them all
/// ([`MarketReader::tape_addresses`](crate::MarketReader::tape_addresses));
/// the handle only needs to be told.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TapeAddresses {
    /// The market.
    pub perp: Address,
    /// The beacon the market reads its index from.
    pub beacon: Address,
    /// Initialization and changes to the beacon in chain order. An empty
    /// history treats `beacon` as the source for the whole range.
    #[serde(default, skip_serializing_if = "BeaconHistory::is_empty")]
    pub beacon_history: BeaconHistory,
    /// The chain's PoolManager.
    pub pool_manager: Address,
    /// The market's pool, as the PoolManager keys it.
    pub pool_id: B256,
    /// The market's withdrawal controller, which emits whether each payout
    /// was paid or escrowed. `None` for a market that routes payouts
    /// straight to their recipient.
    pub withdrawal_controller: Option<Address>,
    /// Earliest chain point where each controller became a source for this market.
    /// A controller remains a source for outstanding claims after rotation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub controller_starts: BTreeMap<Address, ChainPoint>,
    /// Chain point of the latest rotation applied to `withdrawal_controller`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_controller_rotation: Option<ChainPoint>,
    /// Last block through which beacon and controller configuration has been resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_block: Option<u64>,
}

impl TapeAddresses {
    pub(crate) const ROTATION_TOPICS: [B256; 2] = [
        Perp::SetBeacon::SIGNATURE_HASH,
        Perp::SetWithdrawalController::SIGNATURE_HASH,
    ];

    /// The contracts whose every log is this market's: its perp, its
    /// beacon and its controller. What a filter by address names.
    pub fn emitters(&self) -> impl Iterator<Item = Address> {
        let mut beacons: BTreeSet<_> = self.beacon_history.0.values().copied().collect();
        beacons.insert(self.beacon);
        [self.perp]
            .into_iter()
            .chain(beacons)
            .chain(
                self.withdrawal_controller
                    .filter(|address| !self.controller_starts.contains_key(address)),
            )
            .chain(self.controller_starts.keys().copied())
    }

    /// Advance [`Self::controller_block`] to `block` once a scan has
    /// followed every rotation through it. An inventory that was never
    /// resolved stays so: its configuration before the scan is not known.
    pub(crate) fn resolved_through(&mut self, block: u64) {
        if let Some(resolved) = &mut self.controller_block {
            *resolved = (*resolved).max(block);
        }
    }

    /// Record the initial beacon before applying any rotations.
    pub(crate) fn set_initial_beacon(&mut self, point: ChainPoint, beacon: Address) {
        self.beacon_history.0.insert(point, beacon);
        self.beacon = beacon;
    }

    /// Track a beacon or controller change. Returns a newly required emitter.
    pub(crate) fn follow_rotation(
        &mut self,
        log: &Log,
    ) -> StdResult<Option<Address>, ValidationError> {
        if log.address() != self.perp {
            return Ok(None);
        }
        if log.topic0() == Some(&Perp::SetBeacon::SIGNATURE_HASH) {
            let beacon = decode_raw::<Perp::SetBeacon>(log)?.beacon;
            let point = ChainPoint::from_log(log)?;
            let known =
                self.beacon == beacon || self.beacon_history.0.values().any(|b| *b == beacon);
            if self.beacon_history.is_empty() {
                self.set_initial_beacon(ChainPoint::FIRST, self.beacon);
            }
            self.beacon_history.0.insert(point, beacon);
            self.beacon = *self
                .beacon_history
                .0
                .last_key_value()
                .expect("just inserted")
                .1;
            return Ok((!known).then_some(beacon));
        }
        if log.topic0() != Some(&Perp::SetWithdrawalController::SIGNATURE_HASH) {
            return Ok(None);
        }
        let controller = decode_raw::<Perp::SetWithdrawalController>(log)?.controller;
        let point = ChainPoint::from_log(log)?;
        // A caller-supplied controller without a start covers the whole tape.
        if let Some(active) = self.withdrawal_controller {
            self.controller_starts
                .entry(active)
                .or_insert(ChainPoint::FIRST);
        }
        if self
            .controller_block
            .is_none_or(|block| point.block > block)
            && self
                .last_controller_rotation
                .is_none_or(|last| point > last)
        {
            self.last_controller_rotation = Some(point);
            self.withdrawal_controller = (!controller.is_zero()).then_some(controller);
        }
        if controller.is_zero() {
            return Ok(None);
        }
        match self.controller_starts.entry(controller) {
            Entry::Vacant(entry) => {
                entry.insert(point);
                Ok(Some(controller))
            }
            Entry::Occupied(mut entry) => {
                *entry.get_mut() = point.min(*entry.get());
                Ok(None)
            }
        }
    }

    /// Whether `log` is one this market's tape reads: from its perp, its
    /// beacon or its controller, or the PoolManager's for its pool.
    pub fn reads(&self, log: &Log) -> bool {
        let from = log.address();
        from == self.perp
            || self.is_beacon_at(log)
            || self.controller_starts.get(&from).map_or_else(
                || Some(from) == self.withdrawal_controller,
                |start| {
                    log.block_number
                        .zip(log.log_index)
                        .is_none_or(|(block, log_index)| ChainPoint { block, log_index } >= *start)
                },
            )
            || (from == self.pool_manager && log.topics().get(1) == Some(&self.pool_id))
    }

    fn is_beacon_at(&self, log: &Log) -> bool {
        if self.beacon_history.is_empty() {
            return log.address() == self.beacon;
        }
        ChainPoint::from_log(log)
            .ok()
            .and_then(|point| self.beacon_history.at(point))
            == Some(log.address())
    }

    /// Decode `log` as this market's: the one decoder the tape, the feed
    /// and a recording share. Every log decodes by who emitted it: the
    /// perp's and the controller's as theirs, the beacon's only as its
    /// print, the PoolManager's only as the pool's events.
    ///
    /// `Ok(None)` skips logs outside this market or vocabulary.
    ///
    /// # Errors
    ///
    /// [`ValidationError::DecodeFailed`] for a log of the vocabulary that
    /// will not decode, and for a topic the market's perp or controller
    /// emitted that this vocabulary lacks: an implementation other than
    /// the one the crate binds. Either is a gap in the market's record.
    pub fn decode(&self, log: &Log) -> StdResult<Option<MarketEvent>, ValidationError> {
        if !self.reads(log) {
            return Ok(None);
        }
        let from = log.address();
        let from_beacon = self.is_beacon_at(log);
        if from == self.perp || (!from_beacon && from != self.pool_manager) {
            return decode_as(self.perp, Some(from), log);
        }
        // The topic picks the decoder before any data is read: the other
        // emitter's topic is not this one's event, and not a gap.
        let print = log.topic0() == Some(&IBeacon::IndexUpdated::SIGNATURE_HASH);
        if print != from_beacon {
            return Ok(None);
        }
        decode_shared_log(log)
    }
}

/// [`TapeAddresses::decode`] for a market known by its perp and its
/// controller.
pub(in crate::history) fn decode_as(
    perp: Address,
    withdrawal_controller: Option<Address>,
    log: &Log,
) -> StdResult<Option<MarketEvent>, ValidationError> {
    let from = log.address();
    let event = if from == perp {
        decode_v1_perp_log(log)?
    } else if Some(from) == withdrawal_controller {
        decode_v1_controller_log(log)?
    } else {
        return decode_shared_log(log);
    };
    match event {
        Some(event) => Ok(Some(MarketEvent::V1(event))),
        None => Err(ValidationError::DecodeFailed {
            context: format!(
                "{from} emitted topic {:?}, which this vocabulary lacks",
                log.topic0()
            ),
        }),
    }
}

/// Whether a tape read includes the PoolManager's logs for each market's
/// pool. A reader that never folds the pool (no positions, no pool price)
/// skips them; they are the densest logs a market has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolLogs {
    /// Read the pool's `Initialize`, `Swap` and `ModifyLiquidity` logs.
    Include,
    /// Read only the perp's and the beacon's logs.
    Skip,
}

/// A market's record: every event in chain order, no two at one point,
/// one hash and one timestamp per block, and timestamps that never
/// decrease. Every fold and every reading rests on that; the type owns
/// it, checked once when the rows arrive, so nothing downstream assumes
/// it.
///
/// Derefs to [`TapeSlice`], a run of rows that answers every question the
/// whole does, so a segment of a tape is a tape by type.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tape(Vec<TapeEvent>);

impl Tape {
    /// `rows`, if they are a tape.
    ///
    /// # Errors
    ///
    /// [`ValidationError::InvalidTape`] at the first row that does not
    /// follow the one before it.
    pub fn new(rows: Vec<TapeEvent>) -> StdResult<Self, ValidationError> {
        for pair in rows.windows(2) {
            follows(&pair[0], &pair[1])?;
        }
        Ok(Self(rows))
    }

    /// Append `row` if it follows the last; `false`, and no change, if it
    /// does not, as `Sequenced` refuses an event.
    pub fn push(&mut self, row: TapeEvent) -> bool {
        if let Some(last) = self.0.last()
            && follows(last, &row).is_err()
        {
            return false;
        }
        self.0.push(row);
        true
    }

    /// Append `later`, the tape of the segment after this one.
    ///
    /// # Errors
    ///
    /// [`ValidationError::InvalidTape`] at `later`'s first row, if it does
    /// not follow this tape's last; nothing is appended.
    pub fn append(&mut self, later: Tape) -> StdResult<(), ValidationError> {
        if let (Some(last), Some(first)) = (self.0.last(), later.0.first()) {
            follows(last, first)?;
        }
        self.0.extend(later.0);
        Ok(())
    }

    /// The rows, in chain order.
    pub fn into_vec(self) -> Vec<TapeEvent> {
        self.0
    }
}

/// Rows in any order, with repeats: sorted into chain order, exact repeats
/// dropped, then checked as [`Tape::new`] checks, so two different rows at
/// one point are refused rather than one of them chosen. The collect for
/// rows gathered from several scans or a feed replayed twice.
impl FromIterator<TapeEvent> for StdResult<Tape, ValidationError> {
    fn from_iter<I: IntoIterator<Item = TapeEvent>>(rows: I) -> Self {
        let mut rows: Vec<TapeEvent> = rows.into_iter().collect();
        rows.sort_by_key(TapeEvent::point);
        rows.dedup();
        Tape::new(rows)
    }
}

/// Whether `row` may follow `before` in a tape.
fn follows(before: &TapeEvent, row: &TapeEvent) -> StdResult<(), ValidationError> {
    let same_block = row.block_number == before.block_number;
    let reason = if row.point() == before.point() {
        Some("a second row at its point")
    } else if row.point() < before.point() {
        Some("not after the row before it")
    } else if same_block && row.block_hash != before.block_hash {
        Some("a second hash for its block")
    } else if same_block && row.timestamp != before.timestamp {
        Some("a second timestamp for its block")
    } else if row.timestamp < before.timestamp {
        Some("a timestamp before the block before it")
    } else {
        None
    };
    match reason {
        Some(reason) => Err(ValidationError::InvalidTape {
            block: row.block_number,
            log_index: row.log_index,
            reason,
        }),
        None => Ok(()),
    }
}

impl Deref for Tape {
    type Target = TapeSlice;

    fn deref(&self) -> &TapeSlice {
        TapeSlice::from_rows(&self.0)
    }
}

impl AsRef<TapeSlice> for Tape {
    fn as_ref(&self) -> &TapeSlice {
        self
    }
}

impl AsRef<[TapeEvent]> for Tape {
    fn as_ref(&self) -> &[TapeEvent] {
        &self.0
    }
}

impl Borrow<TapeSlice> for Tape {
    fn borrow(&self) -> &TapeSlice {
        self
    }
}

impl IntoIterator for Tape {
    type Item = TapeEvent;
    type IntoIter = std::vec::IntoIter<TapeEvent>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Tape {
    type Item = &'a TapeEvent;
    type IntoIter = slice::Iter<'a, TapeEvent>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// A run of a tape's rows, borrowed: in chain order, as the [`Tape`] they
/// were cut from. What a fold takes, and what a segment is.
#[derive(Debug, PartialEq)]
#[repr(transparent)]
pub struct TapeSlice([TapeEvent]);

impl TapeSlice {
    /// `rows` as a slice of a tape; private, since only rows cut from a
    /// tape are known to be one.
    fn from_rows(rows: &[TapeEvent]) -> &Self {
        // SAFETY: `TapeSlice` is `repr(transparent)` over `[TapeEvent]`,
        // so the two have one layout and one metadata; the cast changes
        // the type and nothing else, as `Path` is made from `OsStr`.
        unsafe { &*(rows as *const [TapeEvent] as *const TapeSlice) }
    }

    /// The rows, as a plain slice.
    pub fn as_rows(&self) -> &[TapeEvent] {
        &self.0
    }
}

impl Deref for TapeSlice {
    type Target = [TapeEvent];

    fn deref(&self) -> &[TapeEvent] {
        &self.0
    }
}

impl<'a> IntoIterator for &'a TapeSlice {
    type Item = &'a TapeEvent;
    type IntoIter = slice::Iter<'a, TapeEvent>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl ToOwned for TapeSlice {
    type Owned = Tape;

    fn to_owned(&self) -> Tape {
        Tape(self.0.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::U256;

    use super::*;
    use crate::history::test_support::tape::{price, row};

    fn print(block: u64, index: u64) -> TapeEvent {
        row(block, index, MarketEvent::IndexUpdated { index: price(1) })
    }

    fn refused(rows: Vec<TapeEvent>) -> (u64, u64, &'static str) {
        match Tape::new(rows) {
            Err(ValidationError::InvalidTape {
                block,
                log_index,
                reason,
            }) => (block, log_index, reason),
            other => panic!("accepted or refused for another reason: {other:?}"),
        }
    }

    #[test]
    fn rows_in_chain_order_are_a_tape_and_read_as_their_rows() {
        let rows = vec![print(1, 0), print(1, 1), print(3, 0)];
        let tape = Tape::new(rows.clone()).unwrap();
        assert_eq!(tape.len(), 3);
        assert_eq!(tape[2].block_number, 3);
        assert_eq!(tape.iter().count(), 3);
        assert_eq!((&tape).into_iter().count(), 3);
        assert_eq!(tape.as_rows(), &rows[..]);
        assert_eq!(tape[..2].len(), 2, "a slice of the rows is a plain slice");
        assert_eq!(tape.clone().into_vec(), rows);
        assert!(Tape::new(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn a_row_that_does_not_follow_the_one_before_is_refused_by_name() {
        assert_eq!(
            refused(vec![print(2, 0), print(1, 0)]),
            (1, 0, "not after the row before it")
        );
        assert_eq!(
            refused(vec![print(1, 1), print(1, 1)]),
            (1, 1, "a second row at its point")
        );
        let mut other_hash = print(1, 1);
        other_hash.block_hash = B256::repeat_byte(0xEE);
        assert_eq!(
            refused(vec![print(1, 0), other_hash]),
            (1, 1, "a second hash for its block")
        );
        let mut other_time = print(1, 1);
        other_time.timestamp += 1;
        assert_eq!(
            refused(vec![print(1, 0), other_time]),
            (1, 1, "a second timestamp for its block")
        );
        let mut earlier = print(2, 0);
        earlier.timestamp = 0;
        assert_eq!(
            refused(vec![print(1, 0), earlier]),
            (2, 0, "a timestamp before the block before it")
        );
    }

    #[test]
    fn a_tape_grows_only_forward_and_joins_only_what_follows() {
        let mut tape = Tape::new(vec![print(1, 0)]).unwrap();
        assert!(tape.push(print(1, 1)));
        assert!(!tape.push(print(1, 1)), "the same point is refused");
        assert!(!tape.push(print(0, 5)), "an earlier point is refused");
        assert_eq!(tape.len(), 2);

        let later = Tape::new(vec![print(3, 0), print(4, 0)]).unwrap();
        tape.append(later).unwrap();
        assert_eq!(tape.len(), 4);
        let before = Tape::new(vec![print(2, 0)]).unwrap();
        assert!(matches!(
            tape.append(before),
            Err(ValidationError::InvalidTape { block: 2, .. })
        ));
        assert_eq!(tape.len(), 4, "nothing of a refused tape is appended");
        tape.append(Tape::default()).unwrap();
        assert!(Tape::default().append(tape.clone()).is_ok());
    }

    #[test]
    fn rows_in_any_order_collect_into_the_tape_they_came_from() {
        let rows = vec![print(1, 0), print(1, 1), print(3, 0), print(7, 0)];
        let tape = Tape::new(rows.clone()).unwrap();
        let shuffled = [rows[2], rows[0], rows[3], rows[1], rows[0], rows[2]];
        let collected: StdResult<Tape, ValidationError> = shuffled.into_iter().collect();
        assert_eq!(collected.unwrap(), tape, "sorted, the repeats dropped");

        // Two different rows at one point are a conflict, not a repeat.
        let mut other_event = print(3, 0);
        other_event.tx_hash = B256::repeat_byte(0x33);
        let collected: StdResult<Tape, ValidationError> =
            [print(3, 0), other_event].into_iter().collect();
        assert!(matches!(
            collected,
            Err(ValidationError::InvalidTape {
                block: 3,
                log_index: 0,
                reason: "a second row at its point",
            })
        ));

        let mut other_hash = print(3, 1);
        other_hash.block_hash = B256::repeat_byte(0xEE);
        let collected: StdResult<Tape, ValidationError> =
            [print(3, 0), other_hash].into_iter().collect();
        assert!(matches!(
            collected,
            Err(ValidationError::InvalidTape {
                block: 3,
                log_index: 1,
                ..
            })
        ));
        assert_eq!(U256::ZERO, U256::from(0u8));
    }
}
