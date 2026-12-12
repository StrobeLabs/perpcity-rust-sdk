//! A market's tape with its withdrawal controller: each log decoded by who
//! emitted it, the controller's in the same chain order.

use alloy::primitives::{I256, Signed};

use super::*;
use crate::contracts::v1;
use crate::events::V1Event;
use crate::units::{Funding, FundingPerSqrtPriceX192, UsdcAtoms, UsdcDelta};

const CONTROLLER: Address = Address::repeat_byte(0xC7);
const ALICE: Address = Address::repeat_byte(0x0A);
const BOB: Address = Address::repeat_byte(0x0B);

fn v1_addresses() -> TapeAddresses {
    TapeAddresses {
        withdrawal_controller: Some(CONTROLLER),
        ..addresses()
    }
}

fn tick_initialized() -> v1::Perp::TickInitialized {
    v1::Perp::TickInitialized {
        tick: Signed::<24, 1>::try_from(30).unwrap(),
        cumlFundingOppX96: I256::try_from(7).unwrap(),
        cumlFundingDivSqrtPOppX192: I256::try_from(11).unwrap(),
    }
}

/// A position opened for Alice, a tick, a print, a payout escrowed as a
/// claim, a backstop to Bob, the close, and one topic `v1.0.0` lacks.
fn v1_logs() -> Vec<Log> {
    let at = |block| Some(timestamp_of(block));
    vec![
        mined_event_log(&owner_updated(7, Address::ZERO, ALICE), PERP, 10, 0, at(10)),
        mined_event_log(&tick_initialized(), PERP, 10, 1, at(10)),
        print_log(11, 0, U256::from(Q96), at(11)),
        mined_event_log(
            &v1::Perp::MarginTransferred {
                marginDelta: -5_000_000,
                totalMargin: 95_000_000,
            },
            PERP,
            12,
            0,
            at(12),
        ),
        mined_event_log(
            &v1::WithdrawalController::ClaimCreated {
                claimId: U256::from(1),
                recipient: ALICE,
                amount: 5_000_000,
            },
            CONTROLLER,
            12,
            1,
            at(12),
        ),
        mined_event_log(&owner_updated(7, ALICE, BOB), PERP, 13, 0, at(13)),
        mined_event_log(&owner_updated(7, BOB, Address::ZERO), PERP, 14, 0, at(14)),
        {
            let mut unknown = mined_log(PERP, B256::repeat_byte(0x5c), Bytes::new(), 15, 0);
            unknown.block_timestamp = at(15);
            unknown
        },
    ]
}

/// The perp's and the controller's logs are `V1` rows beside the beacon's
/// print, and a topic the build does not have is a counted gap, never a
/// skipped log.
#[tokio::test]
async fn a_v1_tape_reads_its_perp_its_controller_and_its_beacon_in_chain_order() {
    let node = FakeNode::new(v1_logs(), u64::MAX);
    let history = History::new(node.provider()).with_lag(0);
    let tape = history
        .market_tape(&mut v1_addresses(), 0, Some(100))
        .await
        .unwrap();
    let events: Vec<MarketEvent> = tape.iter().map(|row| row.event).collect();
    assert_eq!(
        events,
        [
            MarketEvent::V1(V1Event::PositionOwnerUpdated {
                pos_id: U256::from(7),
                old_owner: Address::ZERO,
                new_owner: ALICE,
            }),
            MarketEvent::V1(V1Event::TickInitialized {
                tick: 30,
                cuml_funding_opp: Funding::from_x96(I256::try_from(7).unwrap()),
                cuml_funding_div_sqrt_p_opp: FundingPerSqrtPriceX192::from_x192(
                    I256::try_from(11).unwrap()
                ),
            }),
            MarketEvent::IndexUpdated {
                index: Price::from_x96(U256::from(Q96)),
            },
            MarketEvent::V1(V1Event::MarginTransferred {
                margin_delta: UsdcDelta::new(-5_000_000),
                total_margin: UsdcAtoms::new(95_000_000),
            }),
            MarketEvent::V1(V1Event::ClaimCreated {
                claim_id: U256::from(1),
                recipient: ALICE,
                amount: UsdcAtoms::new(5_000_000),
            }),
            MarketEvent::V1(V1Event::PositionOwnerUpdated {
                pos_id: U256::from(7),
                old_owner: ALICE,
                new_owner: BOB,
            }),
            MarketEvent::V1(V1Event::PositionOwnerUpdated {
                pos_id: U256::from(7),
                old_owner: BOB,
                new_owner: Address::ZERO,
            }),
        ]
    );
    assert_eq!(
        history.stats().undecodable,
        1,
        "the topic v1.0.0 does not have"
    );
    assert_eq!(tape.of_position(U256::from(7)).count(), 3);
}

