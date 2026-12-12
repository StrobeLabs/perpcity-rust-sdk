//! Maker (LP) position with tick range on PerpCity.
//!
//! Demonstrates the maker flow:
//! 1. Query the current pool price and market config
//! 2. Calculate a price range centered around it
//! 3. Estimate liquidity for the desired margin and range
//! 4. Open a maker position
//! 5. Read the raw position state
//! 6. Close it
//!
//! Maker positions provide liquidity in a price range (like Uniswap V3 LP).
//! They earn LP fees from taker trades that cross through their range, but
//! face impermanent loss if the price moves outside the range.
//!
//! # Running
//!
//! ```bash
//! # Set these in .env or export them:
//! export RPC_URL="https://sepolia-rollup.arbitrum.io/rpc"
//! export PERPCITY_PRIVATE_KEY="0x..."
//! export PERPCITY_PERP="0x..."
//! # optional:
//! export PERPCITY_USDC="0x..."   # defaults to Arbitrum Sepolia USDC
//! cargo run --example market_maker
//! ```

use std::env;
use std::time::Duration;

use alloy::primitives::utils::{ParseUnits, Unit};
use alloy::primitives::{Address, U256};
use alloy::signers::local::PrivateKeySigner;

use perpcity_sdk::math::liquidity::estimate_liquidity;
use perpcity_sdk::math::tick::{align_tick_down, align_tick_up, price_to_tick};
use perpcity_sdk::{
    ARBITRUM_SEPOLIA_CHAIN_ID, ARBITRUM_SEPOLIA_USDC, ChainDeployments, ChainReader,
    ExactOpenMakerParams, HftTransport, PerpAtoms, PerpClient, Price, TickRange, TransportConfig,
    Urgency, UsdcAtoms,
};

/// How far above/below the current price to set the range, as a fraction.
/// 0.05 = ±5% → a 10% total range.
const RANGE_WIDTH_PCT: f64 = 0.05;

/// Margin to deposit (USDC).
const MARGIN_USDC: f64 = 100.0;

fn load_signer() -> PrivateKeySigner {
    env::var("PERPCITY_PRIVATE_KEY")
        .expect("PERPCITY_PRIVATE_KEY must be set")
        .parse::<PrivateKeySigner>()
        .expect("invalid private key hex")
}

fn load_perp() -> Address {
    env::var("PERPCITY_PERP")
        .expect("PERPCITY_PERP must be set")
        .parse()
        .expect("invalid PERPCITY_PERP address")
}

/// The chain reader, with the collateral token overridable for a
/// deployment that settles in something other than the preset's USDC.
fn load_chain(transport: HftTransport) -> ChainReader {
    let usdc = env::var("PERPCITY_USDC")
        .ok()
        .map(|s| s.parse::<Address>().expect("invalid PERPCITY_USDC address"))
        .unwrap_or(ARBITRUM_SEPOLIA_USDC);

    ChainReader::new(
        transport,
        ChainDeployments {
            usdc,
            ..ChainDeployments::ARBITRUM_SEPOLIA
        },
        ARBITRUM_SEPOLIA_CHAIN_ID,
    )
}

