use alloy::primitives::{Address, B256, I256, U256};

use crate::client::{PositionRow, SolvencyState};
use crate::errors::ValidationError;
use crate::events::{
    MarketEvent, V1Cumulatives, V1Event, V1MakerChange, V1MakerFunding, V1PositionState, V1Swap,
    V1TakerChange,
};
use crate::history::tape::TapeEvent;
use crate::history::test_support::tape::{
    modify, pool_initialized, pool_swapped, price, row, swap,
};
use crate::math::range::{MakerBand, TickRange};
use crate::units::{
    Earnings, FeeGrowth, Funding, FundingCorrection, FundingPerSqrtPriceX192, LDelta, LUnits,
    PerSide, PerpDelta, UsdcAtoms, UsdcDelta,
};

use super::{MarketReplay, ReplayedKind, TakerCheckpoints};

const OWNER: Address = Address::repeat_byte(0x0A);
const KEEPER: Address = Address::repeat_byte(0x0B);

fn v1(block: u64, log_index: u64, event: V1Event) -> TapeEvent {
    row(block, log_index, MarketEvent::V1(event))
}

fn replay(tape: &[TapeEvent]) -> Result<MarketReplay, ValidationError> {
    let mut replay = MarketReplay::default();
    for event in tape {
        replay.apply(event)?;
    }
    Ok(replay)
}

fn funding(x96: i64) -> Funding {
    Funding::from_x96(I256::try_from(x96).unwrap())
}

fn per_sqrt(x192: i64) -> FundingPerSqrtPriceX192 {
    FundingPerSqrtPriceX192::from_x192(I256::try_from(x192).unwrap())
}

fn earnings(x96: u64) -> Earnings {
    Earnings::from_x96(U256::from(x96))
}

fn correction() -> FundingCorrection {
    FundingCorrection::from_x128(I256::try_from(11).unwrap())
}

/// An accrual to `funding_x96` and `per_sqrt_x192`, with long and short
/// utilization levels 5 and 7, reserve levels 2 and 3, and correction 11.
fn accrued(funding_x96: i64, per_sqrt_x192: i64) -> V1Event {
    V1Event::CumulativesAccrued {
        cumulatives: V1Cumulatives {
            funding: funding(funding_x96),
            funding_div_sqrt_p: per_sqrt(per_sqrt_x192),
            lp_fee_growth: FeeGrowth::ZERO,
            util_payments: PerSide::new(earnings(5), earnings(7)),
            reserve_util_payments: PerSide::new(earnings(2), earnings(3)),
            funding_correction: correction(),
        },
    }
}

fn tick_initialized(tick: i32, opp: i64, per_sqrt_opp: i64) -> V1Event {
    V1Event::TickInitialized {
        tick,
        cuml_funding_opp: funding(opp),
        cuml_funding_div_sqrt_p_opp: per_sqrt(per_sqrt_opp),
    }
}

fn margin_moved(atoms: i128) -> V1Event {
    V1Event::MarginTransferred {
        margin_delta: UsdcDelta::new(atoms),
        total_margin: UsdcAtoms::new(atoms.unsigned_abs()),
    }
}

fn state(perp: i128, usd: i128, margin: u128, funding_x96: i64) -> V1PositionState {
    V1PositionState {
        perp: PerpDelta::new(perp),
        usd: UsdcDelta::new(usd),
        margin: UsdcAtoms::new(margin),
        last_cuml_funding: funding(funding_x96),
    }
}

fn band(lower: i32, upper: i32, liquidity: u128) -> MakerBand {
    MakerBand::new(
        TickRange::new(lower, upper).unwrap(),
        LUnits::new(liquidity),
    )
}

