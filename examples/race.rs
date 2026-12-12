//! End-to-end race benchmark for the PerpCity Rust SDK.
//!
//! Times every phase of a trade lifecycle against an Anvil fork.
//! Designed to run head-to-head with the Zig SDK's equivalent `race.zig`.
//!
//! ```bash
//! export RPC_URL="http://localhost:8545"          # Anvil
//! export PERPCITY_PRIVATE_KEY="ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
//! export PERPCITY_PERP="0x..."
//! # optional:
//! export PERPCITY_USDC="0x..."   # defaults to Arbitrum Sepolia USDC
//! export RACE_ITERATIONS="10"
//! cargo run --release --example race
//! ```

use std::env;
use std::time::Instant;

use alloy::primitives::{Address, U256};
use alloy::signers::local::PrivateKeySigner;

use perpcity_sdk::*;

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.into())
}

#[tokio::main]
async fn main() -> Result<()> {
    let rpc_url = env_or("RPC_URL", "http://localhost:8545");
    let iterations: usize = env_or("RACE_ITERATIONS", "10").parse().unwrap();

    let private_key = env::var("PERPCITY_PRIVATE_KEY").expect("set PERPCITY_PRIVATE_KEY");
    let perp: Address = env::var("PERPCITY_PERP")
        .expect("set PERPCITY_PERP")
        .parse()
        .unwrap();
    let usdc = env::var("PERPCITY_USDC")
        .ok()
        .map(|s| s.parse::<Address>().expect("invalid PERPCITY_USDC address"))
        .unwrap_or(ARBITRUM_SEPOLIA_USDC);

    let mut phase_times: Vec<(&str, f64)> = Vec::new();
    let race_start = Instant::now();

    // ── Phase: init ──────────────────────────────────────────────────
    let t = Instant::now();
    let transport = HftTransport::new(
        TransportConfig::builder()
            .shared_endpoint(&rpc_url)
            .build()?,
    )?;
    let signer: PrivateKeySigner = private_key.parse().unwrap();
    let chain = ChainReader::new(
        transport,
        ChainDeployments {
            usdc,
            ..ChainDeployments::ARBITRUM_SEPOLIA
        },
        ARBITRUM_SEPOLIA_CHAIN_ID,
    );
    let client = PerpClient::new(chain.market(perp), signer);
    phase_times.push(("init", ms(t)));

    // ── Phase: sync_nonce ────────────────────────────────────────────
    let t = Instant::now();
    client.sync_nonce().await?;
    phase_times.push(("sync_nonce", ms(t)));

    // ── Phase: refresh_gas ───────────────────────────────────────────
    let t = Instant::now();
    client.chain().refresh_gas().await?;
    phase_times.push(("refresh_gas", ms(t)));

    // ── Phase: ensure_approval ───────────────────────────────────────
    let margin = UsdcAtoms::new(10_000_000);
    let allowance = U256::from(margin.atoms()) * U256::from(iterations);
    let t = Instant::now();
    client.ensure_approval(allowance).await?;
    phase_times.push(("ensure_approval", ms(t)));

    // ── Phase: read_state ────────────────────────────────────────────
    let t = Instant::now();
    let config = client.market().get_config().await?;
    phase_times.push(("read_state", ms(t)));

    // A long of 1 perp: its limit is the most USDC it may cost, the pool
    // price of one perp plus 5%, and the fee bound is sized for that volume.
    // Scaled by 1.05 before the shift and rounded up, so the cost limit is
    // at least one atom however small the price.
    let scaled = config.pool_price.x96() * U256::from(1_050_000u64);
    let cost_limit = UsdcAtoms::try_from((scaled + (U256::ONE << 96) - U256::ONE) >> 96)?;
    let params = ExactOpenTakerParams {
        margin,
        perp_delta: PerpDelta::new(1_000_000),
        amt1_limit: cost_limit,
    };

    // ── Trade iterations ─────────────────────────────────────────────
    let mut trade_times_ms: Vec<f64> = Vec::with_capacity(iterations);
    let mut reverts = 0usize;

    for i in 0..iterations {
        // Refresh gas every iteration to keep cache warm (mimics real HFT)
        if i > 0 {
            client.chain().refresh_gas().await?;
        }
        // Re-sync nonce after reverts (reverted txs still consume the nonce on Anvil)
        if i > 0 && reverts > 0 {
            client.sync_nonce().await?;
        }

        let t = Instant::now();
        let result = client
            .open_taker(
                client.address(),
                &params,
                MaxTotalFee::ForVolume(cost_limit),
                Urgency::Normal,
            )
            .await;
        let elapsed = ms(t);
        trade_times_ms.push(elapsed);

        match &result {
            Ok(result) => {
                let pos_id = result.pos_id;
                if i == 0 {
                    eprintln!("  trade[0] (cold): {elapsed:.2}ms  pos_id={pos_id}");
                }
            }
            Err(e) => {
                reverts += 1;
                if i == 0 {
                    eprintln!("  trade[0] (cold, REVERTED): {elapsed:.2}ms  err={e}");
                }
            }
        }
    }

    if reverts > 0 {
        eprintln!(
            "  note: {reverts}/{iterations} trades reverted (timing still valid — full round-trip measured)"
        );
    }

    let total_ms = ms(race_start);

    // ── Compute stats ────────────────────────────────────────────────
    let cold_trade = trade_times_ms[0];
    let warm_trades: &[f64] = if trade_times_ms.len() > 1 {
        &trade_times_ms[1..]
    } else {
        &trade_times_ms
    };
    let warm_avg = warm_trades.iter().sum::<f64>() / warm_trades.len() as f64;
    let warm_min = warm_trades.iter().cloned().fold(f64::INFINITY, f64::min);
    let warm_max = warm_trades.iter().cloned().fold(0.0f64, f64::max);

    let mut sorted = warm_trades.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let warm_p50 = sorted[sorted.len() / 2];
    let warm_p95 = sorted[(sorted.len() as f64 * 0.95) as usize];

    // ── Output JSON ──────────────────────────────────────────────────
    println!("{{");
    println!("  \"sdk\": \"rust\",");
    println!("  \"iterations\": {iterations},");
    println!("  \"total_ms\": {total_ms:.2},");

    println!("  \"phases\": {{");
    for (i, (name, time)) in phase_times.iter().enumerate() {
        let comma = if i < phase_times.len() - 1 { "," } else { "" };
        println!("    \"{name}\": {time:.2}{comma}");
    }
    println!("  }},");

    println!("  \"trades\": {{");
    println!("    \"cold_ms\": {cold_trade:.2},");
    println!("    \"warm_avg_ms\": {warm_avg:.2},");
    println!("    \"warm_min_ms\": {warm_min:.2},");
    println!("    \"warm_max_ms\": {warm_max:.2},");
    println!("    \"warm_p50_ms\": {warm_p50:.2},");
    println!("    \"warm_p95_ms\": {warm_p95:.2}");
    println!("  }},");

    println!(
        "  \"all_trades_ms\": [{}]",
        trade_times_ms
            .iter()
            .map(|t| format!("{t:.2}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!("}}");

    Ok(())
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_nanos() as f64 / 1_000_000.0
}
