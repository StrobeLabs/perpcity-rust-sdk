//! Minimal PerpCity quickstart on a `v1.0.0` market: open a long, close it,
//! and read how the close was paid.
//!
//! ```bash
//! # Set these in .env or export them:
//! export RPC_URL="https://sepolia-rollup.arbitrum.io/rpc"
//! export PERPCITY_PRIVATE_KEY="0x..."
//! export PERPCITY_PERP="0x..."
//! # optional:
//! export PERPCITY_USDC="0x..."   # defaults to Arbitrum Sepolia USDC
//! cargo run --release --example quickstart
//! ```

use alloy::primitives::{Address, U256};
use alloy::signers::local::PrivateKeySigner;
use perpcity_sdk::events::receipt::V1Settlement;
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

    // One chain reader per process, refused if the endpoint serves another
    // chain; the client is a signer on one market.
    let chain = ChainReader::new(
        transport,
        ChainDeployments {
            usdc,
            ..ChainDeployments::ARBITRUM_SEPOLIA
        },
        ARBITRUM_SEPOLIA_CHAIN_ID,
    )
    .checked()
    .await?;
    let client = PerpClient::new(chain.market(perp), signer);
    println!("connected to Arbitrum Sepolia");

    // -- Warm caches --
    client.sync_nonce().await?;
    client.chain().refresh_gas().await?;
    client.ensure_approval(U256::from(10_000_000u64)).await?;

    // -- Read market state --
    let config = client.market().get_config().await?;
    println!("pool price: {:.2}", config.pool_price);

    // -- Open a long of 1 perp with 10 USDC margin (perp_delta > 0 = long) --
    // A buy's limit is the most USDC it may cost: here the pool price of one
    // perp (both tokens have six decimals) plus 5%. The fee bound is sized
    // for a swap of that volume at the market's rates.
    // Scaled by 1.05 before the shift and rounded up, so the allowance is
    // at least one atom however small the price.
    let scaled = config.pool_price.x96() * U256::from(1_050_000u64);
    let cost_limit = UsdcAtoms::try_from((scaled + (U256::ONE << 96) - U256::ONE) >> 96)?;
    let fee = MaxTotalFee::ForVolume(cost_limit);
    let opened = client
        .open_taker(
            client.address(),
            &ExactOpenTakerParams {
                margin: UsdcAtoms::new(10_000_000),
                perp_delta: PerpDelta::new(1_000_000),
                amt1_limit: cost_limit,
            },
            fee,
            Urgency::Normal,
        )
        .await?;
    let pos_id = opened.pos_id;
    println!("opened position {pos_id} for {}", client.address());

    // -- Close it: its perp amount is read and reversed to the atom --
    client.chain().refresh_gas().await?;
    let closed = client
        .close_taker(pos_id, None, fee, Urgency::Normal)
        .await?;
    println!("closed: {}", closed.tx_hash);

    // -- The equity is a payout: paid at once, or escrowed in the market's
    // withdrawal controller as a claim to release after its challenge window.
    for payout in &closed.payouts {
        match payout.settlement() {
            V1Settlement::Escrowed {
                controller,
                claim_id,
            } => println!(
                "{} USDC atoms escrowed as claim {claim_id} at {controller}",
                payout.net().atoms()
            ),
            _ => println!("{} USDC atoms paid", payout.net().atoms()),
        }
    }

    Ok(())
}
