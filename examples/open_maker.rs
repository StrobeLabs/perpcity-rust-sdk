//! Open a maker (LP) position on PerpCity.
//!
//! Demonstrates the maker flow:
//! 1. Query the current pool price
//! 2. Calculate a ±5% price range centered around it
//! 3. Estimate liquidity for the desired margin
//! 4. Open the maker position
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
//! cargo run --example open_maker
//! ```

use alloy::primitives::{Address, U256};
use alloy::signers::local::PrivateKeySigner;
use perpcity_sdk::math::liquidity::estimate_liquidity;
use perpcity_sdk::math::tick::{align_tick_down, align_tick_up, price_to_tick};
use perpcity_sdk::*;
use std::env;

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.into())
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    let rpc_url = env_or("RPC_URL", "https://sepolia-rollup.arbitrum.io/rpc");

    // -- Connect --
    let transport = HftTransport::new(
        TransportConfig::builder()
            .shared_endpoint(&rpc_url)
            .build()?,
    )?;

    let signer: PrivateKeySigner = env::var("PERPCITY_PRIVATE_KEY")
        .expect("set PERPCITY_PRIVATE_KEY")
        .parse()
        .unwrap();

    let usdc = env::var("PERPCITY_USDC")
        .ok()
        .map(|s| s.parse::<Address>().expect("invalid PERPCITY_USDC address"))
        .unwrap_or(ARBITRUM_SEPOLIA_USDC);

    let perp: Address = env::var("PERPCITY_PERP")
        .expect("set PERPCITY_PERP")
        .parse()
        .unwrap();

    let chain = ChainReader::new(
        transport,
        ChainDeployments {
            usdc,
            ..ChainDeployments::ARBITRUM_SEPOLIA
        },
        ARBITRUM_SEPOLIA_CHAIN_ID,
    );
    let client = PerpClient::new(chain.market(perp), signer);

    // -- Warm caches --
    client.sync_nonce().await?;
    client.chain().refresh_gas().await?;
    client.ensure_approval(U256::from(100_000_000u64)).await?;

    // -- Read market state --
    let pool_price = client.market().get_pool_price().await?;
    println!("pool price: {pool_price:.2}");

    // -- Calculate tick range (±5% around the pool price) --
    let tick_spacing = constants::TICK_SPACING;
    let price_lower = pool_price * 0.95;
    let price_upper = pool_price * 1.05;

    let range = TickRange::new(
        align_tick_down(price_to_tick(price_lower)?, tick_spacing),
        align_tick_up(price_to_tick(price_upper)?, tick_spacing),
    )?;
    println!(
        "range: {price_lower:.2} – {price_upper:.2} (ticks {}..{})",
        range.lower(),
        range.upper()
    );

    // -- Estimate liquidity for 100 USDC margin --
    let margin = UsdcAtoms::new(100_000_000);
    // `estimate_liquidity` returns the depth the pool can hold or an error:
    // a size past `uint128` is not a large position, it is one no pool could
    // store, so there is nothing sensible to clamp it to.
    let liquidity = estimate_liquidity(&range, margin)?;
    println!("liquidity: {}", liquidity.units());

    // -- Open maker position, with no bound on either token paid in --
    let pos_id = client
        .open_maker(
            client.address(),
            &ExactOpenMakerParams {
                margin,
                range,
                liquidity,
                max_amt0_in: PerpAtoms::new(u128::MAX),
                max_amt1_in: UsdcAtoms::new(u128::MAX),
            },
            Urgency::Normal,
        )
        .await?
        .pos_id;
    println!("opened maker position {pos_id}");

    Ok(())
}
