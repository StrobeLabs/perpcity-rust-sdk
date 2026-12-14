//! Recorded Sepolia trade logs from perpcity-indexer PR 54,
//! tests/fixtures/sepolia-v1-63da3c.json. Receipt gas fields are synthetic.
use alloy::primitives::b256;
use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::TransactionReceipt;
use alloy::sol_types::SolEvent;
use perpcity_sdk::contracts::IERC20;
use perpcity_sdk::contracts::v1::Perp;
use perpcity_sdk::contracts::v1::WithdrawalController;
use perpcity_sdk::events::receipt::{
    MakerExit, V1Emitters, V1Payout, V1PositionEvent, V1Settlement, opened_position_id,
    parse_maker_exit, parse_v1_payouts, parse_v1_receipt, parse_v1_receipt_for,
};
use perpcity_sdk::events::{V1Event, decode_v1_controller_log, decode_v1_perp_log};
use perpcity_sdk::{ContractError, PerpCityError, ValidationError};
use serde_json::{Value, json};

fn receipt(mut value: Value) -> TransactionReceipt {
    value["blockNumber"] = json!("0x1");
    value["blockHash"] = json!(B256::ZERO);
    value["transactionIndex"] = json!("0x0");
    value["contractAddress"] = Value::Null;
    for log in value["logs"].as_array_mut().unwrap() {
        log["blockNumber"] = json!("0x1");
        log["blockHash"] = json!(B256::ZERO);
        log["transactionIndex"] = json!("0x0");
        log["logIndex"] = json!("0x0");
        log["removed"] = json!(false);
    }
    value["type"] = json!("0x2");
    if value["status"].is_null() {
        value["status"] = json!("0x1");
    }
    value["cumulativeGasUsed"] = json!("0x1");
    value["gasUsed"] = json!("0x1");
    value["effectiveGasPrice"] = json!("0x1");
    value["logsBloom"] = json!(format!("0x{}", "00".repeat(256)));
    serde_json::from_value(value).unwrap()
}

/// A market that routes payouts through no controller.
fn direct(perp: Address) -> V1Emitters {
    V1Emitters::new(perp, USDC, None)
}

fn id<E: V1PositionEvent>(receipt: &TransactionReceipt, perp: Address) -> U256 {
    parse_v1_receipt::<E>(receipt, direct(perp), None)
        .unwrap()
        .pos_id
}

#[test]
fn recorded_position_changes() {
    let rows: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/v1-trade-logs.json")).unwrap();
    let rows: Vec<_> = rows.into_iter().map(receipt).collect();
    let perp = rows[0].inner.logs()[0].address();
    for row in &rows[..2] {
        assert_eq!(
            id::<Perp::MakerOpened>(row, perp),
            id::<Perp::PositionOwnerUpdated>(row, perp)
        );
    }
    let open = parse_v1_receipt::<Perp::TakerOpened>(&rows[2], direct(perp), None).unwrap();
    assert_eq!(
        open.pos_id,
        id::<Perp::PositionOwnerUpdated>(&rows[2], perp)
    );
    let posted = open.margin.unwrap().atoms();
    assert_eq!(posted, 199_392_201);
    let adjust = parse_v1_receipt::<Perp::TakerAdjusted>(&rows[3], direct(perp), None).unwrap();
    assert_eq!(adjust.margin.unwrap().atoms(), 249_391_265);
    assert_eq!(
        posted.checked_add_signed(adjust.event.marginDelta).unwrap()
            - u128::try_from(adjust.event.utilFees).unwrap(),
        adjust.event.margin
    );
    assert_eq!(
        opened_position_id(&rows[2], perp, None).unwrap(),
        open.pos_id
    );
    assert!(opened_position_id(&rows[4], perp, None).is_err());
    for row in &rows[4..] {
        assert_eq!(
            id::<Perp::TakerClosed>(row, perp),
            id::<Perp::PositionOwnerUpdated>(row, perp)
        );
    }
    let Err(err) = parse_v1_receipt::<Perp::MakerClosed>(&rows[2], direct(perp), None) else {
        panic!("unexpected maker close");
    };
    assert!(
        matches!(&err, PerpCityError::Contract(ContractError::MinedEventMissing { tx_hash, .. }) if *tx_hash == rows[2].transaction_hash)
    );
    assert_eq!(err.tx_hash(), Some(rows[2].transaction_hash));
    assert!(!err.is_transient());
}