/// The pool at tick 0, then position 1: 1,000 liquidity over `-60..60`
/// with 500 atoms of margin, opened in block 2 after an accrual to
/// funding 100.
fn opened_maker() -> Vec<TapeEvent> {
    vec![
        row(1, 0, pool_initialized(0)),
        v1(2, 0, accrued(100, 1_000)),
        v1(2, 1, tick_initialized(-60, 100, 1_000)),
        v1(2, 2, tick_initialized(60, 0, 0)),
        row(2, 3, modify(1, -60, 60, 1_000)),
        v1(2, 4, margin_moved(500)),
        v1(
            2,
            5,
            V1Event::MakerOpened {
                pos_id: U256::from(1),
                owner: OWNER,
                tick_lower: -60,
                tick_upper: 60,
                liquidity: LUnits::new(1_000),
                perp: PerpDelta::new(-3),
                usd: UsdcDelta::new(-3),
                last_cuml_funding: funding(100),
                maker_funding: V1MakerFunding {
                    below: funding(100),
                    within_inventory: per_sqrt(9),
                },
            },
        ),
        v1(
            2,
            6,
            V1Event::PositionOwnerUpdated {
                pos_id: U256::from(1),
                old_owner: Address::ZERO,
                new_owner: OWNER,
            },
        ),
    ]
}

fn maker_change(position: V1PositionState, liquidity: u128) -> V1MakerChange {
    V1MakerChange {
        pos_id: U256::from(1),
        owner: OWNER,
        margin_delta: UsdcDelta::ZERO,
        liquidity_delta: LDelta::ZERO,
        funding: UsdcDelta::ZERO,
        lp_fees: UsdcAtoms::ZERO,
        position,
        liquidity: LUnits::new(liquidity),
        maker_funding: V1MakerFunding {
            below: funding(1),
            within_inventory: per_sqrt(2),
        },
    }
}

#[test]
fn a_maker_open_takes_the_margin_moved_before_it() {
    let replay = replay(&opened_maker()).unwrap();
    let position = replay.position(U256::from(1)).unwrap();
    assert_eq!(position.owner, OWNER);
    assert_eq!(
        position.row,
        PositionRow {
            perp: PerpDelta::new(-3),
            usd: UsdcDelta::new(-3),
            margin: UsdcAtoms::new(500),
            last_cuml_funding: funding(100),
        }
    );
    assert_eq!(
        position.kind,
        ReplayedKind::Maker {
            band: band(-60, 60, 1_000),
            funding: V1MakerFunding {
                below: funding(100),
                within_inventory: per_sqrt(9),
            },
            funding_correction: correction(),
        }
    );
    assert_eq!(replay.next_pos_id(), 2);
    assert_eq!(replay.pool_liquidity().unwrap(), LUnits::new(1_000));
    assert_eq!(
        replay.ticks().keys().copied().collect::<Vec<_>>(),
        [-60, 60]
    );
}

/// A second open in the same transaction needs its own transfer: the
/// first one's is spent.
#[test]
fn a_margin_transfer_opens_one_maker() {
    let mut tape = opened_maker();
    let MarketEvent::V1(V1Event::MakerOpened {
        tick_lower,
        tick_upper,
        liquidity,
        perp,
        usd,
        last_cuml_funding,
        maker_funding,
        ..
    }) = tape[6].event
    else {
        panic!("the open");
    };
    tape.push(v1(
        2,
        7,
        V1Event::MakerOpened {
            pos_id: U256::from(2),
            owner: OWNER,
            tick_lower,
            tick_upper,
            liquidity,
            perp,
            usd,
            last_cuml_funding,
            maker_funding,
        },
    ));
    assert!(matches!(
        replay(&tape),
        Err(ValidationError::InvalidTape {
            block: 2,
            log_index: 7,
            ..
        })
    ));
}

/// The contract logs an open's own transfer right before the open, so a
/// transfer of the same transaction earlier, before the open's tick
/// initializations, is another action's.
#[test]
fn a_maker_open_takes_only_the_transfer_right_before_it() {
    let mut tape = opened_maker();
    let transfer = tape.remove(5);
    tape.insert(2, transfer);
    for (log_index, event) in (0..).zip(&mut tape[1..7]) {
        event.log_index = log_index;
    }
    assert!(matches!(
        replay(&tape),
        Err(ValidationError::InvalidTape {
            block: 2,
            log_index: 5,
            ..
        })
    ));
}