#[tokio::main]
async fn main() -> perpcity_sdk::Result<()> {
    dotenvy::dotenv().ok();
    let rpc_url =
        env::var("RPC_URL").unwrap_or_else(|_| "https://sepolia-rollup.arbitrum.io/rpc".into());
    let tick_spacing = perpcity_sdk::constants::TICK_SPACING;

    // ── Setup client ────────────────────────────────────────────────
    let transport = HftTransport::new(
        TransportConfig::builder()
            .shared_endpoint(&rpc_url)
            .build()?,
    )?;

    let client = PerpClient::new(load_chain(transport).market(load_perp()), load_signer());

    println!("Market Maker — address: {}", client.address());

    client.sync_nonce().await?;
    client.chain().refresh_gas().await?;

    // Ensure USDC approval
    client.ensure_approval(U256::from(200_000_000u64)).await?;

    // ── Query market state ──────────────────────────────────────────
    let pool_price = client.market().get_pool_price().await?;
    let config = client.market().get_config().await?;
    let balance = client.get_usdc_balance().await?;

    println!("\n=== Market State ===");
    println!("  Pool price:   {pool_price:.6}");
    println!("  Tick spacing: {tick_spacing}");
    println!(
        "  Maximum swap fee: {:.4}%",
        config.fees.max_swap_fee.fraction() * 100.0
    );
    println!("  Wallet USDC:  {balance:.2}");

    // ── Calculate tick range ────────────────────────────────────────
    //
    // Center a range around the current pool price, then align its ticks
    // to the pool's tick spacing.
    let price_lower = pool_price * (1.0 - RANGE_WIDTH_PCT);
    let price_upper = pool_price * (1.0 + RANGE_WIDTH_PCT);

    let raw_tick_lower = price_to_tick(price_lower)?;
    let raw_tick_upper = price_to_tick(price_upper)?;

    let tick_lower = align_tick_down(raw_tick_lower, tick_spacing);
    let tick_upper = align_tick_up(raw_tick_upper, tick_spacing);

    println!("\n=== Range Calculation ===");
    println!("  Range width:  ±{:.1}%", RANGE_WIDTH_PCT * 100.0);
    println!(
        "  Price lower:  {price_lower:.6}  →  tick {tick_lower} (aligned from {raw_tick_lower})"
    );
    println!(
        "  Price upper:  {price_upper:.6}  →  tick {tick_upper} (aligned from {raw_tick_upper})"
    );

    // ── Estimate liquidity ──────────────────────────────────────────
    //
    // Convert margin to 6-decimal scaled value for the liquidity formula.
    // The depth the pool can hold, or an error: a size past `uint128` is one
    // no pool could store, so there is nothing sensible to clamp it to.
    let range = TickRange::new(tick_lower, tick_upper)?;
    let margin = UsdcAtoms::try_from(MARGIN_USDC)?;
    let liquidity = estimate_liquidity(&range, margin)?;

    println!("\n=== Liquidity Estimate ===");
    println!("  Margin:       {MARGIN_USDC:.2} USDC");
    println!("  Liquidity:    {}", liquidity.units());

    // ── Open maker position ─────────────────────────────────────────
    println!("\nOpening maker position...");

    let params = ExactOpenMakerParams {
        margin,
        range,
        liquidity,
        max_amt0_in: PerpAtoms::new(u128::MAX), // no limit on the perp paid in
        max_amt1_in: UsdcAtoms::new(u128::MAX), // no limit on the USDC paid in
    };

    let position_id = client
        .open_maker(client.address(), &params, Urgency::Normal)
        .await?
        .pos_id;
    println!("Maker position opened! id: {position_id}");

    // ── Read position state ─────────────────────────────────────────
    let state = client.market().state_at_head().await?;
    if let Some(preview) = state.preview_position(position_id).await? {
        println!("\n=== Position {position_id} ===");
        println!(
            "  Mark (USDC):           {}",
            Price::from_x96(preview.markPrice)
        );
        println!(
            "  Settled margin (USDC): {}",
            ParseUnits::from(preview.settledMargin).format_units(Unit::MWEI)
        );
        println!(
            "  Equity (USDC):         {}",
            ParseUnits::from(preview.equity).format_units(Unit::MWEI)
        );
        println!(
            "  Unrealized PnL (USDC): {}",
            ParseUnits::from(preview.unrealizedPnl).format_units(Unit::MWEI)
        );
        println!("  Liquidatable:          {}", preview.liquidatable);
    }

    // ── Simulated monitoring loop ───────────────────────────────────
    //
    // In production, you'd subscribe to new blocks via WebSocket and
    // refresh state on each block. Here we just poll the pool price a few times.
    println!("\nMonitoring for 5 seconds...");
    for i in 1..=5 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Invalidate fast cache to get fresh prices
        client.chain().invalidate_fast_cache();
        let pool_price = client.market().get_pool_price().await?;
        println!("  [{i}/5] pool price={pool_price:.6}");
    }

    // ── Close the position ──────────────────────────────────────────
    client.chain().refresh_gas().await?;
    let exit = client.close_maker(position_id, Urgency::Normal).await?;
    println!("\nClosed: {exit:?}");
    Ok(())
}