/// Every recorded log is a `V1Event`: a real market's opens, an adjustment
/// and closes, each with its owner update, typed from the chain's words.
#[test]
fn recorded_logs_decode_as_v1_events() {
    let rows: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/v1-trade-logs.json")).unwrap();
    let rows: Vec<_> = rows.into_iter().map(receipt).collect();
    let events: Vec<Vec<V1Event>> = rows
        .iter()
        .map(|row| {
            row.inner
                .logs()
                .iter()
                .map(|log| {
                    decode_v1_perp_log(log)
                        .unwrap()
                        .expect("a v1.0.0 Perp event")
                })
                .collect()
        })
        .collect();
    let opened_for = |events: &[V1Event]| {
        events.iter().find_map(|event| match *event {
            V1Event::PositionOwnerUpdated {
                pos_id,
                old_owner,
                new_owner,
            } if old_owner.is_zero() => Some((pos_id, new_owner)),
            _ => None,
        })
    };
    for row in &events[..2] {
        let (pos_id, owner) = opened_for(row).unwrap();
        assert!(row.iter().any(|event| matches!(
            *event,
            V1Event::MakerOpened { pos_id: id, owner: named, .. } if id == pos_id && named == owner
        )));
    }
    let (taker, owner) = opened_for(&events[2]).unwrap();
    let opened = events[2].iter().find_map(|event| match *event {
        V1Event::TakerOpened {
            pos_id,
            owner: named,
            margin,
            swap,
            ..
        } if pos_id == taker && named == owner => Some((margin, swap)),
        _ => None,
    });
    // The event states the margin posted; the row stores it less the fee.
    let (posted, swap) = opened.unwrap();
    assert_eq!(posted.atoms(), 200_000_000);
    assert_eq!(
        i128::try_from(posted.atoms()).unwrap() - swap.total_fee.atoms(),
        199_392_201
    );
    let [V1Event::TakerAdjusted(adjusted)] = events[3][..] else {
        panic!("an adjustment alone: {:?}", events[3]);
    };
    assert_eq!(adjusted.position.margin.atoms(), 249_391_265);
    assert_eq!(adjusted.pos_id, taker);
    for row in &events[4..] {
        let closed = row
            .iter()
            .find_map(|event| match *event {
                V1Event::TakerClosed(change) => Some(change),
                _ => None,
            })
            .unwrap();
        assert!(row.iter().any(|event| matches!(
            *event,
            V1Event::PositionOwnerUpdated { pos_id, old_owner, new_owner }
                if pos_id == closed.pos_id && old_owner == closed.owner && new_owner.is_zero()
        )));
        assert!(closed.position.perp.atoms() == 0, "a close leaves no perp");
    }
}

