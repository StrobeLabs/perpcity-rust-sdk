//! The readers: a market's tape from its addresses, through the chunked
//! scan and the live feed's decoder.

use std::collections::{BTreeMap, HashSet};
use std::result::Result as StdResult;

use alloy::primitives::{Address, B256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Log};
use alloy::sol_types::SolEvent;
use futures_util::TryStreamExt;

use crate::contracts::IPoolManagerState;
use crate::errors::{Result, ValidationError};
use crate::events::MarketEvent;
use crate::history::History;
use crate::history::scan::{
    SharedWidths, block_timestamps, check_block_range, scan_all, scan_newest,
};

use super::{PoolLogs, Tape, TapeAddresses, TapeEvent, decode_as};

/// Every market event `perp` emitted in blocks `from_block..=to_block`, in
/// chain order, decoded under the v1.0.0 ABI. The factory guard verifies the proxy's origin.
/// Proxy upgrades appear in the tape; decoding assumes the active implementation keeps this ABI.
/// Its payouts are its controller's to say, so they are on
/// [`market_tape`] and not here.
///
/// # Errors
///
/// [`ValidationError::InvalidConfig`] for a zero address or an unknown chain (use
/// [`History::with_deployments`] on a custom chain),
/// [`ContractError::UnknownBuild`](crate::ContractError::UnknownBuild) for a mismatched guard or registration,
/// [`ValidationError::InvalidBlockRange`] if `from_block > to_block`,
/// [`ContractError::BlockUnavailable`](crate::errors::ContractError::BlockUnavailable)
/// if an event's block header is missing when the provider omits log
/// timestamps, [`ValidationError::DecodeFailed`] for a recognized event
/// log missing its mined position, or an error from
/// [`get_logs_chunked`](crate::history::get_logs_chunked).
pub async fn market_events<P: Provider>(
    provider: &P,
    perp: Address,
    from_block: u64,
    to_block: u64,
) -> Result<Tape> {
    History::new(provider)
        .with_in_flight(1)
        .market_events(perp, from_block, Some(to_block))
        .await
}

/// [`market_events`] over a caller-held width search, with up to
/// `in_flight` window requests outstanding.
pub(in crate::history) async fn market_events_with<P: Provider>(
    provider: &P,
    perp: Address,
    from_block: u64,
    to_block: u64,
    widths: &SharedWidths,
    in_flight: usize,
) -> Result<Tape> {
    let filter = Filter::new().address(perp);
    let logs = scan_all(provider, &filter, from_block, to_block, widths, in_flight).await?;
    let decode = |log: &Log| decode_as(perp, None, log);
    tape_rows(
        provider,
        decode_known(logs, widths, &mut HashSet::new(), decode),
    )
    .await
}

/// Everything the chain said about a market in blocks
/// `from_block..=to_block`, in one chain order: the perp's own events, the
/// beacon's prints, its controller's events, and the
/// PoolManager's events for the market's pool: its creation, its swaps and
/// its liquidity changes.
///
/// One range walk serves them all. The perp, the beacon and the controller
/// share a filter by address; the PoolManager is every pool on the chain,
/// so its filter names the three pool events and the pool id they index
/// by. The two scans share the learned width, and the rows are merged on
/// chain point.
///
/// The scan keeps retired controllers' claims and uses the beacon configured
/// at each print's chain point. It follows the rotations it reads into
/// `addresses` and, when they carry a
/// [`controller_block`](TapeAddresses::controller_block), advances it to
/// `to_block`, so the next scan from `to_block + 1` reads no rotations
/// twice. A failed scan leaves `addresses` as it was.
///
/// This function keeps its own gap count, which it does not return: a
/// caller that needs to know whether the tape is short scans through
/// [`History::market_tape`](crate::history::History::market_tape) and
/// compares `History::stats().undecodable` before and after, on a handle
/// no concurrent scan shares.
///
/// # Errors
///
/// As [`market_events`]; a zero address in `addresses` is
/// [`ValidationError::InvalidConfig`].
pub async fn market_tape<P: Provider>(
    provider: &P,
    addresses: &mut TapeAddresses,
    from_block: u64,
    to_block: u64,
) -> Result<Tape> {
    market_tape_with(
        provider,
        addresses,
        from_block,
        to_block,
        &SharedWidths::new(),
        1,
    )
    .await
}

