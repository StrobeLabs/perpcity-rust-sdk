//! The tape: custody folded from it, undecodable logs counted, the
//! three-address read in one chain order.

use super::*;

#[tokio::test]
async fn beacon_prints_follow_same_block_rotations_and_survive_recording() {
    let old = addresses().beacon;
    let new = Address::repeat_byte(0xb7);
    let at = Some(timestamp_of(10));
    let print = |beacon, index| {
        mined_event_log(&IBeacon::IndexUpdated { index: Q96 }, beacon, 10, index, at)
    };
    let rotate =
        |beacon, index| mined_event_log(&v1::Perp::SetBeacon { beacon }, PERP, 10, index, at);
    let node = FakeNode::new(
        vec![
            print(new, 0),
            print(old, 1),
            rotate(new, 2),
            print(old, 3),
            print(new, 4),
            rotate(old, 5),
            print(new, 6),
            print(old, 7),
        ],
        u64::MAX,
    )
    .with_head(10);
    let history = History::new(node.provider()).with_lag(0);
    let recording = history.record(addresses(), 10, Some(10)).await.unwrap();
    let manifest = recording.manifest();
    let json = serde_json::to_string(manifest).unwrap();
    let decoded: crate::history::Manifest = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.addresses, manifest.addresses);
    assert_eq!(
        decoded.addresses.beacon_history.at(ChainPoint {
            block: 10,
            log_index: 4
        }),
        Some(new)
    );
    let tape = recording.tape().unwrap();
    assert_eq!(
        tape.iter()
            .filter(|row| matches!(row.event, MarketEvent::IndexUpdated { .. }))
            .map(|row| (row.log_index, row.emitter))
            .collect::<Vec<_>>(),
        [(1, old), (4, new), (7, old)]
    );
}
use crate::events::V1Event;

#[test]
fn direct_tape_decode_scopes_shared_logs_to_the_market() {
    let market = addresses();
    let mut print = print_log(1, 0, U256::from(Q96), Some(1));
    assert!(matches!(
        market.decode(&print).unwrap(),
        Some(MarketEvent::IndexUpdated { .. })
    ));
    print.inner.address = Address::repeat_byte(0xee);
    assert_eq!(market.decode(&print).unwrap(), None);

    let mut liquidity = mined_event_log(
        &liquidity_change(POOL_ID, 1, 1_000),
        POOL_MANAGER,
        1,
        1,
        None,
    );
    assert!(matches!(
        market.decode(&liquidity).unwrap(),
        Some(MarketEvent::ModifyLiquidity { .. })
    ));
    liquidity.inner.address = Address::repeat_byte(0xee);
    assert_eq!(market.decode(&liquidity).unwrap(), None);
    let other_pool = mined_event_log(
        &liquidity_change(POOL_B, 1, 1_000),
        POOL_MANAGER,
        1,
        1,
        None,
    );
    assert_eq!(market.decode(&other_pool).unwrap(), None);

    // A pool event is the PoolManager's alone, a print the beacon's.
    let mut forged = mined_event_log(&liquidity_change(POOL_ID, 1, 1_000), BEACON, 1, 1, None);
    assert_eq!(market.decode(&forged).unwrap(), None);
    forged = print_log(1, 0, U256::from(Q96), Some(1));
    forged.inner.address = POOL_MANAGER;
    forged.inner.data = alloy::primitives::LogData::new_unchecked(
        vec![forged.topics()[0], POOL_ID],
        forged.inner.data.data.clone(),
    );
    assert_eq!(market.decode(&forged).unwrap(), None);

    // Nor is either decoded: the other's topic with data that would not
    // decode is still no event, not a gap.
    forged.inner.data =
        alloy::primitives::LogData::new_unchecked(forged.topics().to_vec(), Default::default());
    assert_eq!(market.decode(&forged).unwrap(), None);
    let pool_topics = liquidity.topics().to_vec();
    forged.inner.address = BEACON;
    forged.inner.data = alloy::primitives::LogData::new_unchecked(pool_topics, Default::default());
    assert_eq!(market.decode(&forged).unwrap(), None);
}

