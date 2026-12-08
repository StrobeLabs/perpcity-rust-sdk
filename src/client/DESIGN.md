# `client`: the handles, the reads, and the sends

Up: the [root](../../DESIGN.md). Sideways: [`math`](../math/DESIGN.md)
for the types the reads fill, [`events`](../events/DESIGN.md) for the
vocabulary the feeds and history speak, [`units`](../units/DESIGN.md) for
the wire side of what `convert` crosses, and `hft`, `transport`, `errors`
and `contracts` for the machinery underneath.

## Purpose

This module reads market state at a specified block, simulates actions and sends transactions.

Because every call in and out of the chain is here, this is also the
crate's human surface: the parameters a caller builds, the results a call
returns, the market's configuration and its live state, each in the units
a person reasons in, and each defined with the call that speaks it.
`convert` is the one door between those units and the wire's, and it is
documented here because this module is its only caller.

It is not where math lives. A read here fills a snapshot type from
`math` and hands it over; the computation on it is pure and lives there.
And it is not where policy lives: the client never decides whether to
trade, only how to read and how to send.

## What matters

**Scope is a ladder, and each rung is a type.** Three things have
different lifetimes and different sharing: a chain (one transport, one
deployment set, caches every reader shares), a market on it (one `Perp`),
and a signer on a market (one wallet, one nonce sequence). Before the
split these were one type, and every consumer that was not one bot on one
market built its own workaround: a research reader without a signer, a
treasury service holding a vector of clients over one cloned transport, a tool
building a fresh client per market inside a loop. The workarounds were
the evidence the type was wrong. Now `ChainReader`, `MarketReader` and
`PerpClient` are the three rungs, each cheap to clone, each holding
exactly its scope, and a helper that needs one rung accepts anything
above it through `AsRef`.

**A read's tense is the receiver's, never the caller's.** The single
most expensive class of bug in a trading system is two values that
disagree on which block they describe: open interest from one block
against capacity from another, a position against a mark eight blocks
newer. The client removes that class by making block policy a property
of the type a read hangs off. `MarketReader` reads *now*; `StateAt` reads
*at a block*, and the handle is the block. There is no method that takes
a block argument. If a caller needs two values to agree, it takes one
handle and reads both on it, and the types make the alternative
unavailable.

**A send must be accountable after the fact.** A transaction that lands
moves real money, and a transaction whose fate is unknown is worse than
one that failed. So the send path resolves its uncertainty rather than
reporting it: every failure after broadcast carries the hash to look up;
a doubtful nonce is repaired from the chain before the next send, never
rewound locally; and nothing is submitted while the sequence is in
doubt. The pipeline owns the account's next nonce so that ordering is a
fact the client holds rather than a race with the node.

**Probes are sends without the send.** Whether a liquidation would
succeed is a question only the contract can answer, and it depends on who
asks: the deployed contracts charge the sender for bad debt, so a probe
from an unfunded address gets a different answer than the funded sender's
transaction would. A probe is therefore an `eth_call` from the address
that will send, at the gas cap the send will use. If the cap can explain
a failure, a second pending call removes it. A pass gives `GasLimitTooLow`.
A failure supplies the error. A position-size read without execution
evidence is transient, like the market identity read.

**The unit boundary is one line thick.** A price leaves the chain as X96
and becomes `f64` once, in `convert`, at the moment a read builds its
result. A write crosses nothing: it takes the wire's units, so a figure
sized to the atom reaches the chain as it was sized. Nothing in between
converts, so the precision loss is known, bounded and in one place:
`Q96_PRECISION` is the bound on a price and the 6-decimal scaling is
exact. A conversion called from inside a computation is the boundary
leaking, and every conversion refuses what the chain would refuse rather
than saturating or wrapping into a plausible wrong answer — the two bugs
that rule has caught were both a silent cast.

**The writes speak wire units only.** The `Exact*` parameter types carry
atoms directly and are the single submission path. A caller that thinks
in USDC converts on the unit type, where the conversion says what it
costs, before it builds one; the send path holds no float.

