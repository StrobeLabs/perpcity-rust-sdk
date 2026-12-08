//! Integration test: a market rebuilt from its tape against the pinned
//! reads, on a fork. The W11 market (`v1_fork`: a maker moved and reduced,
//! a taker closed) gains two makers on one narrow band about the price; a
//! long crosses the band's top, a short crosses back down through both
//! bounds, and one of the makers then moves onto a range that keeps the
//! crossed lower bound. Every piece of state `MarketReplay` holds equals
//! its read at the head.
//!
//! Requires `anvil` (from Foundry) and an Arbitrum Sepolia endpoint in
//! `SEPOLIA_FORK_URL` (default: the public RPC).
//!
//! ```bash
//! cargo test --test v1_replay_fork -- --ignored --nocapture
//! ```

mod v1_fork;

use std::time::Duration;

use alloy::eips::BlockId;
use alloy::primitives::{I256, U256};
use alloy::providers::Provider;
use perpcity_sdk::contracts::v1::{MoveMakerParams, OpenMakerParams, OpenTakerParams, Perp};
use perpcity_sdk::events::{MarketEvent, V1Cumulatives, V1Event};
use perpcity_sdk::history::{MarketReplay, ReplayedKind};
use perpcity_sdk::{
    ChainReader, HftTransport, QuoteConstraints, StateAt, TransportConfig, align_tick_down,
    get_sqrt_ratio_at_tick,
};

use v1_fork::{MAKER_MARGIN, MAX_TOTAL_FEE, SepoliaFork, TAKER_MARGIN, V1Fork};

const BAND_LIQUIDITY: u128 = 20_000_000;

#[tokio::test]
#[ignore] // Requires `anvil` and an Arbitrum Sepolia endpoint.
async fn the_replayed_market_is_the_read_one() {
    let fork = SepoliaFork::start().await;
    let mut w = V1Fork::new(&fork);
    let from = w.provider.get_block_number().await.unwrap();
    let m = w.build_w11_market().await;
    let chain = chain_over(&fork).await;
    let market = chain.market(m.perp);
    let perp = Perp::new(m.perp, w.provider.clone());

    // ── Two makers on one band about the price ──
    let tick = market
        .state_at_head()
        .await
        .unwrap()
        .pool()
        .await
        .unwrap()
        .tick;
    let lower = align_tick_down(tick, 30) - 30;
    let upper = lower + 90;
    let mut band = Vec::new();
    for _ in 0..2 {
        let id = perp.nextPosId().call().await.unwrap();
        let open = OpenMakerParams {
            holder: w.me,
            margin: MAKER_MARGIN,
            tickLower: lower.try_into().unwrap(),
            tickUpper: upper.try_into().unwrap(),
            liquidity: BAND_LIQUIDITY,
            maxAmt0In: U256::MAX,
            maxAmt1In: U256::MAX,
            deadline: w.deadline().await,
        };
        w.send("open-band-maker", perp.openMaker(open)).await;
        band.push(id);
    }

    // ── A long through the band's top, a short back through both bounds ──
    for target in [upper + 15, lower - 15] {
        let pool = market.state_at_head().await.unwrap().pool().await.unwrap();
        let quote = pool
            .quote_to_price(
                get_sqrt_ratio_at_tick(target).unwrap(),
                QuoteConstraints::default(),
            )
            .unwrap();
        let size = quote.perp_delta.atoms();
        let open = OpenTakerParams {
            holder: w.me,
            margin: TAKER_MARGIN,
            perpDelta: I256::try_from(size).unwrap(),
            amt1Limit: if size > 0 { U256::MAX } else { U256::ZERO },
            maxTotalFee: U256::from(MAX_TOTAL_FEE),
            deadline: w.deadline().await,
        };
        w.warp(60).await;
        w.send("open-crossing-taker", perp.openTaker(open)).await;
    }

    let before = market.state_at_head().await.unwrap();
    let short_id = U256::from(before.next_pos_id().await.unwrap() - 1);
    let short = before.position(short_id).await.unwrap().unwrap();
    let rates = before.rates().await.unwrap();
    assert!(!rates.funding_per_day.is_zero());

    // ── One band maker moves up a tick; the other holds the lower bound ──
    w.warp(600).await;
    let shift = MoveMakerParams {
        posId: band[0],
        tickLower: lower.try_into().unwrap(),
        tickUpper: (upper + 30).try_into().unwrap(),
        liquidity: BAND_LIQUIDITY,
        removeAmt0Min: U256::ZERO,
        removeAmt1Min: U256::ZERO,
        addAmt0Max: U256::MAX,
        addAmt1Max: U256::MAX,
        marginDelta: 0,
        deadline: w.deadline().await,
    };
    w.send("move-band-maker", perp.moveMaker(shift)).await;

    // ── The tape from before the market, replayed ──
    let head = w.provider.get_block_number().await.unwrap();
    let tape = chain
        .history()
        .market_tape(
            &mut market.tape_addresses().await.unwrap(),
            from,
            Some(head),
        )
        .await
        .unwrap();
    let crossings = tape
        .iter()
        .filter(|row| matches!(row.event, MarketEvent::V1(V1Event::TicksCrossed { .. })))
        .count();
    assert!(crossings >= 2, "both takers cross the band: {crossings}");
    let mut replay = MarketReplay::default();
    for row in tape.iter() {
        replay.apply(row).unwrap();
    }

    let after = market.state_at(head).await.unwrap();
    let elapsed = Duration::from_secs(after.block().timestamp - rates.last_touch);
    let funding = rates.funding_per_day.over(elapsed, short.perp).unwrap();
    let preview = perp
        .previewPosition(short_id)
        .block(BlockId::hash(after.block().hash))
        .call()
        .await
        .unwrap();
    assert_eq!(
        funding.atoms(),
        i128::try_from(preview.pendingFunding).unwrap()
    );
    assert_reads(&replay, &after).await;
}