#[test]
fn maker_adjust_and_close_report_margin() {
    let perp = Address::repeat_byte(1);
    let pos_id = U256::from(42);
    let adjusted = b256!("867c59df8ef3ea10a16a572ab85d718d1972f7feabfe847d83d818e60929ca1e");
    let closed = b256!("181a101fe3eb4e5adcaea5a4409bc933dd26341a7c7179252d17b863b99fa671");
    let converted = b256!("5dfddc3ff94e76acf24a54b00d5a855ffd7704f0f7ff0eb2cb54f65df66bc8cc");
    for (topic, expected) in [(adjusted, 19), (closed, 0), (converted, 27)] {
        let mut words = [0_u8; 320];
        words[191] = expected;
        let mut input = json!({
            "transactionHash": B256::ZERO, "from": perp, "to": perp,
            "logs": [{"address": perp, "topics": [topic, B256::from(pos_id), B256::ZERO],
                      "data": alloy::hex::encode_prefixed(words)}]
        });
        let row = receipt(input.clone());
        let margin = if topic == adjusted {
            let mut second = input["logs"][0].clone();
            second["topics"][1] = json!(B256::from(U256::from(43)));
            second["topics"][2] = json!(perp.into_word());
            input["logs"].as_array_mut().unwrap().push(second);
            let trade = parse_v1_receipt_for::<Perp::MakerAdjusted>(
                &receipt(input.clone()),
                direct(perp),
                None,
                Some(perp),
            )
            .unwrap();
            assert_eq!(trade.pos_id, U256::from(43));
            trade.margin
        } else {
            match parse_maker_exit(&row, direct(perp), pos_id, None).unwrap() {
                MakerExit::Closed(trade) if topic == closed => trade.margin,
                MakerExit::Converted(trade) if topic == converted => trade.margin,
                _ => panic!("wrong maker exit"),
            }
        };
        assert_eq!(margin.unwrap().atoms(), u128::from(expected));
        input["logs"][0]["data"] = json!("0xff");
        let invalid =
            parse_v1_receipt::<Perp::MakerAdjusted>(&receipt(input.clone()), direct(perp), None);
        if topic == adjusted {
            let error = invalid.err().unwrap();
            assert!(matches!(
                error,
                PerpCityError::Contract(ContractError::MinedEventInvalid { .. })
            ));
            assert_eq!(error.tx_hash(), Some(B256::ZERO));
        }
        input["status"] = json!("0x0");
        let error = parse_v1_receipt::<Perp::MakerClosed>(&receipt(input), direct(perp), None)
            .err()
            .unwrap();
        assert!(matches!(
            error,
            PerpCityError::Transaction(perpcity_sdk::TransactionError::Reverted { .. })
        ));
        assert_eq!(error.tx_hash(), Some(B256::ZERO));
    }
}

const MARKET: Address = Address::repeat_byte(0x11);
const CONTROLLER: Address = Address::repeat_byte(0xc7);
const USDC: Address = Address::repeat_byte(0x22);
const ALICE: Address = Address::repeat_byte(0x0a);
const KEEPER: Address = Address::repeat_byte(0x0b);
/// The market, its USDC, and the controller verified as its own.
const BOUND: V1Emitters = V1Emitters::new(MARKET, USDC, Some(CONTROLLER));

fn log_of<E: SolEvent>(address: Address, event: &E) -> Value {
    let data = event.encode_log_data();
    json!({"address": address, "topics": data.topics(), "data": data.data})
}

fn receipt_of(logs: Vec<Value>) -> TransactionReceipt {
    receipt(json!({
        "transactionHash": B256::repeat_byte(0x5e), "from": ALICE, "to": MARKET, "logs": logs,
    }))
}

#[test]
fn a_recognized_event_requires_the_exact_abi_shape() {
    let canonical = log_of(CONTROLLER, &WithdrawalController::ReleasesPaused {});
    assert!(matches!(
        decode_v1_controller_log(&receipt_of(vec![canonical.clone()]).inner.logs()[0]),
        Ok(Some(V1Event::ReleasesPaused))
    ));

    let mut extra_data = canonical.clone();
    extra_data["data"] = json!(B256::ZERO);
    let mut extra_topic = canonical;
    extra_topic["topics"]
        .as_array_mut()
        .unwrap()
        .push(json!(B256::ZERO));
    for malformed in [extra_data, extra_topic] {
        assert!(decode_v1_controller_log(&receipt_of(vec![malformed]).inner.logs()[0]).is_err());
    }
}

fn margin_out(amount: i128, total: u128) -> Value {
    log_of(
        MARKET,
        &Perp::MarginTransferred {
            marginDelta: -amount,
            totalMargin: total,
        },
    )
}

fn usdc_sent(to: Address, value: u64) -> Value {
    log_of(
        USDC,
        &IERC20::Transfer {
            from: MARKET,
            to,
            value: U256::from(value),
        },
    )
}