/// A checkpoint of another shape, such as one that names its last row
/// `last_point`, refuses to load rather than resuming unordered.
#[test]
fn a_checkpoint_of_another_shape_does_not_load() {
    let stored = serde_json::to_string(&replay(&opened_maker()).unwrap()).unwrap();
    let old = stored.replace("\"last\":", "\"last_point\":");
    let mut missing: serde_json::Value = serde_json::from_str(&stored).unwrap();
    let mut before_solvency = missing.clone();
    before_solvency.as_object_mut().unwrap().remove("solvency");
    let err = serde_json::from_value::<MarketReplay>(before_solvency).unwrap_err();
    assert!(err.to_string().contains("missing field `solvency`"));
    missing.as_object_mut().unwrap().remove("last");
    assert!(serde_json::from_value::<MarketReplay>(missing).is_err());
    let genesis = MarketReplay::default();
    assert_eq!(
        serde_json::from_str::<MarketReplay>(&serde_json::to_string(&genesis).unwrap()).unwrap(),
        genesis
    );
    assert_ne!(old, stored);
    assert!(serde_json::from_str::<MarketReplay>(&old).is_err());
}

/// A crossing that stays at its tick is no swap the contract logs: a
/// typed gap, not a panic over an empty range.
#[test]
fn a_crossing_that_does_not_move_is_a_gap() {
    for zero_for_one in [false, true] {
        let tape = [
            row(1, 0, pool_initialized(0)),
            v1(
                2,
                0,
                V1Event::TicksCrossed {
                    starting_tick: 60,
                    ending_tick: 60,
                    zero_for_one,
                },
            ),
        ];
        assert!(matches!(
            replay(&tape),
            Err(ValidationError::InvalidTape { block: 2, .. })
        ));
    }
}

#[test]
fn rejected_liquidity_and_funding_rows_leave_replay_unchanged() {
    let mut state = replay(&[
        row(1, 0, pool_initialized(0)),
        row(2, 0, modify(1, -60, 60, 10)),
        v1(2, 1, accrued(1, 0)),
        v1(2, 2, tick_initialized(0, 0, 0)),
        v1(
            2,
            3,
            V1Event::TickInitialized {
                tick: 60,
                cuml_funding_opp: Funding::ZERO,
                cuml_funding_div_sqrt_p_opp: FundingPerSqrtPriceX192::from_x192(I256::MIN),
            },
        ),
        v1(2, 4, margin_moved(10)),
    ])
    .unwrap();
    let before = state.clone();
    let rows = [
        row(3, 0, modify(1, -60, 120, -5)),
        v1(
            3,
            0,
            V1Event::TicksCrossed {
                starting_tick: -60,
                ending_tick: 60,
                zero_for_one: false,
            },
        ),
    ];
    for row in rows {
        assert!(matches!(
            state.apply(&row),
            Err(ValidationError::Overflow { .. })
        ));
        assert_eq!(state, before);
    }
}

/// A replay restored from storage still knows the block it stopped in: a
/// later row of that block under another hash is refused, one under the
/// same hash continues.
#[test]
fn a_restored_replay_refuses_another_version_of_its_last_block() {
    let stored = serde_json::to_string(&replay(&opened_maker()).unwrap()).unwrap();
    let mut restored: MarketReplay = serde_json::from_str(&stored).unwrap();
    let mut reorged = v1(2, 7, accrued(200, 2_000));
    reorged.block_hash = B256::repeat_byte(0xEE);
    assert!(matches!(
        restored.apply(&reorged),
        Err(ValidationError::InvalidTape {
            block: 2,
            log_index: 7,
            ..
        })
    ));
    restored.apply(&v1(2, 7, accrued(200, 2_000))).unwrap();
}