**Batches are one block or nothing.** A read over many positions is one
multicall per stage, every stage at the handle's block, and a failure is
scoped to the smallest unit it actually broke: one position, the ids a
chunk's shared read was serving, or the market-wide read that everything
depends on. A batch never silently drops an id; every input gets an
outcome, and the outcome says whether a retry can help. The shape is one
type, `RowOutcome`, and one driver that chunks, fans out and classifies;
`positions`, `owners`, `maker_bands` and the previews are views of it.

## The mental model

Think of the module as three handles and one path.

`ChainReader` is the chain: the transport and provider, the chain id and
deployment addresses, the history handle, and the base-fee and state
caches. It answers what is addressed to something other than a market —
a wallet's balances, a beacon's index, the lagged block — and is built
once per process and shared.

`MarketReader` is a market on that chain: the `Perp` address and the
chain reader, nothing more. Its reads are the *now* tense, from the head
or the cache, each independently current, named `get_*`. It hands out the
other tense through `state()` and `state_at(number)`.

`StateAt` is that market at one block. Constructing it resolves the
header once; every read on it is pinned to the hash, and the results
carry the block. Its reads have no prefix: `capacity`, `pool`, `mark`,
`solvency`, `position`, `maker_band`, and the batches, `positions`,
`owners`, `maker_bands` and `preview_positions`. `MarketReader` keeps
one-line conveniences over a fresh lagged handle for callers that want
one value and do not care about agreement: `get_capacity`,
`get_margin_ratios`, `get_pool_snapshot` and `get_mark`. Those are the
`get_*` reads whose block is the lagged snapshot block rather than the
head; their results carry it. Marks and snapshots call the pinned
market's `readBeaconIndex` and preserve its revert data. The timestamp
read calls the beacon directly.

Under some pinned reads sit raw storage reads, a fourth kind of source
beside range scans, key lookups and view calls at a block, for state the
contracts expose no exact getter for: the stored EMAs and the X64 close
depth by `eth_getStorageAt`, the pool's tick map by `extsload`, the
proxy's implementation slot.

`PerpClient` is a signer on a market: a `MarketReader` plus the wallet
and the transaction pipeline. Every write goes through it, and it is
`AsRef` to both readers, so a read helper written against a reader takes
a client unchanged.

```text
   ChainReader                                          one per process
   │   transport, provider, deployments, history(), the caches
   │
   └─ MarketReader  = ChainReader + a Perp address       one per market
      │   get_* (now) · state() / state_at(n) → StateAt (at a block)
      │
      └─ PerpClient = MarketReader + a signer            one per wallet
             tx() · the trades · a pipeline that owns the nonce

   AsRef<ChainReader>   ChainReader, MarketReader, PerpClient
   AsRef<MarketReader>  MarketReader, PerpClient
```

Each rung adds one thing to the rung above and owns nothing from below:
the chain reader has no market, the market reader has no signer. Sharing
runs the other way, so one chain reader serves every market in a
process and every client of a market shares its reader's caches. The two
`AsRef` lines are the whole API for "what does this function need": a
bound names the innermost rung a function uses, and anything built over
that rung satisfies it. A helper that takes `&PerpClient` to read is
over-asking, and the bound is how a reviewer sees it.

`TxBuilder::send` repairs a doubtful nonce sequence, simulates the call
and takes a nonce and gas from the pipeline. It then signs, broadcasts
and polls for the receipt. Each stage has its own failure variants.
The receipt is the only success.

```text
 stage         success             failure ──► variant           transient?  nonce      hash
 ────────────  ──────────────────  ──────────────────────────────  ──────────  ─────────  ─────
 resync        sequence repaired   in flight, cannot repair yet
   (only if    from the chain's    └─► NonceDesynced               yes         untouched  none
   desynced)   count
     │
     ▼
 simulate      gas limit known;    contract reverts (typed)
   estimate    a revert would      └─► SimulationReverted          no          untouched  none
   or cached   have been decoded   empty revert, final node refusal
   + preflight                     (funds, nonce, intrinsic gas)
                                   └─► SimulationFailed            no          untouched  none
                                   inconclusive after a head retry, fee stale
     │                             └─► GasUnavailable              yes         untouched  none
     ▼
 prepare       nonce acquired,     pipeline full
   zero RPC    fees resolved       └─► TooManyInFlight             no*         untouched  none
     │
     ▼
 sign          signed bytes        local failure
   local                           └─► SigningFailed               no          RELEASED   none
     │
     ▼
 broadcast     hash accepted       request failed after signing
                                   └─► BroadcastFailed             yes         DOUBTFUL   known
     │
     ▼
 receipt       mined, succeeded ─► Ok(receipt)                                 RESOLVED   known
   poll        mined, reverted     └─► Reverted                    no          RESOLVED   known
               mined, out of gas   └─► OutOfGas                    no          RESOLVED   known
               no receipt in time  └─► ReceiptTimeout              yes         DOUBTFUL   known
```