fn haircut(original: u64, fee: u64) -> Value {
    log_of(
        MARKET,
        &Perp::LossSocialized {
            originalAmount: U256::from(original),
            feeCharged: U256::from(fee),
            badDebtAfter: 0,
        },
    )
}

fn instant(recipient: Address, amount: u128) -> Value {
    log_of(
        CONTROLLER,
        &WithdrawalController::InstantPayout {
            recipient,
            amount,
            availableAfter: 95,
        },
    )
}

fn claim(id: u64, recipient: Address, amount: u128) -> Value {
    log_of(
        CONTROLLER,
        &WithdrawalController::ClaimCreated {
            claimId: U256::from(id),
            recipient,
            amount,
        },
    )
}

fn payouts(logs: Vec<Value>) -> Vec<V1Payout> {
    parse_v1_payouts(&receipt_of(logs), BOUND).unwrap()
}

fn shape(payout: &V1Payout) -> (u128, u128, u128, Option<Address>) {
    (
        payout.gross().atoms(),
        payout.haircut().atoms(),
        payout.net().atoms(),
        payout.recipient(),
    )
}

#[test]
fn rotations_take_effect_at_the_exact_log_in_a_batched_receipt() {
    let next = Address::repeat_byte(0x33);
    let mut second = claim(1, KEEPER, 7);
    second["address"] = json!(next);
    let results = payouts(vec![
        claim(1, ALICE, 5),
        usdc_sent(CONTROLLER, 5),
        margin_out(5, 95),
        log_of(MARKET, &Perp::SetWithdrawalController { controller: next }),
        second,
        usdc_sent(next, 7),
        margin_out(7, 88),
        log_of(
            MARKET,
            &Perp::SetWithdrawalController {
                controller: Address::ZERO,
            },
        ),
        usdc_sent(ALICE, 3),
        margin_out(3, 85),
    ]);
    assert_eq!(results.len(), 3);
    for (payout, controller) in results.iter().zip([CONTROLLER, next]) {
        assert_eq!(
            payout.settlement(),
            V1Settlement::Escrowed {
                controller,
                claim_id: U256::from(1)
            }
        );
    }
    assert_eq!(results[2].settlement(), V1Settlement::Direct);
}

#[test]
fn a_payout_refuses_duplicate_and_malformed_market_transfers() {
    let transfer = usdc_sent(ALICE, 5);
    let mut extra = transfer.clone();
    extra["topics"]
        .as_array_mut()
        .unwrap()
        .push(json!(B256::ZERO));
    let mut missing = transfer.clone();
    missing["topics"].as_array_mut().unwrap().pop();
    for invalid in [extra, missing, transfer.clone()] {
        let receipt = receipt_of(vec![invalid, transfer.clone(), margin_out(5, 95)]);
        assert!(matches!(
            parse_v1_payouts(&receipt, direct(MARKET)),
            Err(PerpCityError::Contract(
                ContractError::MinedEventInvalid { .. }
            ))
        ));
    }
}

/// The three routes a payout leaves by, each read from the logs the
/// contract emits together: straight to the recipient with no controller,
/// through the controller at once, or escrowed as a claim after a haircut.
#[test]
fn a_payout_is_its_claim_its_haircut_and_its_route() {
    let paid_directly = parse_v1_payouts(
        &receipt_of(vec![usdc_sent(ALICE, 5), margin_out(5, 95)]),
        direct(MARKET),
    )
    .unwrap();
    assert_eq!(shape(&paid_directly[0]), (5, 0, 5, Some(ALICE)));
    assert_eq!(paid_directly[0].settlement(), V1Settlement::Direct);

    let paid = payouts(vec![
        instant(ALICE, 5),
        usdc_sent(ALICE, 5),
        margin_out(5, 95),
    ]);
    assert_eq!(shape(&paid[0]), (5, 0, 5, Some(ALICE)));
    assert!(matches!(
        paid[0].settlement(),
        V1Settlement::Instant { controller: CONTROLLER, available_after } if available_after.atoms() == 95
    ));

    let escrowed = payouts(vec![
        haircut(10, 2),
        claim(1, ALICE, 8),
        usdc_sent(CONTROLLER, 8),
        margin_out(10, 90),
    ]);
    assert_eq!(shape(&escrowed[0]), (10, 2, 8, Some(ALICE)));
    assert_eq!(
        escrowed[0].settlement(),
        V1Settlement::Escrowed {
            controller: CONTROLLER,
            claim_id: U256::from(1)
        }
    );

    // A haircut that takes the whole claim sends nothing and asks no one.
    let nothing = payouts(vec![haircut(10, 10), margin_out(10, 100)]);
    assert_eq!(shape(&nothing[0]), (10, 10, 0, None));
    assert_eq!(nothing[0].settlement(), V1Settlement::Direct);
}