#[test]
fn a_maker_open_with_no_margin_moved_in_its_transaction_is_a_gap() {
    let mut tape = opened_maker();
    // The transfer right before the open is another transaction's.
    tape[5].tx_hash = B256::repeat_byte(0x7B);
    assert!(matches!(
        replay(&tape),
        Err(ValidationError::InvalidTape {
            block: 2,
            log_index: 5,
            ..
        })
    ));
}

#[test]
fn replay_accepts_creation_logs_and_requires_pool_initialization() {
    let proxy = v1(1, 0, V1Event::Initialized { version: 1 });
    let pool = row(1, 1, pool_initialized(0));
    let accrual = v1(2, 0, accrued(100, 0));
    assert!(replay(&[proxy, pool, accrual]).is_ok());
    assert!(matches!(
        replay(&[proxy, accrual]),
        Err(ValidationError::InvalidTape {
            reason: "market activity before the pool's creation",
            ..
        })
    ));
    assert!(matches!(
        replay(&[pool, row(2, 0, pool_initialized(0))]),
        Err(ValidationError::InvalidTape {
            reason: "pool initialized twice",
            ..
        })
    ));
}

#[test]
fn replay_rejects_duplicate_and_earlier_points_after_serialization() {
    let tape = opened_maker();
    let current = replay(&tape).unwrap();
    let checkpoint = serde_json::to_string(&current).unwrap();
    let mut replayed: MarketReplay = serde_json::from_str(&checkpoint).unwrap();
    for event in [&tape[5], tape.last().unwrap()] {
        assert!(matches!(
            replayed.apply(event),
            Err(ValidationError::InvalidTape {
                reason: "event is out of chain order",
                ..
            })
        ));
        assert_eq!(replayed, current);
    }
}

#[test]
fn a_taker_checkpoints_the_accumulators_of_its_side() {
    let opened = |block, pos: u64, perp| {
        v1(
            block,
            1,
            V1Event::TakerOpened {
                pos_id: U256::from(pos),
                owner: OWNER,
                margin: UsdcAtoms::new(1_000_000),
                swap: swap(perp, price(1), 0),
                last_cuml_funding: funding(100),
            },
        )
    };
    let tape = [
        row(0, 0, pool_initialized(0)),
        v1(1, 0, accrued(100, 0)),
        opened(1, 1, 10),
        opened(2, 2, -10),
    ];
    let replay = replay(&tape).unwrap();
    let long = replay.position(U256::from(1)).unwrap();
    assert_eq!(long.row.margin, UsdcAtoms::new(900_000));
    assert_eq!(long.row.usd, UsdcDelta::new(-40_000_000));
    let checkpoints = |util, reserve| {
        ReplayedKind::Taker(TakerCheckpoints {
            util_payments: earnings(util),
            reserve_util_payments: earnings(reserve),
        })
    };
    assert_eq!(long.kind, checkpoints(5, 2));
    assert_eq!(
        replay.position(U256::from(2)).unwrap().kind,
        checkpoints(7, 3)
    );
    assert_eq!(replay.next_pos_id(), 3);

    let mut replay = replay;
    for id in [1, 4] {
        assert!(matches!(
            replay.apply(&opened(3, id, 10)),
            Err(ValidationError::InvalidTape {
                reason: "position opened out of sequence",
                ..
            })
        ));
        assert_eq!(replay.next_pos_id(), 3);
    }
    replay.apply(&opened(3, 3, 10)).unwrap();
}