The two right-hand columns are the whole point of the diagram: they are
the two facts a caller must know after any failure, and every row
answers both. Before `sign`, nothing has left the process, so the nonce
is untouched and no hash exists; a signing failure is provably local, so
the nonce it acquired is handed straight back. From `broadcast` on, the
hash is known before the request is made, so a caller can always look
the transaction up. `RESOLVED` means the chain consumed the nonce, for
better or worse. `DOUBTFUL` is the state the design exists for: the
transaction may or may not have landed, no local bookkeeping can tell,
and both reusing and rewinding the nonce are wrong. So the pipeline is
marked desynced, no send starts until nothing is in flight, and the next
send takes the chain's transaction count, which includes the doubtful
transaction if and only if it is live. Nothing is ever rewound. The
transience column is what a retry loop keys on: a `no` means the same
send would fail the same way. The starred `no` is a full pipeline, which
clears itself as receipts arrive but which `is_transient` does not yet
call transient; the [`errors`](../errors/DESIGN.md) node records it.

Around the path sit the [writes](v1_trades/DESIGN.md), thin over it: each
takes exact parameters, adds the deadline, and reads its outcome from
the receipt's event. Limits follow the swap's direction. And the probes:
the liquidation `eth_call`s that ask the contract the question the send
would ask.

