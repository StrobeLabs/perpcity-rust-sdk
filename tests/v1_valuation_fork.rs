//! Integration test: single and batch previews after idle accrual.
//! The W11 market (`v1_fork`: a maker moved and reduced, a taker closed)
//! gains a second maker and a long and a short taker, then the clock runs
//! a minute and then an hour. Both read paths match the raw contract call.
//!
//! Requires `anvil` (from Foundry) and an Arbitrum Sepolia endpoint in
//! `SEPOLIA_FORK_URL` (default: the public RPC).
//!
//! ```bash
//! cargo test --test v1_valuation_fork -- --ignored --nocapture
//! ```

mod v1_fork;

use alloy::eips::BlockId;
use alloy::primitives::{I256, U256};
use alloy::providers::Provider;
use perpcity_sdk::contracts::v1::{IFees, OpenTakerParams, Perp};
use perpcity_sdk::convert::price_x96_to_f64;
use perpcity_sdk::math::position::{LiquidationMark, liquidation_price};
use perpcity_sdk::{ChainReader, HftTransport, Ratio, TransportConfig, UsdcDelta};
use serde_json::Value;

use v1_fork::{MAX_TOTAL_FEE, SepoliaFork, TAKER_MARGIN, V1Fork};

#[tokio::test]
#[ignore] // Requires `anvil` and an Arbitrum Sepolia endpoint.
async fn previews_match_the_contract_after_idle_accrual() {
    let fork = SepoliaFork::start().await;
    let mut w = V1Fork::new(&fork);
    let m = w.build_w11_market().await;
    w.open_maker(m.perp).await;
    let long = w.open_taker_sized(m.perp, 400_000).await;
    // A short's `amt1Limit` is the least USDC it takes.
    let short = OpenTakerParams {
        holder: w.me,
        margin: TAKER_MARGIN,
        perpDelta: I256::try_from(-100_000).unwrap(),
        amt1Limit: U256::ZERO,
        maxTotalFee: U256::from(MAX_TOTAL_FEE),
        deadline: w.deadline().await,
    };
    let perp = Perp::new(m.perp, w.provider.clone());
    w.send("open-short-taker", perp.openTaker(short)).await;

    let transport = HftTransport::new(
        TransportConfig::builder()
            .shared_endpoint(&fork.url)
            .build()
            .unwrap(),
    )
    .unwrap();
    let chain = ChainReader::arbitrum_sepolia(transport)
        .checked()
        .await
        .unwrap();
    let market = chain.market(m.perp);

    for seconds in [0, 60, 3_600] {
        if seconds > 0 {
            w.warp(seconds).await;
            let _: Value = w.provider.raw_request("evm_mine".into(), ()).await.unwrap();
        }
        let state = market.state_at_head().await.unwrap();
        let ids: Vec<U256> = (1..state.next_pos_id().await.unwrap())
            .map(U256::from)
            .collect();
        let previews = state.preview_positions(&ids).await;
        let mut open = 0;
        let block = BlockId::hash(state.block().hash);
        for (id, row) in ids.into_iter().zip(previews) {
            assert_eq!(row.pos_id, id);
            let preview = row.row.unwrap();
            assert_eq!(state.preview_position(id).await.unwrap(), preview);
            let owner = perp.positionOwner(id).block(block).call().await.unwrap();
            if owner.is_zero() {
                assert!(preview.is_none(), "{id} after {seconds}s");
                continue;
            }
            let raw = perp.previewPosition(id).block(block).call().await.unwrap();
            assert_eq!(preview, Some(raw), "{id} after {seconds}s");
            open += 1;
        }
        // Two makers and two takers; the closed taker has no row.
        assert_eq!(open, 4, "after {seconds}s");
    }

    for liquidatable in [false, true] {
        if liquidatable {
            w.push_index(
                "liquidation-index",
                m.verifier,
                m.beacon,
                U256::from(10u64) << 96,
            )
            .await;
        }
        let state = market.state_at_head().await.unwrap();
        let block = BlockId::hash(state.block().hash);
        let row = state.position(long).await.unwrap().unwrap();
        let preview = perp
            .previewPosition(long)
            .block(block)
            .call()
            .await
            .unwrap();
        let ratios = state.margin_ratios().await.unwrap();
        let fees = state.modules().await.unwrap().fees;
        let fee = IFees::new(fees, &w.provider)
            .liqFee()
            .block(block)
            .call()
            .await
            .unwrap();
        let estimate = liquidation_price(
            I256::try_from(row.perp.atoms()).unwrap(),
            I256::try_from(row.usd.atoms()).unwrap(),
            UsdcDelta::new(i128::try_from(preview.settledMargin).unwrap()).usdc(),
            ratios.taker.liquidation,
            Ratio::from_e6(u32::try_from(fee).unwrap()).unwrap(),
        );
        let LiquidationMark::Below(threshold) = estimate else {
            panic!("long liquidation threshold: {estimate:?}");
        };
        let mark = price_x96_to_f64(preview.markPrice).unwrap();
        assert_eq!(preview.liquidatable, liquidatable, "mark {mark}");
        assert_eq!(
            mark < threshold,
            preview.liquidatable,
            "mark {mark}, threshold {threshold}"
        );
    }
}