#[test]
fn a_settlement_states_the_row_and_a_close_removes_it() {
    let mut tape = opened_maker();
    tape.push(v1(
        3,
        0,
        V1Event::MakerAdjusted(maker_change(state(-2, -2, 450, 100), 400)),
    ));
    let adjusted = replay(&tape).unwrap();
    let position = adjusted.position(U256::from(1)).unwrap();
    assert_eq!(position.row.margin, UsdcAtoms::new(450));
    assert!(matches!(
        position.kind,
        ReplayedKind::Maker { band: b, .. } if b == band(-60, 60, 400)
    ));

    tape.push(v1(
        4,
        0,
        V1Event::MakerConverted(maker_change(state(-1, 5, 450, 100), 0)),
    ));
    let converted = replay(&tape).unwrap();
    assert_eq!(
        converted.position(U256::from(1)).unwrap().kind,
        ReplayedKind::Taker(TakerCheckpoints {
            util_payments: earnings(7),
            reserve_util_payments: earnings(3),
        })
    );

    let closed = |block| {
        v1(
            block,
            0,
            V1Event::TakerClosed(V1TakerChange {
                pos_id: U256::from(1),
                owner: OWNER,
                margin_delta: UsdcDelta::ZERO,
                swap: swap(1, price(1), 0),
                funding: UsdcDelta::ZERO,
                util_fees: UsdcAtoms::ZERO,
                position: state(0, 0, 0, 100),
            }),
        )
    };
    tape.push(closed(5));
    let replayed = replay(&tape).unwrap();
    assert_eq!(replayed.positions().count(), 0);
    assert_eq!(replayed.next_pos_id(), 2);

    tape.push(closed(6));
    assert!(matches!(
        replay(&tape),
        Err(ValidationError::InvalidTape { block: 6, .. })
    ));
}

#[test]
fn a_backstop_hands_the_position_over() {
    let mut tape = opened_maker();
    tape.push(v1(
        3,
        0,
        V1Event::PositionOwnerUpdated {
            pos_id: U256::from(1),
            old_owner: OWNER,
            new_owner: KEEPER,
        },
    ));
    let replayed = replay(&tape).unwrap();
    assert_eq!(replayed.position(U256::from(1)).unwrap().owner, KEEPER);
}

#[test]
fn a_crossing_flips_the_words_of_the_ticks_it_passes() {
    let tape = [
        row(0, 0, pool_initialized(0)),
        v1(1, 0, tick_initialized(-60, 100, 1_000)),
        v1(1, 1, tick_initialized(60, 0, 0)),
        v1(1, 2, tick_initialized(120, 0, 0)),
        v1(2, 0, accrued(150, 1_500)),
        v1(
            2,
            1,
            V1Event::TicksCrossed {
                starting_tick: 0,
                ending_tick: 60,
                zero_for_one: false,
            },
        ),
    ];
    let up = replay(&tape).unwrap();
    let words = |replay: &MarketReplay, tick| replay.tick_funding[&tick];
    assert_eq!(words(&up, 60), (funding(150), per_sqrt(1_500)));
    assert_eq!(words(&up, 120), (funding(0), per_sqrt(0)));
    assert_eq!(words(&up, -60), (funding(100), per_sqrt(1_000)));

    let down = [
        &tape[..],
        &[v1(
            3,
            0,
            V1Event::TicksCrossed {
                starting_tick: 60,
                ending_tick: -61,
                zero_for_one: true,
            },
        )],
    ]
    .concat();
    let down = replay(&down).unwrap();
    assert_eq!(words(&down, 60), (funding(0), per_sqrt(0)));
    assert_eq!(words(&down, -60), (funding(50), per_sqrt(500)));
}

