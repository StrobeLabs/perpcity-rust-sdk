//! A `v1.0.0` market's whole record, and its payouts, on an Anvil fork of
//! Arbitrum Sepolia: every log the W11 market and its withdrawal
//! controller emitted decodes, custody folds from it, the controller and
//! the authorities read as the chain states them, and a close that is
//! escrowed is reported as such, read as a claim and released.
//!
//! ```bash
//! cargo test --test v1_tape_fork -- --ignored --nocapture
//! ```

mod v1_fork;

use alloy::eips::BlockId;
use alloy::primitives::{U256, aliases::U48};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use perpcity_sdk::contracts::v1::{Perp, WithdrawalConfig, WithdrawalController};
use perpcity_sdk::events::receipt::V1Settlement;
use perpcity_sdk::events::{MarketEvent, V1Event};
use perpcity_sdk::history::OwnershipLog;
use serde_json::Value;

use perpcity_sdk::{
    ChainReader, ClaimStatus, ExactAdjustTakerParams, ExactOpenTakerParams, HftTransport,
    MaxTotalFee, PerpCityError, PerpClient, PerpDelta, TransactionError, TransportConfig, Urgency,
    UsdcAtoms, UsdcDelta,
};

use v1_fork::{SepoliaFork, V1Fork};

async fn chain_over(fork: &SepoliaFork) -> ChainReader {
    let transport = HftTransport::new(
        TransportConfig::builder()
            .shared_endpoint(&fork.url)
            .build()
            .unwrap(),
    )
    .unwrap();
    ChainReader::arbitrum_sepolia(transport)
        .checked()
        .await
        .unwrap()
}

#[tokio::test]
#[ignore] // Requires `anvil` and an Arbitrum Sepolia endpoint.
async fn the_v1_record_decodes_whole_and_reads_as_the_chain_states_it() {
    let fork = SepoliaFork::start().await;
    let mut w = V1Fork::new(&fork);
    let from = w.provider.get_block_number().await.unwrap();
    let m = w.build_w11_market().await;
    let head = w.provider.get_block_number().await.unwrap();
    let chain = chain_over(&fork).await;
    let market = chain.market(m.perp);

    // ── The addresses: the controller beside the beacon ──
    let mut addresses = market.tape_addresses().await.unwrap();
    assert_eq!(addresses.beacon, m.beacon);
    assert_eq!(addresses.withdrawal_controller, Some(m.controller));

    // ── The tape: every log of the market and its controller is a row ──
    let history = chain.history();
    let tape = history
        .market_tape(&mut addresses, from, Some(head))
        .await
        .unwrap();
    assert_eq!(history.stats().undecodable, 0, "no gap in the record");
    let own = Filter::new()
        .address(vec![m.perp, m.controller])
        .from_block(from)
        .to_block(head);
    let raw = w.provider.get_logs(&own).await.unwrap();
    let rows: Vec<V1Event> = tape
        .iter()
        .filter_map(|row| match row.event {
            MarketEvent::V1(event) => Some(event),
            _ => None,
        })
        .collect();
    assert_eq!(rows.len(), raw.len(), "one row per log, none skipped");
    println!("{} v1 rows of {} tape rows", rows.len(), tape.len());
    let has = |wanted: fn(&V1Event) -> bool| rows.iter().any(wanted);
    assert!(has(|e| matches!(e, V1Event::ControllerInitialized { .. })));
    assert!(has(|e| matches!(e, V1Event::MakerOpened { .. })));
    assert!(has(|e| matches!(e, V1Event::TakerOpened { .. })));
    assert!(has(|e| matches!(e, V1Event::TakerClosed(_))));
    assert!(has(|e| matches!(e, V1Event::MakerMoved { .. })));
    assert!(has(|e| matches!(e, V1Event::MakerAdjusted(_))));
    assert!(has(|e| matches!(e, V1Event::RatesAndEmasRefreshed { .. })));
    assert!(has(|e| matches!(e, V1Event::TickInitialized { .. })));
    assert!(has(|e| matches!(e, V1Event::InstantPayout { .. })));
    // The beacon printed index #1 before the market existed: that print was
    // not yet the market's, so only the print after creation is on its tape.
    assert_eq!(
        tape.prints().count(),
        1,
        "the beacon's print while it served the market"
    );
    assert!(
        tape.iter()
            .any(|row| matches!(row.event, MarketEvent::ModifyLiquidity { .. }))
    );
    assert_eq!(tape.swaps().count(), 2, "the taker's open and its close");

    // ── Custody: the maker is the wallet's, the closed taker no one's ──
    let custody = OwnershipLog::fold(&tape);
    assert_eq!(custody.holder(m.maker_id), Some(w.me));
    assert_eq!(custody.holder(m.taker_id), None);
    assert_eq!(custody.latest_owner(m.taker_id), Some(w.me));

    // ── The controller and the authorities, against the raw views ──
    let v1 = market;
    let state = v1.state_at_head().await.unwrap();
    assert_eq!(
        state.withdrawal_controller().await.unwrap(),
        Some(m.controller)
    );
    let controller = state
        .withdrawal_controller_state(m.controller)
        .await
        .unwrap();
    assert_eq!(controller.challenge_window, 86_400);
    assert_eq!(controller.rate_limit.capacity.atoms(), u128::MAX);
    assert!(!controller.releases_paused);
    assert_eq!(controller.next_claim_id, U256::from(1), "nothing escrowed");
    assert_eq!(controller.total_reserved, U256::ZERO);
    assert_eq!(
        state.claim(m.controller, U256::from(1)).await.unwrap(),
        None
    );
    let authority = state.authority().await.unwrap();
    assert_eq!(authority.owner, w.me);
    assert_eq!(authority.withdrawal_controller, Some(m.controller));
    assert!(!authority.upgrades_abdicated);
    let raw_perp = Perp::new(m.perp, &w.provider);
    assert_eq!(
        authority.governor,
        raw_perp.governor().call().await.unwrap()
    );
    assert_eq!(
        state.implementation().await.unwrap(),
        v1_fork::PERP_IMPLEMENTATION,
        "the proxy's ERC-1967 slot"
    );
    let fund = raw_perp.feeFund().call().await.unwrap();
    let read = state.fee_fund().await.unwrap();
    assert_eq!(
        (
            read.insurance.atoms(),
            read.creator_fees.atoms(),
            read.protocol_fees.atoms()
        ),
        (
            fund.insurance.to::<u128>(),
            fund.creatorFees.to::<u128>(),
            fund.protocolFees.to::<u128>()
        )
    );
}

