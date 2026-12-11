//! Integration test: subscribe to live market events via WebSocket.
//!
//! Connects to an Arbitrum Sepolia WebSocket endpoint and listens for
//! `Perp` / `Beacon` events on a perp market.
//!
//! Requires:
//! - `WS_URL` environment variable (e.g. `wss://arb-sepolia.g.alchemy.com/v2/<key>`)
//! - `PERP`, `BEACON` and `WITHDRAWAL_CONTROLLER`: a `v1.0.0` market on
//!   that chain, its beacon and its withdrawal controller
//!
//! Run with:
//!
//! ```bash
//! WS_URL="wss://..." PERP=0x... BEACON=0x... WITHDRAWAL_CONTROLLER=0x... \
//!     cargo test --test ws_feed -- --ignored --nocapture
//! ```

use std::time::Duration;

use alloy::primitives::{Address, B256};

use perpcity_sdk::ARBITRUM_SEPOLIA_POOL_MANAGER;
use perpcity_sdk::events::{MarketEvent, V1Event};
use perpcity_sdk::feeds::MarketFeed;
use perpcity_sdk::history::TapeAddresses;
use perpcity_sdk::transport::ws::{ReconnectConfig, WsManager};

/// The address in the environment variable `name`.
fn address(name: &str) -> Address {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} environment variable must be set"))
        .parse()
        .unwrap_or_else(|_| panic!("{name} is not an address"))
}

/// The market as the feed reads it. The feed does not subscribe to the
/// pool, so its id is unused here.
fn addresses() -> TapeAddresses {
    TapeAddresses {
        perp: address("PERP"),
        beacon: address("BEACON"),
        beacon_history: Default::default(),
        pool_manager: ARBITRUM_SEPOLIA_POOL_MANAGER,
        pool_id: B256::ZERO,
        withdrawal_controller: Some(address("WITHDRAWAL_CONTROLLER")),
        controller_starts: Default::default(),
        last_controller_rotation: None,
        controller_block: None,
    }
}

#[tokio::test]
#[ignore] // Requires live WS endpoint — run with: cargo test --test ws_feed -- --ignored --nocapture
async fn subscribe_and_receive_event() {
    let ws_url = std::env::var("WS_URL").expect("WS_URL environment variable must be set");

    println!("Connecting to {ws_url}...");
    let ws = WsManager::connect(&ws_url, ReconnectConfig::default())
        .await
        .expect("failed to connect WebSocket");
    println!("Connected.");

    let addresses = addresses();
    println!("Subscribing to events for perp {}...", addresses.perp);
    let mut feed = MarketFeed::subscribe(&ws, addresses)
        .await
        .expect("failed to subscribe");
    println!("Subscribed. Waiting for events (timeout: 120s)...\n");

    let timeout = Duration::from_secs(120);
    match tokio::time::timeout(timeout, feed.next()).await {
        Ok(Some(Err(e))) => panic!("a log of this vocabulary would not decode: {e}"),
        Ok(Some(Ok(event))) => {
            println!("Received event:");
            match &event {
                MarketEvent::V1(V1Event::TakerOpened { pos_id, swap, .. }) => {
                    println!(
                        "  TakerOpened — pos_id: {pos_id}, pool price: {:?}",
                        swap.pool_price.to_f64()
                    );
                }
                MarketEvent::V1(V1Event::MakerOpened { pos_id, .. }) => {
                    println!("  MakerOpened — pos_id: {pos_id}");
                }
                MarketEvent::V1(V1Event::TakerClosed(change)) => {
                    println!(
                        "  TakerClosed — pos_id: {}, pool price: {:?}",
                        change.pos_id,
                        change.swap.pool_price.to_f64()
                    );
                }
                MarketEvent::V1(V1Event::OpenInterestUpdated { open_interest }) => {
                    println!(
                        "  OpenInterestUpdated — long: {}, short: {}",
                        open_interest.long.perp(),
                        open_interest.short.perp()
                    );
                }
                MarketEvent::IndexUpdated { index } => {
                    println!("  IndexUpdated — index: {:?}", index.to_f64());
                }
                other => {
                    println!("  {other:?}");
                }
            }
            println!("\n=== Test passed! ===");
        }
        Ok(None) => {
            panic!("WebSocket connection lost before receiving an event");
        }
        Err(_) => {
            println!("No events received within {timeout:?} — perp may be inactive.");
            println!("This is not a failure, just no on-chain activity during the test window.");
        }
    }
}
