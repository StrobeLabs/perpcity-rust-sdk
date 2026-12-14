//! Read a market's tape: everything the chain said about it, replayed
//! through the same decoder the live feed uses, with who owned each
//! position over time.
//!
//! Read-only: needs no private key. The market's addresses are read
//! first, since its logs decode by who emitted them.
//!
//! ```bash
//! export RPC_URL="https://sepolia-rollup.arbitrum.io/rpc"
//! export PERPCITY_PERP="0x..."
//! export PERPCITY_TAPE_FROM=486214447  # the block to read from
//! export PERPCITY_TAPE_LIMIT=50        # optional: rows to print, default 50
//! cargo run --release --example tape
//! ```
//!
//! To keep a tape as a file, record its raw logs with the `record` example
//! instead; a recording decodes offline and can be checked against the
//! chain later.

use std::env;

use alloy::primitives::Address;
use perpcity_sdk::history::OwnershipLog;
use perpcity_sdk::{ChainReader, HftTransport, TransportConfig};

#[tokio::main]
async fn main() -> perpcity_sdk::Result<()> {
    dotenvy::dotenv().ok();

    let rpc_url = env::var("RPC_URL").expect("set RPC_URL");
    let perp: Address = env::var("PERPCITY_PERP")
        .expect("set PERPCITY_PERP")
        .parse()
        .expect("invalid perp address");
    let from: u64 = env::var("PERPCITY_TAPE_FROM")
        .expect("set PERPCITY_TAPE_FROM")
        .parse()
        .expect("invalid block");
    let limit: usize = env::var("PERPCITY_TAPE_LIMIT")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(50);

    let transport = HftTransport::new(
        TransportConfig::builder()
            .shared_endpoint(&rpc_url)
            .build()?,
    )?;
    let chain = ChainReader::arbitrum_sepolia(transport).checked().await?;
    // The perp, its beacon, the pool and the withdrawal controller.
    let mut addresses = chain.market(perp).tape_addresses().await?;
    // The handle reads to the head minus its lag by default, and keeps the
    // provider's learned eth_getLogs width across calls. The scan advances
    // `addresses`, so a poller passes the same inventory to its next scan.
    let tape = chain
        .history()
        .market_tape(&mut addresses, from, None)
        .await?;

    println!("{} events of {perp}:", tape.len());
    for row in tape.iter().take(limit) {
        println!(
            "  block {:>12} log {:>3} ts {:>10}  {:?}",
            row.block_number, row.log_index, row.timestamp, row.event
        );
    }
    // The tape carries ownership: a position has one recorded owner,
    // changed only by a backstop.
    let owners = OwnershipLog::fold(&tape);
    println!(
        "{} positions changed owner in this window",
        owners.positions().count()
    );
    Ok(())
}
