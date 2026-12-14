//! Open a taker (long/short) position on PerpCity.
//!
//! Demonstrates the basic flow:
//! 1. Configure transport with RPC endpoints
//! 2. Initialize PerpClient with signer and deployments
//! 3. Sync nonce + refresh gas (required before first transaction)
//! 4. Ensure USDC approval
//! 5. Query market data (pool price, funding, OI)
//! 6. Open a long taker position
//! 7. Read the position state
//! 8. Close the position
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
//! cargo run --example open_position
//! ```

use std::env;

use alloy::primitives::utils::{ParseUnits, Unit};
use alloy::primitives::{Address, U256};
use alloy::signers::local::PrivateKeySigner;

use perpcity_sdk::{
    ARBITRUM_SEPOLIA_CHAIN_ID, ARBITRUM_SEPOLIA_USDC, ChainDeployments, ChainReader,
    ExactOpenTakerParams, HftTransport, MaxTotalFee, PerpClient, PerpDelta, Price, TransportConfig,
    Urgency, UsdcAtoms,
};

/// Load a hex-encoded private key from the environment.
fn load_signer() -> PrivateKeySigner {
    let key = env::var("PERPCITY_PRIVATE_KEY").expect(
        "PERPCITY_PRIVATE_KEY must be set. \
         Use a testnet key — never put real funds at risk in examples.",
    );
    key.parse::<PrivateKeySigner>()
        .expect("invalid private key hex")
}

/// The market's `Perp` contract, from the environment.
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
    // ── 1. Transport ────────────────────────────────────────────────
    dotenvy::dotenv().ok();
    let rpc_url =
        env::var("RPC_URL").unwrap_or_else(|_| "https://sepolia-rollup.arbitrum.io/rpc".into());

    let transport = HftTransport::new(
        TransportConfig::builder()
            .shared_endpoint(&rpc_url)
            .build()?,
    )?;

    // ── 2. Client ───────────────────────────────────────────────────
    let signer = load_signer();
    let perp = load_perp();

    let client = PerpClient::new(load_chain(transport).market(perp), signer);
    println!("PerpClient initialized for address: {}", client.address());

    // ── 3. Sync nonce + gas (required before any transaction) ──────
    client.sync_nonce().await?;
    client.chain().refresh_gas().await?;
    println!("Nonce synced, gas cache refreshed");

    // ── 4. USDC approval ────────────────────────────────────────────
    // Approve the Perp contract to spend our USDC.
    match client.ensure_approval(U256::from(100_000_000u64)).await? {
        Some(tx_hash) => println!("USDC approved, tx: {tx_hash}"),
        None => println!("USDC already approved"),
    }

    // ── 5. Query market data ────────────────────────────────────────
    let config = client.market().get_config().await?;
    println!("\n=== Market: {perp} ===");
    println!("  Pool price:      {:.6}", config.pool_price);
    println!("  Tick spacing:    {}", config.tick_spacing);
    println!(
        "  Max leverage:    {:.0}x",
        config.bounds.max_taker_leverage
    );
    println!("  Min margin:      {:.2} USDC", config.bounds.min_margin);
    println!(
        "  Maximum swap fee: {:.4}%",
        config.fees.max_swap_fee.fraction() * 100.0
    );

    let funding = client.market().get_funding_rate().await?;
    println!("  Daily funding:   {:.6}%", funding * 100.0);

    let oi = client.market().get_open_interest().await?;
    println!("  Long OI:         {:.2} perp", oi.long.perp());
    println!("  Short OI:        {:.2} perp", oi.short.perp());

    let balance = client.get_usdc_balance().await?;
    println!("\n  Wallet USDC:     {balance:.2}");

    // ── 6. Open a long taker position ───────────────────────────────
    // A buy's limit is the most USDC it may cost: here the pool price of
    // one perp (both tokens have six decimals) plus 5%. The fee bound is
    // sized for a swap of that volume at the market's rates.
    let margin = UsdcAtoms::new(10_000_000); // 10 USDC
    let size = PerpDelta::new(1_000_000); // 1 perp, positive = long
    // Scaled by 1.05 before the shift and rounded up, so the allowance is
    // at least one atom however small the price.
    let scaled = config.pool_price.x96() * U256::from(1_050_000u64);
    let cost_limit = UsdcAtoms::try_from((scaled + (U256::ONE << 96) - U256::ONE) >> 96)?;
    let fee = MaxTotalFee::ForVolume(cost_limit);
    println!("\nOpening LONG of {size} with {margin} margin...");

    let params = ExactOpenTakerParams {
        margin,
        perp_delta: size,
        amt1_limit: cost_limit,
    };

    let position_id = client
        .open_taker(client.address(), &params, fee, Urgency::Normal)
        .await?
        .pos_id;
    println!("Position opened! id: {position_id}");

    // ── 7. Read position state ──────────────────────────────────────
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

    // ── 8. Close position ───────────────────────────────────────────
    // Its perp amount is read and reversed to the atom.
    println!("\nClosing position...");
    // Refresh gas before sending another tx (in production, use a block subscription)
    client.chain().refresh_gas().await?;

    let closed = client
        .close_taker(position_id, None, fee, Urgency::Normal)
        .await?;

    println!("Position closed! tx: {}", closed.tx_hash);

    println!("\nDone.");
    Ok(())
}