/// [`market_tape`] over a caller-held width search, with up to `in_flight`
/// window requests outstanding per scan.
pub(in crate::history) async fn market_tape_with<P: Provider>(
    provider: &P,
    addresses: &mut TapeAddresses,
    from_block: u64,
    to_block: u64,
    widths: &SharedWidths,
    in_flight: usize,
) -> Result<Tape> {
    let mut scanned = addresses.clone();
    let logs = market_logs_with(
        provider,
        &mut scanned,
        from_block,
        to_block,
        widths,
        in_flight,
    )
    .await?;
    let decode = |log: &Log| scanned.decode(log);
    let decoded = decode_known(logs, widths, &mut HashSet::new(), decode);
    let tape = tape_rows(provider, decoded).await?;
    *addresses = scanned;
    Ok(tape)
}

/// The raw logs a market's tape is decoded from, in chain order: the
/// perp's, the beacon's and the controller's by address, the PoolManager's
/// by its pool events and the pool id. As the node returned them: a tape stamps only
/// the logs it decodes, a recording stamps them all with
/// [`stamp_timestamps`]. `addresses` follows the rotations read and is
/// resolved through `to_block`.
pub(in crate::history) async fn market_logs_with<P: Provider>(
    provider: &P,
    addresses: &mut TapeAddresses,
    from_block: u64,
    to_block: u64,
    widths: &SharedWidths,
    in_flight: usize,
) -> Result<Vec<Log>> {
    check_block_range(from_block, to_block)?;
    validate_emitters(addresses)?;
    include_intervening_rotations(provider, addresses, from_block, widths, in_flight).await?;
    let market = Filter::new().address(addresses.emitters().collect::<Vec<_>>());
    let pool = pool_filter(addresses.pool_manager, vec![addresses.pool_id]);
    let (mut logs, pool_logs) = futures_util::try_join!(
        scan_all(provider, &market, from_block, to_block, widths, in_flight),
        scan_all(provider, &pool, from_block, to_block, widths, in_flight),
    )?;
    include_rotations(
        provider,
        std::slice::from_mut(addresses),
        &mut logs,
        from_block,
        to_block,
        widths,
        in_flight,
    )
    .await?;
    addresses.resolved_through(to_block);
    logs.extend(pool_logs);
    logs.retain(|log| addresses.reads(log));
    logs.sort_by_key(|log| (log.block_number, log.log_index));
    Ok(logs)
}

/// Catch the emitter inventory up to the start of the scan.
async fn include_intervening_rotations<P: Provider>(
    provider: &P,
    market: &mut TapeAddresses,
    from: u64,
    widths: &SharedWidths,
    in_flight: usize,
) -> Result<()> {
    if let Some(after) = market
        .controller_block
        .and_then(|block| block.checked_add(1))
        && after < from
    {
        let changes = Filter::new()
            .address(market.perp)
            .event_signature(TapeAddresses::ROTATION_TOPICS.to_vec());
        for log in scan_all(provider, &changes, after, from - 1, widths, in_flight).await? {
            market.follow_rotation(&log)?;
        }
    }
    Ok(())
}

/// Additional emitters discovered during the scan share one follow-up filter.
async fn include_rotations<P: Provider>(
    provider: &P,
    markets: &mut [TapeAddresses],
    logs: &mut Vec<Log>,
    from: u64,
    to: u64,
    widths: &SharedWidths,
    in_flight: usize,
) -> Result<()> {
    let scanned: HashSet<_> = markets.iter().flat_map(TapeAddresses::emitters).collect();
    let mut additional = HashSet::new();
    for log in logs.iter().filter(|log| {
        log.topic0()
            .is_some_and(|topic| TapeAddresses::ROTATION_TOPICS.contains(topic))
    }) {
        if let Some(market) = markets
            .iter_mut()
            .find(|market| market.perp == log.address())
            && let Some(emitter) = market.follow_rotation(log)?
            && !scanned.contains(&emitter)
        {
            additional.insert(emitter);
        }
    }
    if !additional.is_empty() {
        let filter = Filter::new().address(additional.into_iter().collect::<Vec<_>>());
        logs.extend(scan_all(provider, &filter, from, to, widths, in_flight).await?);
    }
    Ok(())
}

/// Give every log its block's timestamp, read from the header once per
/// block when the node omitted it, so the logs decode with no node later.
///
/// # Errors
///
/// [`ContractError::BlockUnavailable`](crate::errors::ContractError::BlockUnavailable)
/// for a header the node does not have.
pub(in crate::history) async fn stamp_timestamps<P: Provider>(
    provider: &P,
    logs: &mut [Log],
) -> Result<()> {
    let headers = block_timestamps(provider, logs.iter()).await?;
    for log in logs.iter_mut() {
        if log.block_timestamp.is_none()
            && let Some(number) = log.block_number
        {
            log.block_timestamp = headers.get(&number).copied();
        }
    }
    Ok(())
}