async fn assert_reads(replay: &MarketReplay, state: &StateAt) {
    assert_eq!(replay.solvency(), Some(state.solvency().await.unwrap()));
    assert_eq!(replay.rates(), Some(state.rates().await.unwrap()));
    assert_eq!(replay.emas(), Some(state.emas().await.unwrap()));
    let capacity = state.capacity().await.unwrap();
    assert_eq!(replay.capacity(), capacity.capacity);
    assert_eq!(replay.open_interest(), capacity.open_interest);
    assert_eq!(
        replay.close_capacity_x64(),
        state.physical_close_capacity_x64().await.unwrap()
    );
    let cumulatives = state.cumulatives().await.unwrap();
    assert_eq!(
        V1Cumulatives {
            lp_fee_growth: cumulatives.lp_fee_growth,
            ..replay.stated_cumulatives()
        },
        cumulatives
    );

    let pool = state.pool().await.unwrap();
    assert_eq!(replay.pool_price(), Some((pool.sqrt_price, pool.tick)));
    assert_eq!(replay.ticks(), &pool.ticks);
    assert_eq!(replay.pool_liquidity().unwrap(), pool.liquidity);

    let next = state.next_pos_id().await.unwrap();
    assert_eq!(replay.next_pos_id(), next);
    let ids: Vec<U256> = (1..next).map(U256::from).collect();
    let owners = state.owners(&ids).await;
    let stored = state.positions(&ids).await;
    let market = state.market();
    let perp = Perp::new(market.perp(), market.chain().provider());
    let block = BlockId::hash(state.block().hash);
    let mut open = 0;
    for (owner, stored) in owners.into_iter().zip(stored) {
        let id = stored.pos_id;
        let replayed = replay.position(id);
        match (stored.row.unwrap(), owner.row.unwrap()) {
            (Some(stored), Some(owner)) => {
                let replayed = replayed.unwrap_or_else(|| panic!("{id} is open"));
                assert_eq!(replayed.owner, owner, "{id}");
                assert_eq!(replayed.row, stored, "{id}");
                let maker = perp.makerDetails(id).block(block).call().await.unwrap();
                match replayed.kind {
                    ReplayedKind::Maker {
                        band,
                        funding,
                        funding_correction,
                    } => {
                        assert_eq!(band.liquidity.units(), maker.liquidity, "{id}");
                        assert_eq!(band.range.lower(), maker.tickLower.as_i32(), "{id}");
                        assert_eq!(band.range.upper(), maker.tickUpper.as_i32(), "{id}");
                        assert_eq!(funding.below.x96(), maker.lastCumlFunding.belowX96, "{id}");
                        assert_eq!(
                            funding.within_inventory.x192(),
                            maker.lastCumlFunding.withinInventoryX192,
                            "{id}"
                        );
                        assert_eq!(
                            funding_correction.x128(),
                            maker.lastFundingCorrectionX128,
                            "{id}"
                        );
                    }
                    ReplayedKind::Taker(replayed) => {
                        assert_eq!(maker.liquidity, 0, "{id}");
                        let taker = perp.takerDetails(id).block(block).call().await.unwrap();
                        assert_eq!(
                            replayed.util_payments.x96(),
                            taker.lastUtilPaymentsX96,
                            "{id}"
                        );
                        assert_eq!(
                            replayed.reserve_util_payments.x96(),
                            taker.lastReserveUtilPaymentsX96,
                            "{id}"
                        );
                    }
                }
                open += 1;
            }
            (None, None) => assert!(replayed.is_none(), "{id} is closed"),
            rows => panic!("{id}: {rows:?}"),
        }
    }
    // The W11 maker, the two band makers and the two crossing takers.
    assert_eq!(open, 5);
    assert_eq!(replay.positions().count(), open);
}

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