/// A liquidation pays twice, in order; a fee collection is a payout with
/// no margin event; a swap's own haircut on its fees is no payout's.
#[test]
fn a_receipt_holds_each_payout_in_order_and_no_swap_s_haircut() {
    let liquidation = payouts(vec![
        instant(KEEPER, 3),
        usdc_sent(KEEPER, 3),
        margin_out(3, 97),
        claim(4, ALICE, 40),
        usdc_sent(CONTROLLER, 40),
        margin_out(40, 57),
    ]);
    assert_eq!(liquidation.len(), 2);
    assert_eq!(shape(&liquidation[0]), (3, 0, 3, Some(KEEPER)));
    assert_eq!(shape(&liquidation[1]), (40, 0, 40, Some(ALICE)));
    assert!(matches!(
        liquidation[1].settlement(),
        V1Settlement::Escrowed { claim_id, .. } if claim_id == U256::from(4)
    ));

    let fees = payouts(vec![
        instant(KEEPER, 7),
        usdc_sent(KEEPER, 7),
        log_of(
            MARKET,
            &Perp::ProtocolFeesCollected {
                amount: U256::from(7),
                recipient: KEEPER,
            },
        ),
    ]);
    assert_eq!(shape(&fees[0]), (7, 0, 7, Some(KEEPER)));

    // The swap cut its fees by 2 of 10; the withdrawal of 10 after it,
    // with the debt gone, was not cut.
    let swap_then_withdrawal = payouts(vec![
        haircut(10, 2),
        log_of(
            MARKET,
            &Perp::SwapFeesRemovedFromMargin {
                feeAmount: U256::from(8),
                totalMargin: 100,
            },
        ),
        instant(ALICE, 10),
        usdc_sent(ALICE, 10),
        margin_out(10, 90),
    ]);
    assert_eq!(shape(&swap_then_withdrawal[0]), (10, 0, 10, Some(ALICE)));

    // A deposit pays no one.
    assert!(payouts(vec![margin_out(-5, 105)]).is_empty());
}

/// A route or a transfer that does not carry the claim's net, a fully cut
/// claim's included, is a receipt the parser cannot explain: final, and
/// typed as such.
#[test]
fn a_route_for_another_amount_is_invalid() {
    for logs in [
        vec![
            claim(1, ALICE, 5),
            claim(2, ALICE, 5),
            usdc_sent(CONTROLLER, 5),
            margin_out(5, 95),
        ],
        vec![instant(ALICE, 4), usdc_sent(ALICE, 5), margin_out(5, 95)],
        vec![claim(1, ALICE, 8), usdc_sent(KEEPER, 8), margin_out(8, 92)],
        vec![usdc_sent(ALICE, 5), margin_out(5, 95)],
        vec![haircut(10, 10), usdc_sent(ALICE, 5), margin_out(10, 100)],
    ] {
        let err = parse_v1_payouts(&receipt_of(logs), BOUND).unwrap_err();
        assert!(
            matches!(
                &err,
                PerpCityError::Contract(ContractError::MinedEventInvalid { .. })
            ),
            "{err}"
        );
        assert!(!err.is_transient());
    }
}