/// `-60..60` to `-120..120` at tick 0, after an accrual to funding 200:
/// the margin settles, the legs move by the pool's amounts at its price,
/// and the checkpoints are the new range's.
#[test]
fn a_move_settles_the_old_range_and_checkpoints_the_new() {
    let mut tape = opened_maker();
    tape.extend([
        v1(3, 0, accrued(200, 2_000)),
        v1(
            3,
            1,
            V1Event::MarginTransferred {
                margin_delta: UsdcDelta::new(50),
                total_margin: UsdcAtoms::new(550),
            },
        ),
        row(3, 2, modify(1, -60, 60, -1_000)),
        v1(3, 3, V1Event::TickDeleted { tick: -60 }),
        v1(3, 4, V1Event::TickDeleted { tick: 60 }),
        v1(3, 5, tick_initialized(-120, 200, 2_000)),
        v1(3, 6, tick_initialized(120, 0, 0)),
        row(3, 7, modify(1, -120, 120, 1_000)),
        v1(
            3,
            8,
            V1Event::MakerMoved {
                pos_id: U256::from(1),
                owner: OWNER,
                old_tick_lower: -60,
                old_tick_upper: 60,
                new_tick_lower: -120,
                new_tick_upper: 120,
                old_liquidity: LUnits::new(1_000),
                new_liquidity: LUnits::new(1_000),
                margin_delta: UsdcDelta::new(50),
                funding: UsdcDelta::new(30),
                lp_fees: UsdcAtoms::new(20),
            },
        ),
    ]);
    let moved = replay(&tape).unwrap();
    let position = moved.position(U256::from(1)).unwrap();
    // 2.995 atoms come out of each leg, rounded down; 5.98 go in, rounded up.
    assert_eq!(
        position.row,
        PositionRow {
            perp: PerpDelta::new(-7),
            usd: UsdcDelta::new(-7),
            margin: UsdcAtoms::new(540),
            last_cuml_funding: funding(200),
        }
    );
    assert_eq!(
        position.kind,
        ReplayedKind::Maker {
            band: band(-120, 120, 1_000),
            funding: V1MakerFunding {
                below: funding(200),
                within_inventory: per_sqrt(0),
            },
            funding_correction: correction(),
        }
    );
    assert_eq!(
        moved.ticks().keys().copied().collect::<Vec<_>>(),
        [-120, 120]
    );
}

#[test]
fn owner_updates_require_the_position_and_match_its_holder() {
    let mut replayed = replay(&opened_maker()).unwrap();
    let before = replayed.clone();
    for (pos, old, new) in [
        (2, OWNER, KEEPER),
        (2, Address::ZERO, OWNER),
        (2, OWNER, Address::ZERO),
        (1, KEEPER, OWNER),
        (1, Address::ZERO, KEEPER),
        (1, OWNER, Address::ZERO),
    ] {
        let change = v1(
            3,
            0,
            V1Event::PositionOwnerUpdated {
                pos_id: U256::from(pos),
                old_owner: old,
                new_owner: new,
            },
        );
        assert!(matches!(
            replayed.apply(&change),
            Err(ValidationError::InvalidTape { .. })
        ));
        assert_eq!(replayed, before);
    }
    let close = v1(
        3,
        0,
        V1Event::MakerClosed(maker_change(state(0, 0, 0, 100), 0)),
    );
    replayed.apply(&close).unwrap();
    let burn = |holder| {
        v1(
            3,
            1,
            V1Event::PositionOwnerUpdated {
                pos_id: U256::from(1),
                old_owner: holder,
                new_owner: Address::ZERO,
            },
        )
    };
    let closed = replayed.clone();
    assert!(replayed.apply(&burn(KEEPER)).is_err());
    assert_eq!(replayed, closed);
    replayed.apply(&burn(OWNER)).unwrap();
}

fn booked(gross: u128, covered: u128, after: u128) -> V1Event {
    V1Event::BadDebtAccounted {
        bad_debt: UsdcAtoms::new(gross),
        insurance_consumed: UsdcAtoms::new(covered),
        insurance_after: UsdcAtoms::ZERO,
        bad_debt_after: UsdcAtoms::new(after),
    }
}

fn fees(nominal: u128, finalized: u128) -> V1Swap {
    V1Swap {
        total_fee: UsdcDelta::new(nominal as i128),
        lp_fee: UsdcAtoms::ZERO,
        protocol_fee: UsdcAtoms::new(nominal / 3),
        creator_fee: UsdcAtoms::new(nominal / 3),
        insurance_fee: UsdcAtoms::new(nominal - 2 * (nominal / 3)),
        fee_fund_fee: UsdcAtoms::new(finalized),
        ..swap(1, price(1), 0)
    }
}