#[tokio::test]
async fn custody_folds_out_of_the_tape_and_answers_at_a_point() {
    let alice = Address::repeat_byte(0x0A);
    let bob = Address::repeat_byte(0x0B);
    let logs = vec![
        mined_event_log(
            &owner_updated(7, Address::ZERO, alice),
            PERP,
            10,
            0,
            Some(10),
        ),
        mined_event_log(&owner_updated(7, alice, bob), PERP, 20, 2, Some(20)),
        mined_event_log(&owner_updated(7, bob, Address::ZERO), PERP, 30, 0, Some(30)),
        mined_event_log(&owner_updated(9, Address::ZERO, bob), PERP, 40, 0, Some(40)),
    ];
    let node = FakeNode::new(logs, u64::MAX).with_registered_market(PERP);
    let tape = market_events(&node.provider(), PERP, 0, 100).await.unwrap();
    let custody = OwnershipLog::fold(&tape);

    let pos = U256::from(7);
    let at = |block, log_index| ChainPoint { block, log_index };
    assert_eq!(custody.owner_at(pos, at(9, 0)), None, "before the open");
    assert_eq!(custody.owner_at(pos, at(10, 0)), Some(alice));
    assert_eq!(
        custody.owner_at(pos, at(20, 1)),
        Some(alice),
        "the trade in the handoff's block, before it"
    );
    assert_eq!(custody.owner_at(pos, at(20, 2)), Some(bob));
    assert_eq!(custody.owner_at(pos, at(31, 0)), None, "after the close");
    assert_eq!(custody.latest_owner(pos), Some(bob), "the final holder");

    assert_eq!(custody.len(), 2);
    assert_eq!(
        custody.positions().collect::<Vec<_>>(),
        vec![pos, U256::from(9)]
    );
    assert_eq!(
        custody.owner_updates(pos).collect::<Vec<_>>(),
        vec![
            (at(10, 0), alice),
            (at(20, 2), bob),
            (at(30, 0), Address::ZERO),
        ]
    );
    // A position the tape never saw, and an empty fold.
    assert_eq!(custody.owner_at(U256::from(11), at(10, 0)), None);
    assert!(OwnershipLog::fold(&[]).is_empty());
}

/// A log of this vocabulary that will not decode is a gap in the tape, and
/// the scan says so rather than either dying or hiding it. Dying would cost
/// a scan of millions of blocks over one log.
#[tokio::test]
async fn an_undecodable_known_log_is_counted_and_the_scan_carries_on() {
    // `liquidityDelta` past `i128` is a value no V4 pool produces, so it
    // stands in for a binding that disagrees with the shape on chain.
    let unreadable = IPoolManagerState::ModifyLiquidity {
        id: B256::ZERO,
        sender: Address::ZERO,
        tickLower: alloy::primitives::Signed::<24, 1>::ZERO,
        tickUpper: alloy::primitives::Signed::<24, 1>::ZERO,
        liquidityDelta: alloy::primitives::I256::MAX,
        salt: B256::ZERO,
    };
    let logs = vec![
        mined_event_log(&taker_opened(1), PERP, 10, 0, Some(41)),
        mined_event_log(&unreadable, PERP, 15, 0, Some(42)),
        mined_event_log(&taker_opened(2), PERP, 20, 0, Some(43)),
    ];
    let node = FakeNode::new(logs, u64::MAX).with_registered_market(PERP);
    let history = History::new(node.provider());

    let tape = history.market_events(PERP, 0, Some(100)).await.unwrap();
    assert_eq!(tape.len(), 2, "the two readable events survive: {tape:?}");
    assert_eq!(
        history.stats().undecodable,
        1,
        "the gap is counted, so a caller can see the tape is short"
    );
}