/// A controller's event is the market's only from the market's own
/// controller.
#[test]
fn a_controller_event_is_the_market_s_only_from_its_controller() {
    let claim = v1::WithdrawalController::ClaimPaused {
        claimId: U256::from(1),
    };
    let elsewhere = mined_event_log(&claim, Address::repeat_byte(0xEE), 10, 1, None);
    assert_eq!(v1_addresses().decode(&elsewhere).unwrap(), None);
    assert!(!v1_addresses().reads(&elsewhere));
    let own = mined_event_log(&claim, CONTROLLER, 10, 1, None);
    assert_eq!(
        v1_addresses().decode(&own).unwrap(),
        Some(MarketEvent::V1(V1Event::ClaimPaused {
            claim_id: U256::from(1)
        }))
    );
    assert!(
        !addresses().reads(&own),
        "a market that names no controller"
    );
}

/// Two controllers may issue the same claim ID, and the first can still
/// release its claim after the governor has configured the second.
#[tokio::test]
async fn rotation_keeps_both_claim_sources_in_tapes_and_recordings() {
    let next = Address::repeat_byte(0x33);
    let stamp = Some(timestamp_of(10));
    let claim = v1::WithdrawalController::ClaimCreated {
        claimId: U256::from(1),
        recipient: ALICE,
        amount: 5,
    };
    let logs = vec![
        mined_event_log(&claim, next, 9, 0, Some(timestamp_of(9))),
        mined_event_log(&claim, CONTROLLER, 10, 0, stamp),
        mined_event_log(
            &v1::Perp::SetWithdrawalController { controller: next },
            PERP,
            10,
            1,
            stamp,
        ),
        mined_event_log(&claim, next, 10, 2, stamp),
        mined_event_log(
            &v1::WithdrawalController::ClaimReleased {
                claimId: U256::from(1),
                recipient: ALICE,
                amount: 5,
            },
            CONTROLLER,
            10,
            3,
            stamp,
        ),
    ];
    let node = FakeNode::new(logs, u64::MAX).with_head(10);
    let history = History::new(node.provider()).with_lag(0);
    let expected = [CONTROLLER, PERP, next, CONTROLLER];
    let tape = history
        .market_tape(&mut v1_addresses(), 9, Some(10))
        .await
        .unwrap();
    assert_eq!(
        tape.iter().map(|row| row.emitter).collect::<Vec<_>>(),
        expected
    );
    let tapes = history
        .markets_tape(&mut [v1_addresses()], 9, Some(10), PoolLogs::Skip)
        .await
        .unwrap();
    assert_eq!(tapes[&PERP], tape);
    let recording = history.record(v1_addresses(), 9, Some(10)).await.unwrap();
    assert_eq!(recording.tape().unwrap(), tape);
    assert!(recording.check_tail(&history, 1).await.unwrap().holds());
}

#[test]
fn format_two_inventories_without_rotation_metadata_still_decode() {
    let mut legacy = serde_json::to_value(v1_addresses()).unwrap();
    legacy.as_object_mut().unwrap().remove("controller_starts");
    legacy.as_object_mut().unwrap().remove("controller_block");
    let restored: TapeAddresses = serde_json::from_value(legacy).unwrap();
    assert_eq!(restored, v1_addresses());
}