fn change(swap: V1Swap) -> V1TakerChange {
    V1TakerChange {
        pos_id: U256::from(1),
        owner: OWNER,
        margin_delta: UsdcDelta::ZERO,
        swap,
        funding: UsdcDelta::ZERO,
        util_fees: UsdcAtoms::ZERO,
        position: state(0, 0, 0, 0),
    }
}

fn books(debt: u128, margin: u128) -> Option<SolvencyState> {
    Some(SolvencyState {
        bad_debt: UsdcAtoms::new(debt),
        total_margin: UsdcAtoms::new(margin),
    })
}

#[test]
fn solvency_replays_aggregated_swap_fees_and_interleaved_liquidation() {
    let atoms = UsdcAtoms::new;
    let mut replayed = replay(&opened_maker()).unwrap();
    replayed.apply(&v1(3, 0, booked(80, 10, 70))).unwrap();
    // A maker converting to a taker only changes the position.
    replayed
        .apply(&v1(
            3,
            1,
            V1Event::MakerConverted(maker_change(state(-1, 5, 450, 0), 0)),
        ))
        .unwrap();
    assert_eq!(replayed.solvency(), books(70, 510));

    // A flip has two pool swaps but reports their fees in one TakerAdjusted.
    replayed.apply(&row(4, 0, pool_swapped(0))).unwrap();
    replayed.apply(&row(4, 1, pool_swapped(0))).unwrap();
    assert_eq!(replayed.solvency(), None);
    let checkpoint = serde_json::to_string(&replayed).unwrap();
    replayed = serde_json::from_str(&checkpoint).unwrap();
    replayed
        .apply(&v1(
            4,
            2,
            V1Event::SwapFeesRemovedFromMargin {
                fee_amount: atoms(15),
                total_margin: atoms(495),
            },
        ))
        .unwrap();
    replayed
        .apply(&v1(4, 3, V1Event::TakerAdjusted(change(fees(35, 15)))))
        .unwrap();
    assert_eq!(replayed.solvency(), books(50, 495));

    // Terminal liquidation first settles reserve and books insurance, then
    // reports the swap fee repayment in TakerClosed.
    replayed.apply(&row(5, 0, pool_swapped(0))).unwrap();
    replayed
        .apply(&v1(
            5,
            1,
            V1Event::UtilizationReserveRealized {
                pos_id: U256::from(1),
                amount: atoms(10),
                bad_debt_repaid: atoms(10),
                insurance_credited: atoms(0),
            },
        ))
        .unwrap();
    replayed.apply(&v1(5, 2, booked(30, 2, 58))).unwrap();
    replayed
        .apply(&v1(
            5,
            3,
            V1Event::SwapFeesRemovedFromMargin {
                fee_amount: atoms(5),
                total_margin: atoms(492),
            },
        ))
        .unwrap();
    replayed
        .apply(&v1(5, 4, V1Event::TakerClosed(change(fees(15, 5)))))
        .unwrap();
    assert_eq!(replayed.solvency(), books(58, 492));

    // A gross 90 claim is paid as 80. The haircut is counted once.
    replayed
        .apply(&v1(
            5,
            5,
            V1Event::LossSocialized {
                original_amount: atoms(90),
                fee_charged: atoms(10),
                bad_debt_after: atoms(48),
            },
        ))
        .unwrap();
    assert_eq!(replayed.solvency(), None);
    replayed
        .apply(&v1(
            5,
            6,
            V1Event::MarginTransferred {
                margin_delta: UsdcDelta::new(-90),
                total_margin: atoms(412),
            },
        ))
        .unwrap();
    assert_eq!(replayed.solvency(), books(48, 412));
    replayed
        .apply(&v1(
            6,
            0,
            V1Event::Donated {
                donor: KEEPER,
                amount: atoms(80),
                bad_debt: atoms(0),
                insurance: atoms(32),
            },
        ))
        .unwrap();
    assert_eq!(replayed.solvency(), books(0, 460));
}