#[tokio::test]
async fn the_tape_holds_a_perps_events_and_no_row_for_an_unknown_topic() {
    let owner = Address::repeat_byte(0x0D);
    let logs = vec![
        mined_event_log(
            &owner_updated(7, Address::ZERO, owner),
            PERP,
            10,
            2,
            Some(41),
        ),
        // A topic the build does not have: no row on the tape.
        mined_log(PERP, TOPIC, Bytes::new(), 15, 0),
        mined_event_log(&taker_opened(7), PERP, 20, 1, None),
    ];
    let node = FakeNode::new(logs, u64::MAX).with_registered_market(PERP);
    let tape = market_events(&node.provider(), PERP, 0, 100).await.unwrap();

    assert_eq!(tape.len(), 2, "the unknown topic has no row: {tape:?}");
    let opened = &tape[0];
    assert_eq!(
        (opened.block_number, opened.log_index, opened.timestamp),
        (10, 2, 41)
    );
    assert!(matches!(
        opened.event,
        MarketEvent::V1(V1Event::PositionOwnerUpdated { old_owner, new_owner, pos_id })
            if old_owner == Address::ZERO && new_owner == owner && pos_id == U256::from(7)
    ));
    let open = &tape[1];
    assert_eq!(
        (open.block_number, open.log_index, open.timestamp),
        (20, 1, timestamp_of(20))
    );
    assert!(matches!(
        open.event,
        MarketEvent::V1(V1Event::TakerOpened { pos_id, swap, .. })
            if pos_id == U256::from(7) && swap.perp_delta.atoms() == 100_000_000
    ));
    // Only the recognized event without a log timestamp cost a header read.
    assert_eq!(node.header_reads(), vec![20]);
}

#[tokio::test]
async fn latest_market_events_counts_events_not_skipped_logs() {
    // Recognized events on even blocks, strangers on odd ones.
    let mut logs = Vec::new();
    for block in 1..=10u64 {
        if block % 2 == 0 {
            logs.push(mined_event_log(
                &owner_updated(block, Address::ZERO, Address::repeat_byte(0x0D)),
                PERP,
                block,
                0,
                Some(block),
            ));
        } else {
            logs.push(mined_log(PERP, TOPIC, Bytes::new(), block, 0));
        }
    }
    let node = FakeNode::new(logs, u64::MAX).with_registered_market(PERP);
    let tape = latest_market_events(&node.provider(), PERP, 0, 10, 2)
        .await
        .unwrap();
    let blocks: Vec<u64> = tape.iter().map(|t| t.block_number).collect();
    assert_eq!(blocks, vec![8, 10], "newest two events, oldest first");
}

#[tokio::test]
async fn unregistered_markets_are_refused_before_any_history_scan() {
    let node = FakeNode::new(
        vec![mined_event_log(&taker_opened(1), PERP, 5, 0, Some(41))],
        u64::MAX,
    )
    .with_registered_market(OUTSIDER);
    let provider = node.provider();
    for error in [
        market_events(&provider, PERP, 0, 10).await.unwrap_err(),
        latest_market_events(&provider, PERP, 0, 10, 1)
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(error, PerpCityError::Contract(ContractError::UnknownBuild { perp, .. }) if perp == PERP)
        );
    }
    assert!(node.requests().is_empty());
}

/// The market's tape reads three addresses in one chain order: the perp's
/// own events, the beacon's prints, and the PoolManager's liquidity changes
/// for this pool and no other. Every row carries its block hash.
#[tokio::test]
async fn the_market_tape_reads_three_addresses_in_one_chain_order() {
    let other_pool = B256::repeat_byte(0x78);
    let logs = vec![
        mined_event_log(&taker_opened(1), PERP, 10, 0, Some(41)),
        mined_event_log(
            &IBeacon::IndexUpdated {
                index: Q96 * U256::from(3),
            },
            BEACON,
            10,
            1,
            Some(41),
        ),
        // The PoolManager logs every pool; only this market's pool belongs
        // on its tape.
        mined_event_log(
            &liquidity_change(other_pool, 5, 1_000),
            POOL_MANAGER,
            12,
            0,
            Some(42),
        ),
        mined_event_log(
            &liquidity_change(POOL_ID, 7, 1_000),
            POOL_MANAGER,
            12,
            1,
            Some(42),
        ),
        mined_event_log(&taker_opened(2), PERP, 20, 0, None),
    ];
    let node = FakeNode::new(logs, u64::MAX);
    let history = History::new(node.provider());

    let tape = history
        .market_tape(&mut addresses(), 0, Some(100))
        .await
        .unwrap();

    let points: Vec<(u64, u64)> = tape.iter().map(|t| (t.block_number, t.log_index)).collect();
    assert_eq!(points, vec![(10, 0), (10, 1), (12, 1), (20, 0)], "{tape:?}");
    assert!(matches!(
        tape[0].event,
        MarketEvent::V1(V1Event::TakerOpened { .. })
    ));
    assert!(matches!(
        tape[1].event,
        MarketEvent::IndexUpdated { index } if index == Price::from_x96(Q96 * U256::from(3))
    ));
    assert!(matches!(
        tape[2].event,
        MarketEvent::ModifyLiquidity { pool_id, salt, .. }
            if pool_id == POOL_ID && salt == B256::from(U256::from(7))
    ));
    assert!(
        tape.iter().all(|t| t.block_hash == B256::with_last_byte(1)),
        "every row carries the block hash its log came with"
    );
    assert_eq!(tape[3].timestamp, timestamp_of(20));
    assert_eq!(
        node.header_reads(),
        vec![20],
        "one header read, shared by both scans"
    );
}