/// The newest `limit` market events `perp` emitted in blocks
/// `from_block..=to_block`, oldest first.
///
/// Reads backward from `to_block` and stops once it holds `limit`
/// decodable events (skipped logs do not count), so `from_block` is only
/// a floor.
///
/// # Errors
///
/// As [`market_events`].
pub async fn latest_market_events<P: Provider>(
    provider: &P,
    perp: Address,
    from_block: u64,
    to_block: u64,
    limit: usize,
) -> Result<Tape> {
    History::new(provider)
        .latest_market_events(perp, from_block, Some(to_block), limit)
        .await
}

/// [`latest_market_events`] over a caller-held width search.
pub(in crate::history) async fn latest_market_events_with<P: Provider>(
    provider: &P,
    perp: Address,
    from_block: u64,
    to_block: u64,
    limit: usize,
    widths: &SharedWidths,
) -> Result<Tape> {
    let filter = Filter::new().address(perp);
    let mut chunks = std::pin::pin!(scan_newest(provider, &filter, from_block, to_block, widths));
    let mut newest_first = Vec::new();
    let mut held = 0;
    while held < limit
        && let Some(chunk) = chunks.try_next().await?
    {
        let decode = |log: &Log| decode_as(perp, None, log);
        let decoded = decode_known(chunk, widths, &mut HashSet::new(), decode);
        held += decoded.len();
        newest_first.push(decoded);
    }
    let decoded: Vec<(Log, MarketEvent)> = newest_first.into_iter().rev().flatten().collect();
    let mut events = tape_rows(provider, decoded).await?.into_vec();
    let skip = events.len().saturating_sub(limit);
    Ok(Tape::new(events.split_off(skip))?)
}

pub(in crate::history) fn check_perp(perp: Address) -> StdResult<(), ValidationError> {
    if perp.is_zero() {
        return Err(ValidationError::InvalidConfig {
            reason: "perp address is zero".into(),
        });
    }
    Ok(())
}

/// The addresses whose every log is the market's: its perp, its beacon and
/// its controller, none of them zero, and no zero PoolManager beside them.
fn validate_emitters(addresses: &TapeAddresses) -> StdResult<(), ValidationError> {
    let TapeAddresses {
        perp,
        beacon,
        pool_manager,
        withdrawal_controller,
        ..
    } = addresses;
    for (address, what) in [
        (Some(*perp), "perp"),
        (Some(*beacon), "beacon"),
        (Some(*pool_manager), "pool manager"),
        (*withdrawal_controller, "withdrawal controller"),
    ] {
        if address.is_some_and(|address| address.is_zero()) {
            return Err(ValidationError::InvalidConfig {
                reason: format!("{what} address is zero"),
            });
        }
    }
    if addresses.controller_starts.contains_key(&Address::ZERO) {
        return Err(ValidationError::InvalidConfig {
            reason: "retired withdrawal controller address is zero".into(),
        });
    }
    Ok(())
}

/// The PoolManager's logs for the pools named, by event and pool id.
fn pool_filter(pool_manager: Address, pool_ids: Vec<B256>) -> Filter {
    Filter::new()
        .address(pool_manager)
        .event_signature(vec![
            IPoolManagerState::Initialize::SIGNATURE_HASH,
            IPoolManagerState::Swap::SIGNATURE_HASH,
            IPoolManagerState::ModifyLiquidity::SIGNATURE_HASH,
        ])
        .topic1(pool_ids)
}