#[test]
fn a_terminal_loss_can_be_booked_before_the_swap_discloses_its_repayment() {
    let mut replayed = replay(&[
        row(1, 0, pool_initialized(0)),
        v1(
            1,
            1,
            V1Event::TakerOpened {
                pos_id: U256::from(1),
                owner: OWNER,
                margin: UsdcAtoms::new(100),
                swap: fees(0, 0),
                last_cuml_funding: Funding::ZERO,
            },
        ),
        v1(1, 2, booked(u128::MAX, 0, u128::MAX)),
    ])
    .unwrap();
    // Zero-size adjustments have no pool log and zero fees.
    replayed
        .apply(&v1(2, 0, V1Event::TakerAdjusted(change(fees(0, 0)))))
        .unwrap();
    assert_eq!(replayed.solvency(), books(u128::MAX, 0));
    // The swap retires 10 atoms, then a loss of 10 brings debt back to
    // uint128::MAX. No intermediate book on-chain ever overflowed.
    replayed.apply(&row(3, 0, pool_swapped(0))).unwrap();
    replayed.apply(&v1(3, 1, booked(10, 0, u128::MAX))).unwrap();
    let before = replayed.clone();
    assert!(
        replayed
            .apply(&v1(3, 2, V1Event::TakerClosed(change(fees(0, 1)))))
            .is_err()
    );
    assert_eq!(replayed, before);
    replayed
        .apply(&v1(3, 2, V1Event::TakerClosed(change(fees(10, 0)))))
        .unwrap();
    assert_eq!(replayed.solvency(), books(u128::MAX, 0));
}

#[test]
fn backstops_and_an_unfilled_terminal_close_need_no_pool_swap() {
    let a = UsdcAtoms::new;
    let id = U256::from(1);
    let mut replayed = replay(&opened_maker()).unwrap();
    let position = state(1, -3, 600, 0);
    replayed
        .apply(&v1(
            3,
            0,
            V1Event::MarginTransferred {
                margin_delta: UsdcDelta::new(100),
                total_margin: a(600),
            },
        ))
        .unwrap();
    replayed
        .apply(&v1(
            3,
            1,
            V1Event::MakerBackstopped {
                pos_id: id,
                margin_in: a(100),
                pos_recipient: OWNER,
                funding: UsdcDelta::ZERO,
                lp_fees: a(0),
                position,
                liquidity: LUnits::new(1_000),
                maker_funding: maker_change(position, 1000).maker_funding,
            },
        ))
        .unwrap();
    assert_eq!(replayed.solvency(), books(0, 600));
    replayed
        .apply(&v1(
            4,
            0,
            V1Event::MakerConverted(maker_change(position, 0)),
        ))
        .unwrap();
    replayed.apply(&v1(5, 0, booked(5, 0, 5))).unwrap();
    replayed
        .apply(&v1(
            6,
            0,
            V1Event::MarginTransferred {
                margin_delta: UsdcDelta::new(110),
                total_margin: a(710),
            },
        ))
        .unwrap();
    replayed
        .apply(&v1(
            6,
            1,
            V1Event::UtilizationReserveRealized {
                pos_id: id,
                amount: a(15),
                bad_debt_repaid: a(5),
                insurance_credited: a(10),
            },
        ))
        .unwrap();
    replayed
        .apply(&v1(
            6,
            2,
            V1Event::UtilizationReserveRemovedFromMargin {
                amount: a(10),
                total_margin: a(700),
            },
        ))
        .unwrap();
    replayed
        .apply(&v1(
            6,
            3,
            V1Event::TakerBackstopped {
                pos_id: id,
                margin_in: a(110),
                pos_recipient: OWNER,
                funding: UsdcDelta::ZERO,
                util_fees: a(15),
                position,
            },
        ))
        .unwrap();
    assert_eq!(replayed.solvency(), books(0, 700));
    replayed.apply(&v1(7, 0, booked(7, 0, 7))).unwrap();
    replayed
        .apply(&v1(7, 1, V1Event::TakerClosed(change(fees(0, 0)))))
        .unwrap();
    assert_eq!(replayed.solvency(), books(7, 700));
}