const PERP_B: Address = Address::repeat_byte(0xF2);
const POOL_B: B256 = B256::repeat_byte(0x78);

fn two_markets(beacon_b: Address) -> [TapeAddresses; 2] {
    [
        TapeAddresses {
            perp: PERP,
            beacon: BEACON,
            beacon_history: Default::default(),
            pool_manager: POOL_MANAGER,
            pool_id: POOL_ID,
            withdrawal_controller: None,
            controller_starts: Default::default(),
            last_controller_rotation: None,
            controller_block: None,
        },
        TapeAddresses {
            perp: PERP_B,
            beacon: beacon_b,
            beacon_history: Default::default(),
            pool_manager: POOL_MANAGER,
            pool_id: POOL_B,
            withdrawal_controller: None,
            controller_starts: Default::default(),
            last_controller_rotation: None,
            controller_block: None,
        },
    ]
}

fn print_at(beacon: Address, block: u64) -> Log {
    mined_event_log(
        &IBeacon::IndexUpdated { index: Q96 },
        beacon,
        block,
        0,
        Some(timestamp_of(block)),
    )
}

#[tokio::test]
async fn every_market_comes_back_from_one_scan_without_pool_logs() {
    let logs = vec![
        mined_event_log(&taker_opened(1), PERP, 10, 0, Some(timestamp_of(10))),
        mined_event_log(&taker_opened(2), PERP_B, 11, 0, Some(timestamp_of(11))),
        print_at(BEACON, 12),
    ];
    let node = FakeNode::new(logs, u64::MAX);
    let history = History::new(node.provider()).with_lag(0);

    let tapes = history
        .markets_tape(
            &mut two_markets(Address::repeat_byte(0xBF)),
            0,
            Some(100),
            PoolLogs::Skip,
        )
        .await
        .unwrap();

    assert_eq!(tapes.len(), 2, "both markets, the quiet one included");
    assert_eq!(
        tapes[&PERP].len(),
        2,
        "its taker event and its beacon's print"
    );
    assert_eq!(tapes[&PERP_B].len(), 1);
    assert_eq!(
        node.requests().len(),
        1,
        "one getLogs for every market, no pool filter"
    );
}

#[tokio::test]
async fn a_shared_beacon_prints_into_every_market() {
    let node = FakeNode::new(vec![print_at(BEACON, 12)], u64::MAX);
    let history = History::new(node.provider()).with_lag(0);

    let tapes = history
        .markets_tape(&mut two_markets(BEACON), 0, Some(100), PoolLogs::Skip)
        .await
        .unwrap();

    assert_eq!((tapes[&PERP].len(), tapes[&PERP_B].len()), (1, 1));
}