## The type system

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`ChainReader`](chain.rs#L116) | one chain: one transport, one deployment set, one set of caches shared by everything built over it | [`ChainReader::new`](chain.rs#L162) over an [`HftTransport`](../transport/DESIGN.md) and a [`ChainDeployments`](chain.rs#L49); [`ChainReader::arbitrum`](chain.rs#L169) and [`ChainReader::arbitrum_sepolia`](chain.rs#L175) for the known chains, each taking the chain on trust until [`ChainReader::checked`](chain.rs#L211) asks the endpoint | [`ChainReader::market`](market.rs#L41), which is how every market reader is made; [`ChainReader::history`](chain.rs#L250), which hands out the scanning handle; the wallet reads, [`ChainReader::balance_of`](chain.rs#L357) among them, and the index read; any helper bounded on `AsRef<ChainReader>`. The strategy layer builds one per process, and that sharing is why the caches live here and not on a market. |
| [`MarketReader`](market.rs#L34) | one market, read now: a `Perp` over a `ChainReader`; every read is current, takes no block and is named for what it returns. `tape_addresses` reconstructs beacon changes and controller starts for the past tense | [`ChainReader::market`](market.rs#L41) | [`MarketReader::state`](state.rs#L329), [`MarketReader::state_at`](state.rs#L364) and `state_at_head`, the door to the other tense, and the `get_*` conveniences; [`PerpClient::new`](mod.rs#L251); [`LiveTakerMarket::subscribe`](../feeds/DESIGN.md); [`TapeAddresses`](../history/tape/DESIGN.md); [`MarketReader::liquidation_calldata`](market.rs#L197), for a signer bound elsewhere. The strategy layer. |
| [`StateAt`](state.rs#L82) | One market at one block hash. Position previews, close depth and collateral totals use this hash. Beacon timestamps and cumulatives use the same pin as prices and positions. Taker fee reads pin the module and rates. Owner discovery pins the position counter and ownership batches together. | [`MarketReader::state`](state.rs#L329), at the lagged snapshot block; [`MarketReader::state_at`](state.rs#L364), at a block the caller names | Its reads supply market state. [`StateAt::positions`](state.rs#L531), [`StateAt::owners`](state.rs#L554), [`StateAt::maker_bands`](state.rs#L664) and [`StateAt::preview_positions`](state/preview/mod.rs#L80) batch IDs. |
| [`RowOutcome`](state.rs#L241) | one id's row in a batch: exactly one per input id, in input order; `Ok(None)` is an id with no row; `Err` is that id's failure and says whether to retry | [`StateAt::positions`](state.rs#L531), [`StateAt::owners`](state.rs#L554), [`StateAt::maker_bands`](state.rs#L664) and [`StateAt::preview_positions`](state/preview/mod.rs#L80), one row multicall per chunk, `None` for an inactive id | The owner scan collects matching rows and propagates the first failed row in input order. The strategy layer uses previews to identify candidates for liquidation and backstop. |
| [`PositionRow`](state.rs#L148) | A position holds signed perp and USDC legs, settled margin and a funding checkpoint. Each read pairs the row and `positionOwner` in one multicall. A nonzero owner identifies an active position even when its legs and margin are zero. | [`StateAt::position`](state.rs#L512), [`StateAt::positions`](state.rs#L531) and [`MarketReader::get_position`](queries.rs#L482). | The strategy layer sums margin. `PerpClient::close_taker` reverses the perp leg and `PerpClient::adjust_taker` reads it to explain a confirmed reduce-only refusal. |
| [`PositionRole`](market.rs#L449) | the role a position plays, maker or taker: a band in the pool, or a directional position against it. The liquidation twins are keyed on it | the liquidation probes and sends choose it | [`MarketReader::liquidation_calldata`](market.rs#L197), which encodes the call for it; the strategy layer, when it splits a reading by side. |
| [`PerpClient`](mod.rs#L198) | one signer on one market: a `MarketReader` plus a wallet and a pipeline that owns the next nonce. No float on its paths: `close_maker` negates the band's [`LUnits`](../units/DESIGN.md) through the type, and `transfer_usdc` sends the [`UsdcAtoms`](../units/DESIGN.md) it is given | [`PerpClient::new`](mod.rs#L251) from a [`MarketReader`](market.rs#L34) and any alloy signer | [`PerpClient::tx`](transactions.rs#L412) for a raw call, and the [writes](v1_trades/DESIGN.md), probes and transfers over it; the [`TxBuilder`](transactions.rs#L43) borrows it. The strategy layer holds one per wallet; a helper that only reads should not take it. |
| [`TxBuilder`](transactions.rs#L43) | one transaction, not yet sent: one nonce, one hash, one typed outcome | [`PerpClient::tx`](transactions.rs#L412) | [`TxBuilder::send`](transactions.rs#L102), the only way out, which drives the pipeline and returns the receipt. Every trade on `PerpClient` goes through it, and the strategy layer uses it directly for a call the trades do not cover. Its shape, parameters first and one `send`, is what makes every failure variant a stage. |
| [`ExactOpenTakerParams`](trades.rs#L24) | a taker open in the chain's units — margin as [`UsdcAtoms`](../units/DESIGN.md), the exposure as [`PerpDelta`](../units/DESIGN.md), the limit as the [`UsdcAtoms`](../units/DESIGN.md) a quote produces — so a figure sized to the atom cannot be handed over as the wrong asset | the caller, sizing to the atom | [`PerpClient::open_taker`](v1_trades.rs#L307), which adds the holder, the fee bound and the deadline. |
| [`ExactAdjustTakerParams`](trades.rs#L36) | a taker adjustment in the chain's units, the margin change a [`UsdcDelta`](../units/DESIGN.md) because it can withdraw | the caller | [`PerpClient::adjust_taker`](v1_trades.rs#L354). |
| [`ExactOpenMakerParams`](trades.rs#L51) | the band as the pool will store it: a [`TickRange`](../math/DESIGN.md) rather than two loose ticks, the depth as [`LUnits`](../units/DESIGN.md), the margin and the two deposit caps as the asset counts they are. The ticks' alignment to the spacing is the one check left to the contract | the caller, placing a band it sized itself | [`PerpClient::open_maker`](v1_trades/maker.rs#L120). The strategy layer's ladders, which already hold a `TickRange` and an `LUnits`. |
| [`ExactAdjustMakerParams`](trades.rs#L69) | a maker adjustment in the chain's units: the margin change a [`UsdcDelta`](../units/DESIGN.md) because it can withdraw, the depth change an [`LDelta`](../units/DESIGN.md), the two limits the asset counts they are; a close is the negation of the whole liquidity | the caller, resizing a band it sized itself; `PerpClient::close_maker` builds one from the negated depth | [`PerpClient::adjust_maker`](v1_trades/maker.rs#L160). The strategy layer's makers, whose plan already holds the deltas as these types. |
| [`StandardFees`](queries.rs#L88), [`LpFeeCurve`](queries.rs#L105) | The stock fees module's creator and insurance shares and LP curve. | [`StateAt::standard_fees`](state.rs#L1173) reads the concrete getters at one block. | The strategy layer inspects the standard implementation. |
| [`MarketConfig`](queries.rs#L42), [`Bounds`](queries.rs#L68), [`Fees`](queries.rs#L79) | Configuration includes the EMA window, pool price, margin bounds and the maximum swap and liquidation rates guaranteed by IFees. | [`MarketReader::get_config`](queries.rs#L438) and [`MarketReader::get_snapshot`](queries.rs#L648). | The strategy layer reads the market's limits and advances its EMAs. |
| [`MarginRatios`](state.rs#L106), [`MarginRatioTriple`](state.rs#L93) | the two kinds' margin ratios, each a [`Ratio`](../units/DESIGN.md): init, liquidation, backstop. Stored as the module's integers, so `fraction()` derives the number a person reads and nothing round-trips through a float to recover the `uint24` | [`StateAt::margin_ratios`](state.rs#L855); [`MarketReader::get_margin_ratios`](state.rs#L384) as the convenience | nothing in the crate. The strategy layer's sizing and health checks. |
| [`MarketSnapshot`](queries.rs#L139) | Pool, index and mark prices, stored EMAs, funding and open interest share the lagged snapshot block. Its block context lets callers pin subsequent reads. | [`MarketReader::get_snapshot`](queries.rs#L648). | The strategy layer seeds its live cache and updates it from the feed. |
| [`OpenInterest`](queries.rs#L122) | the two sides' draw as the contract accumulates it: a [`PerSide`](../units/DESIGN.md) of [`PerpAtoms`](../units/DESIGN.md), the same shape and unit as the capacity it draws on, so the two compare without a conversion; `on` reads a side and `total` the market | [`MarketReader::get_open_interest`](queries.rs#L580), from the contract's own pair | [`MarketSnapshot`](queries.rs#L139), as a field; the strategy layer's capacity gauges, which price it at a mark through `PerpAtoms::value_at`. |
| [`SolvencyState`](state.rs#L120) | the market's solvency books at a block, as [`UsdcAtoms`](../units/DESIGN.md): the figures they are set against — every position's margin summed, the USDC the contract holds — are exact, and a comparison to the cent needs both sides exact | [`StateAt::solvency`](state.rs#L427) and [`MarketReplay::solvency`](../history/replay/DESIGN.md) | nothing in the crate. The strategy layer's solvency audits and its monitor's solvency reading. |
| [`MarketRates`](state.rs#L130) | the rates the last touch set, as `rates()` returns them and `RatesAndEmasRefreshed` emits them: USD per perp per day as a [`FundingRate`](../units/DESIGN.md), the utilization fees as a [`PerSide`](../units/DESIGN.md) of [`UtilizationRate`](../units/DESIGN.md), the touch's timestamp and its mark, used to normalize the human daily funding fraction and to price utilization fees | [`StateAt::rates`](state.rs#L709); the `RatesAndEmasRefreshed` event carries the same four, and [`MarketReplay::rates`](../history/replay/DESIGN.md) keeps the last | The strategy layer's live cache, which reads it beside the stored EMAs and follows the event after. |
| [`ChainDeployments`](chain.rs#L49) | the addresses a chain shares: collateral, pool manager, and the `v1.0.0` guard hook, factory, Perp implementation and `WithdrawalController` implementation, each one chain's (`Address::ZERO` where the chain has no deployment), and the block that created the factory, before which no market's configuration exists. Its guard records the market the factory created for each pool | `ChainDeployments::ARBITRUM` and `ChainDeployments::ARBITRUM_SEPOLIA` for the known chains, or the caller for another | [`ChainReader::new`](chain.rs#L162); [`ChainDeployments::serves`](chain.rs#L92), checks the hook address before reading that guard's pool registration. |
| [`Balances`](chain.rs#L99) | one address's USDC as [`UsdcAtoms`](../units/DESIGN.md) and its ETH in wei, from one multicall; exact, so balances before and after a run subtract to the atom | [`ChainReader::get_balances`](chain.rs#L421) and `get_balances_batch`, one per address in input order; `ChainReader::balance_of` and `PerpClient::get_usdc_balance` give the USDC alone, as `UsdcAtoms` | nothing in the crate. The strategy layer's treasury, which funds and drains wallets by these figures, and its operators' receipts. |
| `MarketImmutables` (crate-private) | a market's deployment-fixed values: pool id and tick spacing, one record because both are fixed at deployment, read once, and wanted together by the pool reads and the liquidation calldata; the hash of `poolKey()` is the pool id, as `PoolIdLibrary.toId` derives it. Geometry is cached only after the configured guard maps the pool id to the candidate address and the spacing is positive | the first read of a market, then the chain reader's cache | every read of the market, as its identity check before anything else is read, and the pool reads, the position reads and the liquidation calldata for its values; no caller |

The two right-hand columns are where the type flows. A link under
*Produced by* is the function that makes one, or the type it is built
from. A link under *Consumed by* is a function that takes the type, or a
type built from it, with the reason it is shaped for that consumer. A
method on the type itself is neither.

Three things about the shape are deliberate.

The `AsRef` ladder is the whole API for "what does this helper need". A
function that only reads a market is bounded on `impl AsRef<MarketReader>`
and takes a reader or a client; one that only needs the chain is bounded
on `impl AsRef<ChainReader>` and takes any of the three. A helper that
takes `&PerpClient` to read is over-asking, and the bound is how a
reviewer sees it.

Snapshot types are filled here and defined in `math`. `StateAt::pool`
fills a `PoolSnapshot`, `capacity` a `MarketCapacity` and `mark` a `Mark`.
The client's job is to read the right views at the right block and hand
the inert result to pure math. No arithmetic on chain values happens
here beyond unit scaling at the edge.

The surface types are defined with the call that speaks them, and
that is what settles where a type goes. The parameters sit in
`trades.rs` beside the sends that take them; the
configuration and the live snapshot in `queries.rs` beside the now-reads
that fill them; the margin ratios and solvency in `state.rs` beside the
pinned reads; `ChainDeployments` in `chain.rs` beside the handle it
builds. They were a module of their own, `types`, on the promise that
inert data is a thing a crate has one home for. The promise did not
hold: it had a carve-out for every type that gained an invariant, every
importer was already this module, and `Fees` holding a validated
[`Ratio`](../units/DESIGN.md) made the "no invariant" claim false while
it was still written down. A type's home is its producer, and a type
with nothing but fields is not thereby a different kind of thing.

`convert` has no rows, because it declares no types: its functions are
edges. Every price read calls [`price_x96_to_f64`](../convert.rs#L178)
once; the decoder and the position reads call
[`unpack_balance_delta`](../convert.rs#L286).
The types on either side of that door do have rows: the wire side's in
[`units`](../units/DESIGN.md), the human side's here, the exact twins in
[`math`](../math/DESIGN.md).

Every surface type here derives `Serialize` and `Deserialize`, because the
surface is what gets logged, dashboarded and persisted.

Errors are classified at the read that saw them. A pinned read maps the
node's "pruned state" answer to `StateUnavailable`, not transient, and
its "no such block" answer to `BlockUnavailable`, transient, because the
read knows the block it asked about and the caller's retry loop needs to
know which it was. A now-read at the head has no block to name and
passes the transport's error through.

## Efficiency

Every read's cost, in requests, at which block, and what is cached. A
request is one round trip. A JSON-RPC batch carries multiple calls in
one request. Multicall3 executes multiple views inside one `eth_call`.

| Read | Requests | Block | Cached |
|---|---|---|---|
| `get_pool_price`, `get_funding_rate` | 1 | head | fast layer, 2 s |
| `get_open_interest` | 1 | head | no |
| `get_config` | 1 multicall, then the fee views in one RPC batch and the bounds on a slow-layer miss, concurrently | head | slow layer, 60 s, for the bounds |
| `get_snapshot` | 1 multicall, then the mark (index and EMA slot, then the pricing module), the fee views in one RPC batch and the margin ratios, concurrently | one lagged block | no |
| `state()` | 2 (block number, header) | lagged | no |
| `state_at(n)` | 1 (header) | named | no |
| `state_at_head()` | 1 latest header | head | no |
| `get_capacity`, `get_margin_ratios`, `get_pool_snapshot`, `get_mark` | `state()` plus the pinned read below | lagged | as the pinned read |
| `StateAt::solvency`, `next_pos_id`, `pool_tick`, `collateral` | 1 each | pinned | no |
| `StateAt::position`, `maker_band` | 1 each | pinned | immutables, forever |
| `StateAt::capacity` | 1 multicall | pinned | no |
| `StateAt::margin_ratios` | 1 module lookup, then 1 batch for maker and taker | pinned | no |
| `StateAt::mark` | 1 multicall + 1 pinned index | pinned | no |
| `StateAt::pool` | 1 multicall + index + bounds + bitmap, + tick words when any tick is set: 4 or 5 | pinned | immutables, forever |
| `StateAt::positions`, `owners`, `maker_bands` | 1 row multicall per chunk of at most 500 ids; 4 chunks in flight; none for no ids | pinned | immutables, forever |
| `StateAt::preview_positions` | 1 row multicall per chunk of at most 32 ids; 4 chunks in flight; none for no ids | pinned | immutables, forever |
| `get_position` | 1 | head | immutables, forever |
| `get_positions_by_owner` | 1 latest header, 1 for the counter, 1 row multicall per 500 ids, with up to 4 chunks in flight | head | immutables, forever |
| `get_balances_batch` | 1 multicall | head | fast layer |
| `get_guard_hook_perp` | 2 cold, 0 after a matching registration | head | successful registration, forever |
| liquidation probes | 1 capped `eth_call`, plus 1 uncapped check when the cap could explain a failure | pending | no |

Market reads, USDC approval and typed trading calls share a registration check. A cold market adds `poolKey()` followed by `perps(poolId)` on the chain's guard. The chain reader and its history handle share successful registrations and pool geometry for the reader's life. Concurrent cold reads can each fetch the same values. When raising a USDC allowance to the amount the caller names, `ensure_approval` reads the ERC-1967 implementation slot at the head hash and requires the configured Perp implementation. A sufficient allowance needs no implementation read. An outstanding allowance follows the proxy across upgrades. `tape_addresses` reads the latest header, then one multicall beside the configuration logs: cold, one `eth_getLogs` from the factory block to the head, and on a capped node a newest-first walk back to the market's initialization at the reader's learned width; warm, a canonical check of the kept block and the blocks after it; nothing more when the head is the kept block or behind it. A write whose receipt shows USDC leaving the market reads the controller that served it: one `eth_getLogs` for the block's rotations, then `withdrawalController()` at the block when there was none, or at its parent (with a header read), or the block's creation logs for a market created in it.

The raw send simulates before broadcast, pinned to the head with the next block's number and time. Typed market writes check identity before using the send path. The [HFT design](../hft/DESIGN.md) gives the pin and retry policy. A liquidation probe reads the market's identity and the position's size first, and a failed read of either is a transient RPC error unless the node gave an execution answer.
Receipt polling starts after 2 s and repeats every 2 s for up to 30 s. A sequence resync adds one `eth_getTransactionCount` before the next send.

The margin-ratio batch sets the Perp as caller for each module view. `get_positions_by_owner` scans every position ever opened.

## Edges

- From the [root](../../DESIGN.md): the two tenses, the handle and
  snapshot shapes, the unit boundary.
- To [`math`](../math/DESIGN.md): every snapshot the reads fill is
  defined there, as is every port the reads feed. `math` never sees a
  provider; this module never does the arithmetic. The contract between
  them is a snapshot type: inert, block-stamped, exact.
- To [`events`](../events/DESIGN.md) and `history`: `ChainReader::history`
  hands out the past tense; the feeds are built over the same transport.
  The client does not decode events.
- To `hft`: the pipeline, the nonce manager and the gas cache are the
  send's machinery; the state cache is what now-reads serve from. The
  client is their only caller.
- To `transport`: every request goes through `HftTransport`, whose
  read/write classification makes a read retryable and a write not.
- To `errors`: the variants this module produces are defined there with
  their transience; this module decides which variant a node's answer is.
- To `contracts` and `storage`: the bindings the reads call and the slots
  the pinned reads read. Shapes, not policy.
- To [`units`](../units/DESIGN.md): the wire side of the boundary. A
  conversion's exact argument or result is one of those types, never a
  bare integer, and the exact door carries them unconverted.
- Out to the strategy layer: every reader a strategy holds is one of
  these three handles; a research source over block-pinned reads is
  `StateAt` behind a trait; a live cache is seeded from
  `get_snapshot` and then follows the feed.

## Terminology

- **Handle**: a value that owns a scope and hands out reads in a tense.
  The three are the **chain reader**, the **market reader** and the
  **state handle**; a **client** is a market reader with a signer.
- **Now**: the tense of a `MarketReader` read; the head at the moment of
  the call, or the cache within its TTL. **At a block**: the tense of a
  `StateAt` read; pinned to the handle's hash.
- **Lagged snapshot block**: the head less `SNAPSHOT_BLOCK_LAG`, what
  `state()` pins; far enough back that every replica has it.
- **Pinned**: read at a block hash. **Convenience**: a `get_*` on the
  market reader that is one read on a fresh lagged handle.
- **Send**: the whole path from builder to receipt. **Simulate**: the
  preflight every send runs before signing. **Resync**: repairing a
  doubtful nonce sequence from the chain's transaction count.
- **Probe**: an `eth_call` that asks whether a send would succeed, from
  the address that would send it.
- **Batch**: a many-position read at one block, in multicall stages.
  **Chunk**: the slice of a batch one stage reads at once; a chunk's shared
  read failing fails the ids it was serving, not the batch. **Row**: one
  id's answer in a batch.
- **Immutables**: a market's deployment-fixed values, read once.
- **Fast layer, slow layer**: the state cache's two TTLs; now-reads of
  prices, funding and balances come from the fast one and margin bounds
  from the slow one.
- **Human unit**: USDC, perp tokens, a price, a fraction, a leverage;
  `f64`, unsuffixed. **Wire unit**: a count of atoms or a fixed-point
  encoding; a type from [`units`](../units/DESIGN.md), never a bare
  integer. **Scale**: the 6-decimal conversion; exact.
- **Exact parameters**: the `Exact*` types, in the wire's units; the one
  submission path. **Precision bound**: the known loss of an X96 to `f64`
  conversion.

## Debts

- **`get_positions_by_owner` is a linear scan** of every id ever opened,
  because the chain offers no owner index. It is correct and slow; the
  ownership fold over the tape (`history`) is the right answer for anything
  above a handful of positions.
- **`StateAt::modules` returns the contract's own `Modules` struct**, six
  bare addresses in the binding's field names. A typed set keyed by kind,
  shared by the read and the module events, is the right shape; it would
  give the six addresses one home.
- **A liquidation reads the position's size at the head**, then sends
  the call with it; the two are not one block, so a size the
  chain moves in between reverts `MaxAmtExceeded`. The contract takes an
  amount and offers no "whole" sentinel, so the read is the price of the
  shared call shape; a pinned pair would cost a header round trip on the
  liquidation path.
- **`MarketConfig::pool_price` sits among configuration.** A market's
  configuration should not carry a live price; it is there because an
  older read returned both at once.
- **Transience is by wrapping path for bare calls.** A now-read that
  fails at the transport surfaces as an ABI error the classification does
  not recognise as transient (SDK #115). Pinned reads classify correctly;
  the head reads do not yet.