/// [`History::markets_tape`](crate::history::History::markets_tape)'s read
/// over a caller-held width search, with up to `in_flight` window requests
/// outstanding per scan.
pub(in crate::history) async fn markets_tape_with<P: Provider>(
    provider: &P,
    inventories: &mut [TapeAddresses],
    from_block: u64,
    to_block: u64,
    pool: PoolLogs,
    widths: &SharedWidths,
    in_flight: usize,
) -> Result<BTreeMap<Address, Tape>> {
    let mut markets = inventories.to_vec();
    let Some(first) = markets.first() else {
        return Ok(BTreeMap::new());
    };
    let mut addresses = Vec::with_capacity(markets.len() * 3);
    for market in &markets {
        // The zero-address checks a single market's read makes.
        validate_emitters(market)?;
        if market.pool_manager != first.pool_manager {
            return Err(ValidationError::InvalidConfig {
                reason: format!(
                    "markets on pool managers {} and {}: one scan reads one",
                    first.pool_manager, market.pool_manager
                ),
            }
            .into());
        }
        if markets
            .iter()
            .filter(|other| other.perp == market.perp)
            .count()
            > 1
        {
            return Err(ValidationError::InvalidConfig {
                reason: format!("market {} named twice: each perp is one tape", market.perp),
            }
            .into());
        }
    }
    let manager = first.pool_manager;
    check_block_range(from_block, to_block)?;
    for market in &mut markets {
        include_intervening_rotations(provider, market, from_block, widths, in_flight).await?;
        addresses.extend(market.emitters());
    }
    addresses.sort_unstable();
    addresses.dedup();
    let mut logs = scan_all(
        provider,
        &Filter::new().address(addresses),
        from_block,
        to_block,
        widths,
        in_flight,
    )
    .await?;
    if pool == PoolLogs::Include {
        let ids = markets.iter().map(|market| market.pool_id).collect();
        let filter = pool_filter(manager, ids);
        logs.extend(scan_all(provider, &filter, from_block, to_block, widths, in_flight).await?);
    }
    include_rotations(
        provider,
        &mut markets,
        &mut logs,
        from_block,
        to_block,
        widths,
        in_flight,
    )
    .await?;
    for market in &mut markets {
        market.resolved_through(to_block);
    }
    logs.sort_by_key(|log| (log.block_number, log.log_index));
    let mut decoded: BTreeMap<Address, Vec<(Log, MarketEvent)>> = markets
        .iter()
        .map(|market| (market.perp, Vec::new()))
        .collect();
    let mut counted = HashSet::new();
    for market in &markets {
        let own: Vec<Log> = logs
            .iter()
            .filter(|log| market.reads(log))
            .cloned()
            .collect();
        let decode = |log: &Log| market.decode(log);
        decoded.insert(market.perp, decode_known(own, widths, &mut counted, decode));
    }
    let mut tapes = BTreeMap::new();
    for (perp, rows) in decoded {
        tapes.insert(perp, tape_rows(provider, rows).await?);
    }
    inventories.clone_from_slice(&markets);
    Ok(tapes)
}

/// Decodes with `decode` the logs this vocabulary recognizes, each kept
/// with its log.
///
/// A log of another vocabulary is skipped, which is what a filter on one
/// address returns plenty of. A log of *this* vocabulary that will not
/// decode is counted on the scan's
/// [`ScanStats::undecodable`](crate::history::ScanStats::undecodable) and skipped
/// too: the scan is not failed over it, because one such log should not cost
/// a scan of millions of blocks, but the count is how a caller learns the
/// tape has a gap rather than being told nothing at all. A log several
/// markets read (a shared beacon's) is counted once: `counted` holds the
/// logs this scan has counted, by block hash and log index; a log missing
/// either is counted each time it fails.
fn decode_known(
    logs: Vec<Log>,
    widths: &SharedWidths,
    counted: &mut HashSet<(B256, u64)>,
    decode: impl Fn(&Log) -> StdResult<Option<MarketEvent>, ValidationError>,
) -> Vec<(Log, MarketEvent)> {
    let mut undecodable = 0;
    let mut decoded = Vec::new();
    for log in logs {
        match decode(&log) {
            Ok(Some(event)) => decoded.push((log, event)),
            Ok(None) => {}
            Err(e) => {
                let first = match (log.block_hash, log.log_index) {
                    (Some(hash), Some(index)) => counted.insert((hash, index)),
                    _ => true,
                };
                if first {
                    undecodable += 1;
                }
                tracing::warn!(
                    error = %e,
                    block = ?log.block_number,
                    "log recognised but undecodable; the tape has a gap here"
                );
            }
        }
    }
    if undecodable > 0 {
        widths.undecodable(undecodable);
    }
    decoded
}

/// Builds tape rows from decoded logs, reading the block header for any
/// event whose log arrived without a timestamp.
async fn tape_rows<P: Provider>(provider: &P, decoded: Vec<(Log, MarketEvent)>) -> Result<Tape> {
    let headers = block_timestamps(provider, decoded.iter().map(|(log, _)| log)).await?;
    let rows: Vec<TapeEvent> = decoded
        .into_iter()
        .map(|(log, event)| {
            let timestamp = match (log.block_timestamp, log.block_number) {
                (Some(timestamp), _) => timestamp,
                (None, Some(number)) => headers[&number],
                (None, None) => {
                    return Err(ValidationError::DecodeFailed {
                        context: format!(
                            "market event log from {} in tx {:?} has no mined position",
                            log.address(),
                            log.transaction_hash
                        ),
                    }
                    .into());
                }
            };
            Ok(TapeEvent::stamped(&log, event, timestamp)?)
        })
        .collect::<Result<_>>()?;
    Ok(Tape::new(rows)?)
}