/// A shared beacon's unreadable print is one log the scan read, so one
/// gap on the count, though both markets' tapes lack it.
#[tokio::test]
async fn a_shared_undecodable_log_is_counted_once() {
    let mut unreadable = mined_log(
        BEACON,
        IBeacon::IndexUpdated::SIGNATURE_HASH,
        Bytes::from(vec![1u8]),
        12,
        0,
    );
    unreadable.block_timestamp = Some(timestamp_of(12));
    let node = FakeNode::new(vec![unreadable], u64::MAX);
    let history = History::new(node.provider()).with_lag(0);

    let tapes = history
        .markets_tape(&mut two_markets(BEACON), 0, Some(100), PoolLogs::Skip)
        .await
        .unwrap();

    assert_eq!((tapes[&PERP].len(), tapes[&PERP_B].len()), (0, 0));
    assert_eq!(history.stats().undecodable, 1);
}

/// A log without its block hash cannot be told apart from another, so
/// each market that fails on it counts it: a gap overcounted, never hidden.
#[tokio::test]
async fn an_undecodable_log_without_its_block_hash_is_counted_each_time() {
    let mut unreadable = mined_log(
        BEACON,
        IBeacon::IndexUpdated::SIGNATURE_HASH,
        Bytes::from(vec![1u8]),
        12,
        0,
    );
    unreadable.block_timestamp = Some(timestamp_of(12));
    unreadable.block_hash = None;
    let node = FakeNode::new(vec![unreadable], u64::MAX);
    let history = History::new(node.provider()).with_lag(0);

    history
        .markets_tape(&mut two_markets(BEACON), 0, Some(100), PoolLogs::Skip)
        .await
        .unwrap();

    assert_eq!(history.stats().undecodable, 2);
}

#[tokio::test]
async fn markets_on_two_pool_managers_are_refused() {
    let node = FakeNode::new(vec![], u64::MAX);
    let history = History::new(node.provider()).with_lag(0);
    let mut markets = two_markets(BEACON);
    markets[1].pool_manager = Address::repeat_byte(0x9B);

    let refused = history
        .markets_tape(&mut markets, 0, Some(100), PoolLogs::Include)
        .await;

    assert!(refused.is_err(), "one pool filter cannot name two managers");
    assert!(node.requests().is_empty(), "refused before any request");
}

#[tokio::test]
async fn no_markets_is_no_request() {
    let node = FakeNode::new(vec![], u64::MAX);
    let history = History::new(node.provider()).with_lag(0);

    let tapes = history
        .markets_tape(&mut [], 0, Some(100), PoolLogs::Include)
        .await
        .unwrap();

    assert!(tapes.is_empty());
    assert!(node.requests().is_empty());
}

#[tokio::test]
async fn pool_logs_route_to_their_market_by_pool_id() {
    let logs = vec![
        mined_event_log(
            &liquidity_change(POOL_ID, 1, 1_000),
            POOL_MANAGER,
            20,
            0,
            Some(timestamp_of(20)),
        ),
        mined_event_log(
            &liquidity_change(POOL_B, 2, 1_000),
            POOL_MANAGER,
            21,
            0,
            Some(timestamp_of(21)),
        ),
        // Another market's pool on the same manager: never ours.
        mined_event_log(
            &liquidity_change(B256::repeat_byte(0x99), 3, 1_000),
            POOL_MANAGER,
            22,
            0,
            Some(timestamp_of(22)),
        ),
    ];
    let node = FakeNode::new(logs, u64::MAX);
    let history = History::new(node.provider()).with_lag(0);

    let tapes = history
        .markets_tape(&mut two_markets(BEACON), 0, Some(100), PoolLogs::Include)
        .await
        .unwrap();

    assert_eq!(
        (tapes[&PERP].len(), tapes[&PERP_B].len()),
        (1, 1),
        "each pool's log to its own market, the stranger's to neither"
    );
    assert_eq!(tapes[&PERP][0].block_number, 20);
    assert_eq!(tapes[&PERP_B][0].block_number, 21);
}

#[tokio::test]
async fn a_perp_named_twice_is_refused() {
    let node = FakeNode::new(vec![], u64::MAX);
    let history = History::new(node.provider()).with_lag(0);
    let [first, _] = two_markets(BEACON);

    let refused = history
        .markets_tape(&mut [first.clone(), first], 0, Some(100), PoolLogs::Skip)
        .await;

    assert!(refused.is_err(), "its logs would land in its tape twice");
    assert!(node.requests().is_empty(), "refused before any request");
}