/// A controller's event counts only from the controller the caller bound:
/// another contract in the transaction cannot claim a payout was escrowed
/// or paid, nor make the receipt unreadable with an amount of its own.
#[test]
fn a_route_from_an_unbound_controller_is_not_the_market_s() {
    let impostor = Address::repeat_byte(0xee);
    let forged = |event: Value| {
        let mut event = event;
        event["address"] = json!(impostor);
        event
    };
    for route in [forged(claim(1, KEEPER, 4)), forged(instant(KEEPER, 4))] {
        let logs = vec![
            instant(ALICE, 5),
            route,
            usdc_sent(ALICE, 5),
            margin_out(5, 95),
        ];
        let [payout] = &payouts(logs)[..] else {
            panic!("one payout");
        };
        assert_eq!(shape(payout), (5, 0, 5, Some(ALICE)));
        assert!(matches!(
            payout.settlement(),
            V1Settlement::Instant {
                controller: CONTROLLER,
                ..
            }
        ));
    }

    // When routing is disabled, an unrelated controller that happens
    // to be the USDC recipient is still a valid direct destination.
    let logs = vec![
        claim(1, ALICE, 4),
        usdc_sent(CONTROLLER, 5),
        margin_out(5, 95),
    ];
    let unbound = parse_v1_payouts(&receipt_of(logs), direct(MARKET)).unwrap();
    assert_eq!(shape(&unbound[0]), (5, 0, 5, Some(CONTROLLER)));
    assert_eq!(unbound[0].settlement(), V1Settlement::Direct);
}

/// A payout's net leaves the market in USDC, as the market's own transfer
/// of exactly the net. Another token's `Transfer` names no recipient, and a
/// net with no transfer, or a transfer of another amount or to someone the
/// claim does not name, is a receipt the parser cannot explain.
#[test]
fn a_net_is_the_market_s_usdc_transfer_of_it() {
    let other_token = |to: Address, value: u64| {
        let mut sent = usdc_sent(to, value);
        sent["address"] = json!(Address::repeat_byte(0x33));
        sent
    };
    let [payout] = &payouts(vec![
        instant(ALICE, 5),
        usdc_sent(ALICE, 5),
        other_token(KEEPER, 5),
        margin_out(5, 95),
    ])[..] else {
        panic!("one payout");
    };
    assert_eq!(payout.recipient(), Some(ALICE));

    let fees_to = |recipient: Address| {
        log_of(
            MARKET,
            &Perp::ProtocolFeesCollected {
                amount: U256::from(7),
                recipient,
            },
        )
    };
    for (emitters, logs) in [
        (direct(MARKET), vec![margin_out(5, 95)]),
        (
            direct(MARKET),
            vec![other_token(ALICE, 5), margin_out(5, 95)],
        ),
        (direct(MARKET), vec![usdc_sent(ALICE, 4), margin_out(5, 95)]),
        (direct(MARKET), vec![usdc_sent(ALICE, 7), fees_to(KEEPER)]),
        (
            BOUND,
            vec![
                claim(1, ALICE, 7),
                usdc_sent(CONTROLLER, 7),
                fees_to(KEEPER),
            ],
        ),
        (
            BOUND,
            vec![instant(ALICE, 5), usdc_sent(KEEPER, 5), margin_out(5, 95)],
        ),
    ] {
        let err = parse_v1_payouts(&receipt_of(logs), emitters).unwrap_err();
        assert!(
            matches!(
                &err,
                PerpCityError::Contract(ContractError::MinedEventInvalid { .. })
            ),
            "{err}"
        );
    }
}

/// A backstop indexes only its position, so an owner filter on one could
/// never match: it is refused before the receipt is read.
#[test]
fn an_owner_filter_on_a_backstop_is_refused() {
    let perp = Address::repeat_byte(0x11);
    let row = receipt(json!({
        "transactionHash": B256::ZERO, "from": perp, "to": perp, "logs": []
    }));
    let parsed =
        parse_v1_receipt_for::<Perp::TakerBackstopped>(&row, direct(perp), None, Some(perp));
    assert!(matches!(
        parsed,
        Err(PerpCityError::Validation(
            ValidationError::InvalidConfig { .. }
        ))
    ));
}