/// A poller passes one inventory from scan to scan. Each scan follows the
/// rotations it reads and advances the block the inventory is resolved
/// through, so the next scan catches up only the blocks between them; a
/// failed scan leaves the inventory as it was.
#[tokio::test]
async fn a_polled_inventory_catches_up_each_block_once() {
    let next = Address::repeat_byte(0x33);
    let rotation = mined_event_log(
        &v1::Perp::SetWithdrawalController { controller: next },
        PERP,
        7,
        0,
        Some(timestamp_of(7)),
    );
    let node = FakeNode::new(vec![rotation], u64::MAX).with_head(50);
    let history = History::new(node.provider()).with_lag(0);
    let mut inventory = TapeAddresses {
        controller_block: Some(5),
        ..v1_addresses()
    };

    history
        .market_tape(&mut inventory, 10, Some(20))
        .await
        .unwrap();
    assert_eq!(
        node.requests()[0],
        (6, 9),
        "the blocks since it was resolved"
    );
    assert_eq!(inventory.controller_starts[&next].block, 7);
    assert_eq!(inventory.withdrawal_controller, Some(next));
    assert_eq!(inventory.controller_block, Some(20));

    let seen = node.requests().len();
    history
        .market_tape(&mut inventory, 21, Some(30))
        .await
        .unwrap();
    assert_eq!(node.requests()[seen..], [(21, 30), (21, 30)]);
    assert_eq!(inventory.controller_block, Some(30));

    let mut inventories = [inventory.clone()];
    let seen = node.requests().len();
    history
        .markets_tape(&mut inventories, 31, Some(40), PoolLogs::Skip)
        .await
        .unwrap();
    assert_eq!(node.requests()[seen..], [(31, 40)]);
    assert_eq!(inventories[0].controller_block, Some(40));

    let mut unresolved = v1_addresses();
    history
        .market_tape(&mut unresolved, 0, Some(10))
        .await
        .unwrap();
    assert_eq!(unresolved.controller_block, None, "nothing known before it");

    let refusing = FakeNode::new(Vec::new(), u64::MAX).with_mode(Mode::Http(403));
    let held = inventories[0].clone();
    History::new(refusing.provider())
        .with_lag(0)
        .market_tape(&mut inventories[0], 35, Some(45))
        .await
        .unwrap_err();
    assert_eq!(inventories[0], held);
}

#[tokio::test]
async fn backfills_preserve_the_latest_controller_and_retired_claim_sources() {
    let next = Address::repeat_byte(0x33);
    let rotate = |block, index, controller| {
        mined_event_log(
            &v1::Perp::SetWithdrawalController { controller },
            PERP,
            block,
            index,
            Some(timestamp_of(block)),
        )
    };
    let node = FakeNode::new(
        vec![
            rotate(7, 0, next),
            rotate(8, 0, CONTROLLER),
            rotate(8, 1, Address::ZERO),
            rotate(9, 0, next),
        ],
        u64::MAX,
    );
    let history = History::new(node.provider());
    for controller_block in [None, Some(6)] {
        let mut inventory = TapeAddresses {
            controller_block,
            ..v1_addresses()
        };
        history
            .market_tape(&mut inventory, 7, Some(8))
            .await
            .unwrap();
        assert_eq!(inventory.withdrawal_controller, None);
        assert!(inventory.emitters().any(|address| address == CONTROLLER));
        assert!(inventory.emitters().any(|address| address == next));

        history
            .market_tape(&mut inventory, 7, Some(7))
            .await
            .unwrap();
        assert_eq!(inventory.withdrawal_controller, None);
        history
            .market_tape(&mut inventory, 9, Some(9))
            .await
            .unwrap();
        assert_eq!(inventory.withdrawal_controller, Some(next));
        assert_eq!(inventory.controller_starts[&next].block, 7);
    }
}
