# PerpCity Rust SDK

Rust SDK for the [PerpCity](https://perp.city) perpetual futures protocol on Arbitrum. Built for high-frequency trading with lock-free nonce management, multi-endpoint transport with circuit breakers, and a 2-tier state cache.

## Installation

The crate is not on crates.io: depend on the repository, pinned to a release tag.

```toml
[dependencies]
perpcity-sdk = { git = "https://github.com/StrobeLabs/perpcity-rust-sdk", tag = "v0.15.0" }
```

It serves contracts `v1.0.0`. The SDK checks that the chain's guard hook maps the market's pool id to its address before reading positions, approving USDC or trading. A mismatched hook or registration gives `ContractError::UnknownBuild`. The registration identifies the factory-created proxy. Its owner can upgrade the implementation until upgrades are abdicated. Before increasing USDC allowance the SDK reads the ERC-1967 implementation at the latest header's hash and requires the configured `v1_perp_impl`. An allowance already granted applies to the proxy across upgrades. Historical event scans decode the v1.0.0 ABI and include `Upgraded` events. A scan does not verify each implementation that served the requested interval.

To discover markets, scan `PerpCreated` events emitted by the configured v1 factory. For a known pool ID, the configured guard’s `perps(poolId)` returns its registered proxy. Pass that address to `ChainReader::market`.

## Quickstart

**Prerequisites:** Rust 1.94.1+ (the examples' locked AWS dependencies need it; the library alone builds on 1.91, without the `aws` feature), an Arbitrum Sepolia RPC (the public endpoint works fine), and a `v1.0.0` market.

1. Clone and create a `.env` file:

```bash
git clone https://github.com/StrobeLabs/perpcity-rust-sdk.git
cd perpcity-rust-sdk
```

```env
PERPCITY_PRIVATE_KEY=your_hex_private_key
PERPCITY_PERP=0x...      # Perp market contract address
PERPCITY_USDC=0x...      # optional; defaults to Arbitrum Sepolia test USDC
RPC_URL=https://sepolia-rollup.arbitrum.io/rpc  # optional
```

2. Fund your wallet on Arbitrum Sepolia — you need a small amount of ETH for gas and some USDC for margin. The testnet USDC has a public `mint` function:

```bash
# Mint 10,000 USDC to your address
cast send 0xBEF280BefeE2Cb28c20D1E4Cc1da999B4DA0f1fD \
  "mint(address,uint256)" YOUR_ADDRESS 10000000000 \
  --rpc-url https://sepolia-rollup.arbitrum.io/rpc \
  --private-key YOUR_PRIVATE_KEY
```

3. Run the quickstart:

```bash
cargo run --release --example quickstart
```

## Examples

All examples load configuration from `.env` automatically via `dotenvy`.

| Example | Run | What it does |
|---------|-----|-------------|
| **quickstart** | `cargo run --example quickstart` | Open a long, close it, and read whether the close was paid or escrowed. |
| **open_position** | `cargo run --example open_position` | Full taker lifecycle: market data, open, monitor PnL/funding/liquidation, close. |
| **market_maker** | `cargo run --example market_maker` | LP position: calculate tick range around the pool price, estimate liquidity, open a maker position, close it. |
| **hft_bot** | `cargo run --example hft_bot` | Full trading loop: multi-endpoint transport, momentum strategy, position manager with SL/TP/trailing stop, latency stats. |
| **taker_price_impact** | `cargo run --example taker_price_impact` | Local, exact taker quoting over a block-pinned pool snapshot: price impact, target-price sizing, hypothetical liquidity. |
| **tape** | `cargo run --example tape` | Read-only: a market's event tape and who owned each position over time. |
| **record** | `cargo run --example record` | Read-only: record a market's raw logs to a file and check the recording's end still stands. |

## API Overview

### Client Setup

```rust
use perpcity_sdk::prelude::*;

// 1. Transport — single endpoint or read/write split
let transport = HftTransport::new(
    TransportConfig::builder()
        .shared_endpoint("https://sepolia-rollup.arbitrum.io/rpc")
        .build()?,
)?;

// 2. One chain reader per process — every client and reader shares its caches
let chain = ChainReader::arbitrum_sepolia(transport);

// 3. A signing client for one market
let client = PerpClient::new(chain.market(perp), signer);

// 4. Warm caches (required before first transaction)
client.sync_nonce().await?;
client.chain().refresh_gas().await?;
// The allowance the next deposits need: an owner can upgrade a market and
// spend whatever allowance stands, so not `U256::MAX`
client.ensure_approval(U256::from(10_000_000)).await?;
```

### Trading

The writes take the contract's own units: USDC and perp atoms, never a float.

```rust
use perpcity_sdk::MaxTotalFee;
use perpcity_sdk::events::receipt::V1Settlement;

// Open a long of 1 perp with 10 USDC margin, for this signer. The position
// is recorded for the holder named here; it is not a token and cannot be
// transferred. A buy's limit is the most USDC it may cost, and the fee
// bound is sized for a swap of that volume.
let limit = UsdcAtoms::new(60_000_000);
let fee = MaxTotalFee::ForVolume(limit);
let open = client.open_taker(client.address(), &ExactOpenTakerParams {
    margin: UsdcAtoms::new(10_000_000),
    perp_delta: PerpDelta::new(1_000_000),
    amt1_limit: limit,
}, fee, Urgency::Normal).await?;

// Close it: the SDK reads the exact delta on-chain and reverses it.
let closed = client.close_taker(open.pos_id, None, fee, Urgency::Normal).await?;

// A payout is paid at once or escrowed in the market's withdrawal
// controller. The result says which, with the haircut any bad debt took.
for payout in &closed.payouts {
    if let V1Settlement::Escrowed { controller, claim_id } = payout.settlement() {
        // Anyone can release it once its challenge window has passed.
        let state = client.market().state_at_head().await?;
        let claim = state.claim(controller, claim_id).await?;
        let window = state.withdrawal_controller_state(controller).await?.challenge_window;
        // ... at or after claim.ready_at(window):
        client.release_claim(controller, claim_id, Urgency::Normal).await?;
    }
}
```

`PerpClient` also carries the maker writes (`open_maker`, `adjust_maker`, `close_maker`, `move_maker`), stuck-trade replacement (`replace_taker`, `replace_maker`), backstops, `touch`, `donate`, fee collection and liquidations (`liquidate_taker`, `liquidate_maker`). The reads at a block, on `StateAt`, include the contract's own valuation of a position (`preview_position`, which says `liquidatable` and `backstoppable`) and the market's authorities and proxy implementation (`authority`, `implementation`).

Every write method takes an `Urgency` level that scales the EIP-1559 priority fee:

| Urgency | Priority fee multiplier | Use case |
|---------|------------------------|----------|
| `Low` | 0.8x | Background tasks |
| `Normal` | 1.0x | Standard trading |
| `High` | 1.5x | Time-sensitive fills |
| `Critical` | 2.0x | Liquidation defense |

### Market Data

```rust
// Snapshot — config + live data, one block, in one multicall plus the index
let (config, snapshot) = client.market().get_snapshot().await?;

// Or individually
let price    = client.market().get_pool_price().await?;        // the pool's spot price, f64
let funding  = client.market().get_funding_rate().await?;      // daily rate
let oi       = client.market().get_open_interest().await?;      // long/short OI
let cap      = client.market().get_capacity().await?;           // capacity + OI at one block
let room     = cap.physical_headroom(Side::Short);              // OI a sell can still add, PerpAtoms
let mark     = client.market().get_mark().await?;               // what the contract marks from; .fair_price()
let position = client.market().get_position(open.pos_id).await?; // the position's stored row

// Storage at one block: the handle is the block, so nothing read through
// it can come from another. `state()` pins the lagged snapshot block;
// `state_at(n)` a block you name (archive endpoint for old ones).
let state    = client.market().state().await?;
let books    = state.solvency().await?;                        // badDebt, totalMargin (USDC)
let held     = state.collateral().await?;                      // the perp's USDC
let band     = state.maker_band(open.pos_id).await?;           // Some(MakerBand) for a live maker
let at_block = state.block();                                  // number, hash, timestamp

// Batch balances — N addresses in 1 multicall (1 CU instead of 2N)
let Balances { usdc, eth_wei } = client.chain().get_balances(address).await?; // usdc: UsdcAtoms
let all = client.chain().get_balances_batch(&addresses).await?;
```

### Position Health and Liquidations

Use `StateAt::preview_position` for a single position and `preview_positions`
for a book. Both read the contract's settled margin, PnL, equity, fees and
health flags at one block hash. A batch yields one result per input ID in
input order.

```rust
let state = client.market().state().await?;
let previews = state.preview_positions(&active_ids).await;
for row in previews {
    let preview = match row.row {
        Ok(Some(preview)) => preview,
        Ok(None) => continue,
        Err(error) => {
            eprintln!("position {} preview failed at {}: {error}", row.pos_id, state.block().number);
            continue;
        }
    };
    if preview.liquidatable || preview.backstoppable {
        let role = if preview.isMaker { "maker" } else { "taker" };
        println!("{role} {} liquidatable={} backstoppable={}",
            row.pos_id, preview.liquidatable, preview.backstoppable);
    }
}
```

Use `liquidatable` for liquidation candidates and `backstoppable` for backstop
candidates. Use `isMaker` to select the maker or taker method. These flags
describe eligibility at the preview block. A send preflights the exact action,
since close depth, price impact and changes after the read can affect execution.
Use `simulate_liquidate_maker` or `simulate_liquidate_taker` for a dry run of a
specific liquidation.

`history::MarketReplay` rebuilds stored market and position state from the
tape. Position valuation at a historical block uses the pinned preview and
an endpoint that serves state at that block.

### HFT Infrastructure

The SDK is designed for sub-millisecond transaction preparation on the hot path.

**Multi-endpoint transport with read/write split** — route reads to free public RPCs, writes to paid endpoints:

```rust
let transport = HftTransport::new(
    TransportConfig::builder()
        .shared_endpoint("https://arb-mainnet.g.alchemy.com/v2/KEY")  // writes + read fallback
        .read_endpoint("https://arbitrum-one-rpc.publicnode.com")      // dedicated reads
        .strategy(Strategy::LatencyBased)
        .request_timeout(Duration::from_millis(2000))
        .build()?,
)?;
```

Each pool gets independent circuit breakers — if the read endpoint goes down, reads automatically fall back to the shared endpoint.

**Lock-free nonce management** — `AtomicU64::fetch_add` for O(1) nonce acquisition. No mutex on the hot path.

**Fee cache** — EIP-1559 base fee + priority fee cached from block headers. Refreshed per block.

**Gas limit cache** — `eth_estimateGas` results cached by function selector (1 hour TTL, 20% buffer). First call estimates, subsequent calls use the cache.

**2-tier state cache:**
- **Slow tier** (60s TTL): fees, margin bounds — rarely change
- **Fast tier** (2s TTL): mark price, funding rate, USDC balance — refreshed per block

**Position manager** — track open positions with automated triggers:

```rust
pos_manager.track(ManagedPosition {
    perp_id: perp_bytes,
    position_id: pos_id,
    is_long: true,
    entry_price: mark,
    margin: 10.0,
    stop_loss: Some(mark * 0.98),
    take_profit: Some(mark * 1.05),
    trailing_stop_pct: Some(0.03),
    trailing_stop_anchor: None,
});
```

**Latency tracker** — rolling-window stats (P50/P95/P99) for monitoring RPC and tx latency.

### Math Utilities

```rust
use perpcity_sdk::{price_to_tick, tick_to_price, align_tick_down};
use perpcity_sdk::math::position::liquidation_price;
use perpcity_sdk::math::liquidity::estimate_liquidity;

let tick = price_to_tick(50.0)?;
let price = tick_to_price(tick)?;

// A maker's geometry: a range is valid by construction, a band is a range
// holding liquidity — every function below takes them and trusts them
use perpcity_sdk::{MakerBand, PerpAtoms, Side, TickRange, UsdcAtoms, band_capacity, liquidity_for_capacity};
let range = TickRange::new(tick_lower, tick_upper)?;
let liq = estimate_liquidity(&range, UsdcAtoms::new(100_000_000))?;

// Taker capacity a band adds at the pool price (a `SqrtPrice`), keyed by the
// side each leg backs (`long` is the part below the price), and its inverse
let cap = band_capacity(sqrt_price, &MakerBand::new(range, liq))?;
let liq = liquidity_for_capacity(sqrt_price, &range, Side::Short, PerpAtoms::new(1_000_000))?;

// Where a taker turns liquidatable (f64): `Below(p)`, `Above(p)`, `Always` or
// `Never`, from its stored legs, its settled margin from `previewPosition`,
// and the taker liquidation ratio and fee
let liq_mark = liquidation_price(perp_delta, usd_delta, settled_margin, liq_ratio, liq_fee);
```

All math functions are pure. The tick, capacity and swap functions port PerpCity's Solidity contracts and Uniswap V4's `TickMath` in integers with their rounding; `math::position` is f64 for display.

## Environment Variables

| Variable | Required | Description |
|----------|----------|-------------|
| `PERPCITY_PRIVATE_KEY` | Yes | Hex-encoded private key (with or without `0x` prefix) |
| `PERPCITY_PERP` | Yes | Address of the `Perp` market contract |
| `PERPCITY_USDC` | No | USDC token address (defaults to Arbitrum Sepolia test USDC) |
| `RPC_URL` | No | RPC endpoint (default: `https://sepolia-rollup.arbitrum.io/rpc`) |
| `RPC_URL_1`, `RPC_URL_2` | No | Multi-endpoint config for `hft_bot` example |

## Configuration

### Chains and markets

A `ChainReader` holds what every market on a chain shares — the transport, the collateral token, the pool manager, and the caches — and hands out a `MarketReader` per `Perp` contract. `ChainReader::arbitrum` and `ChainReader::arbitrum_sepolia` fill in the canonical addresses and chain id:

```rust
let perp: Address = std::env::var("PERPCITY_PERP")?.parse()?;

let chain = ChainReader::arbitrum_sepolia(transport); // test USDC 0xBEF280Be…, not Circle's
let client = PerpClient::new(chain.market(perp), signer);
```

For Arbitrum One, `ChainReader::arbitrum(transport)` uses canonical Circle USDC (`0xaf88d065e77c8cC2239327C5EDb3A432268e5831`) and chain id 42161. To change one address on Arbitrum One, such as the collateral token, override that field of the known deployments, as in `ChainReader::new(transport, ChainDeployments { usdc, ..ChainDeployments::ARBITRUM }, ARBITRUM_CHAIN_ID)`. Another chain needs its own full `ChainDeployments` (its USDC, `PoolManager`, guard hook, factory, Perp implementation and controller implementation), including the guard that registered its markets. Standalone address-only history scans on a custom chain use `History::new(provider).with_deployments(deployments)`. Reads need no signer: `chain.market(perp)` on its own provides the supported market reads, and one chain reader serves any number of markets and clients.

### Release Profile

The crate ships with aggressive release optimizations for trading workloads:

```toml
[profile.release]
lto = "fat"           # Cross-crate inlining
codegen-units = 1     # Maximum optimization
panic = "abort"       # No unwind overhead
strip = "symbols"     # Smaller binary
```

## Benchmarks

```bash
cargo bench
```

| Benchmark | What it measures |
|-----------|-----------------|
| `math_bench` | Tick math, price conversions, entry/liquidation price |
| `hft_bench` | Nonce acquire (~1-5ns), gas peek, cache hit/miss, position triggers |
| `transport_bench` | Endpoint selection, circuit breaker state checks, struct sizes |

## License

MIT