#[tokio::test]
#[ignore] // Requires `anvil` and an Arbitrum Sepolia endpoint.
async fn an_escrowed_close_is_reported_read_and_released() {
    const WINDOW: u64 = 3_600;
    let fork = SepoliaFork::start().await;
    let mut w = V1Fork::new(&fork);
    w.check_deploy().await;
    w.mint_usdc().await;
    let verifier = w.create_verifier().await;
    let beacon = w.create_beacon(verifier).await;
    w.bind(verifier, beacon).await;
    w.push_index("update-1", verifier, beacon, v1_fork::index_1())
        .await;
    // A small withdrawal fits the bucket and the full close is escrowed.
    let config = WithdrawalConfig {
        capacity: 1_000_000,
        refillPerSecond: 13,
        challengeWindow: U48::from(WINDOW),
    };
    let perp = w.create_perp_with(beacon, config).await;
    w.approve_usdc(perp).await;
    w.open_maker(perp).await;

    let chain = chain_over(&fork).await;
    let client = PerpClient::new(chain.market(perp), w.signer.clone());
    client.sync_nonce().await.unwrap();

    // ── Open and close a taker through the SDK ──
    let pool = client
        .market()
        .state_at_head()
        .await
        .unwrap()
        .pool()
        .await
        .unwrap();
    let quote = pool
        .quote_perp(PerpDelta::new(v1_fork::TAKER_SIZE.into()))
        .unwrap();
    let limit = quote.amt1_limit(100);
    let fee = MaxTotalFee::ForVolume(limit);
    client.chain().refresh_gas().await.unwrap();
    let opened = client
        .open_taker(
            w.me,
            &ExactOpenTakerParams {
                margin: UsdcAtoms::new(v1_fork::TAKER_MARGIN),
                perp_delta: PerpDelta::new(v1_fork::TAKER_SIZE.into()),
                amt1_limit: limit,
            },
            fee,
            Urgency::Normal,
        )
        .await
        .unwrap();
    assert!(opened.payouts.is_empty(), "an open pays no one");
    client.chain().refresh_gas().await.unwrap();
    client
        .adjust_taker(
            &ExactAdjustTakerParams {
                pos_id: opened.pos_id,
                margin_delta: UsdcDelta::new(-100_000),
                perp_delta: PerpDelta::ZERO,
                amt1_limit: UsdcAtoms::ZERO,
            },
            MaxTotalFee::Exact(UsdcAtoms::ZERO),
            false,
            Urgency::Normal,
        )
        .await
        .unwrap();
    check_refill_boundary(&w, &client).await;

    let before = w.usdc_balance(w.me).await;
    client.chain().refresh_gas().await.unwrap();
    let closed = client
        .close_taker(opened.pos_id, None, fee, Urgency::Normal)
        .await
        .unwrap();
    assert_eq!(
        w.usdc_balance(w.me).await,
        before,
        "the equity was escrowed, not paid"
    );

    // ── The payout: its gross, its net, and the claim it became ──
    let [payout] = closed.payouts[..] else {
        panic!("one payout: {:?}", closed.payouts);
    };
    println!("payout: {payout:?}");
    assert_eq!(payout.recipient(), Some(w.me));
    assert_eq!(payout.haircut(), UsdcAtoms::ZERO, "no bad debt");
    assert_eq!(
        closed.event.marginDelta, 0,
        "a close asks for no margin change: its equity is the payout"
    );
    assert_eq!(closed.event.margin, 0, "and leaves no margin behind");
    let V1Settlement::Escrowed {
        controller,
        claim_id,
    } = payout.settlement()
    else {
        panic!("escrowed: {:?}", payout.settlement());
    };

    let state = client.market().state_at_head().await.unwrap();
    assert_eq!(
        state.withdrawal_controller().await.unwrap(),
        Some(controller)
    );
    let claim = state.claim(controller, claim_id).await.unwrap().unwrap();
    assert_eq!(claim.status, ClaimStatus::Pending);
    assert_eq!(claim.recipient, w.me);
    assert_eq!(claim.current_amount, payout.net());
    assert_eq!(claim.original_amount, payout.gross(), "no haircut");
    let window = state.withdrawal_controller_state(controller).await.unwrap();
    assert_eq!(window.challenge_window, WINDOW);
    assert_eq!(window.total_reserved, U256::from(payout.net().atoms()));
    let ready_at = claim.ready_at(window.challenge_window);
    assert!(ready_at > state.block().timestamp);

    // ── Too early: the controller's own refusal, at the preflight ──
    client.chain().refresh_gas().await.unwrap();
    let early = client
        .release_claim(controller, claim_id, Urgency::Normal)
        .await
        .unwrap_err();
    assert!(
        matches!(
            &early,
            PerpCityError::Transaction(e) if e.is_revert::<WithdrawalController::ClaimNotReady>()
        ),
        "{early}"
    );
    assert!(matches!(
        early,
        PerpCityError::Transaction(TransactionError::SimulationReverted { .. })
    ));

    // ── After the window: released to the claim's recipient ──
    // The next block is a window later; mine it, so the release's preflight
    // at the head sees a matured claim. The SDK holds the wallet's nonce
    // from here, so the block is mined empty rather than by a harness send.
    w.warp(WINDOW).await;
    let _: Value = w.provider.raw_request("evm_mine".into(), ()).await.unwrap();
    client.chain().refresh_gas().await.unwrap();
    let released = client
        .release_claim(controller, claim_id, Urgency::Normal)
        .await
        .unwrap();
    assert_eq!(released.claim_id, claim_id);
    assert_eq!(released.recipient, w.me);
    assert_eq!(released.amount, payout.net());
    assert_eq!(
        w.usdc_balance(w.me).await,
        before + U256::from(payout.net().atoms()),
        "paid on release"
    );
    let after = client.market().state_at_head().await.unwrap();
    assert_eq!(
        after
            .claim(controller, claim_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ClaimStatus::Completed
    );
}

/// Read a depleted live bucket and test both sides of the predicted
/// threshold at the same later block.
async fn check_refill_boundary(w: &V1Fork, client: &PerpClient) {
    let market = client.market();
    let before = market.state_at_head().await.unwrap();
    let controller = before.withdrawal_controller().await.unwrap().unwrap();
    let bucket = before
        .withdrawal_controller_state(controller)
        .await
        .unwrap()
        .rate_limit;
    assert!(bucket.available < bucket.capacity);
    w.warp(60).await;
    let _: Value = w.provider.raw_request("evm_mine".into(), ()).await.unwrap();
    let after = market.state_at_head().await.unwrap();
    let available = bucket.available_at(after.block().timestamp);
    assert!(available > bucket.available && available < bucket.capacity);

    let raw = WithdrawalController::new(controller, &w.provider);
    for (amount, instant) in [(available.atoms(), true), (available.atoms() + 1, false)] {
        assert_eq!(
            raw.requestPayout(w.me, amount)
                .from(market.perp())
                .block(BlockId::hash(after.block().hash))
                .call()
                .await
                .unwrap(),
            instant,
            "{amount} atoms at the refill boundary",
        );
    }
}
