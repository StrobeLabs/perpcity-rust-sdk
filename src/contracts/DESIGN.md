# `contracts` and `storage`: the deployed shapes

Up: the [root](../../DESIGN.md). Consumed by [`client`](../client/DESIGN.md)
for every call, [`events`](../events/DESIGN.md) for every log, and
[`math`](../math/DESIGN.md) for the structs its snapshots are narrowed
from.

## Purpose

These two modules are the crate's knowledge of what is actually on the
chain: the ABI of the deployed contracts, generated as bindings and
locked by tests, and the storage layout of the values the contracts hold
but do not expose through a view. Everything else in the crate is built
on the assumption that these are right, so the design here is about how
that assumption is kept true.

`contracts` is public and is the only place a `sol!` block exists.
`storage` is crate-private: a slot is a fact about a layout, and no
caller above the client should know one exists.

## What matters

**The chain, not the repository.** The contracts repository's main
branch can be ahead of what is deployed. A binding that follows main
calls a selector the deployed bytecode does not have and gets an empty
revert. So bindings match the deployed tag, named in the module doc, and
a change to a binding is verified against a live market first: a
selector probe whose typed revert proves the function exists. The ABI
lock tests then hold the shape: selectors from input types, struct fields
by name and type, event signatures by topic.

**One build, bound whole.** `v1.0.0` (tag `0df4208`) is the build every
served market runs, and its bindings are [`v1`](v1.rs#L1), named as the
`v1.0.0` source names them. Its lock compares each binding with
`forge inspect` output at the tag: the selectors, topics and struct
strings, and the JSON ABI, which carries the names, the return types, the
`indexed` flags and the mutability. The market, its factory and its
controller are locked both ways, so a deployed item the binding omits
fails as surely as a bound item the deployment lacks. A module, the guard
hook and the beacon are locked one way: the binding must hold its
interface whole and nothing the deployed contract lacks, but may omit a
deployed item outside that interface. The JSON ABI alloy builds
has no struct names, so a struct swapped for another of the same layout is
caught by the names the binding's types carry, set against the
`internalType` of each item with a tuple, and the `ClaimStatus` order,
which no selector carries, by its values. A fork test builds a market on the
deployed Sepolia factory, decodes every log of the market, its factory,
its withdrawal controller and its beacon, and calls every view of every
`v1` interface; a view it did not call fails it. The module's root holds
what is not Perp City's: the Uniswap V4 PoolManager, the collateral
token, Multicall3 and Circle's CCTP.

**Event bindings are kept for the crate's life.** A market's history is a
fold over its logs, so a later build adds its shapes beside these and
removes none.

**A slot is a layout fact, and each layout has its lock.** A storage slot
is derived by the Solidity mapping rule from a base slot and an offset.
The Perp's offsets are held by a test against the tag's storage-layout
file. The PoolManager's are checked by an outcome: the pool snapshot's tick
map reconciling with the pool's active liquidity. That catches a wrong
slot that misreads the liquidity at the current tick; it does not catch
one that reads zero where every range sits beyond the current tick, nor a
wrong `liquidityGross`, which the check does not compare.

**Units are declared once.** Prices at `2^96`, margin and fees in
6-decimal USDC, ratio and fee parameters at `1e6`, rates at `1e18` per
day, the packed `BalanceDelta` with perp then USD. The bindings carry
the raw integers; the crate's unit rules, in the root and in `convert`,
say what each is.

## The mental model

The `Perp` interface is the market: its structs are what it stores, its
functions are what it answers and accepts, its events are what it says.
The five module interfaces are the rules it delegates to. The factory,
the guard hook, the withdrawal controller, the beacon, the ERC-20 and the
PoolManager's `extsload` are the market's surroundings. Multicall3 is the
batching primitive.

The storage module is the market seen from below: the Perp's stored EMA
word and its close depth at X64, and the pool's tick bitmap and tick info
on the PoolManager, so that what the contracts hold but do not expose
exactly can be read anyway. Two layouts, two sets of base slots, one
mapping rule.

## The type system

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`v1::Perp`](v1.rs#L28), [`v1::PerpFactory`](v1.rs#L28) | a market and its factory, the whole deployed ABI: views, trades with `deadline`, `moveMaker`, `previewPosition`, the owner-keyed position events, all of `Errors.sol` | the ABI, through `sol!`; locked against `forge inspect` | the client: the immutables read (`poolKey()`, hashed locally), the position reads (`positions` into `PositionRow`, `positionOwner`, the band from `v1::Maker`), `PositionPreview` from the pinned reads, and every write on `PerpClient`; every event, through `V1Event` and the receipt parser; the factory's `PerpCreated`, which `MarketReader::receipt_emitters` decodes directly to find a market's creation in its receipt's block; the gas floors in `hft`, by selector; the `v1_*_fork` tests. |
| [`v1::WithdrawalController`](v1.rs#L28) | a market's payout escrow: the instant-payout bucket, the claims and their challenge window, the guardian's and the governor's actions | the ABI; the market's `withdrawalController` gives the address | the controller and claim reads and `PerpClient::release_claim` in the [client](../client/state/controller/DESIGN.md); its eleven events, through `V1Event` and the payout parser. Its guardian's and governor's setters are bound and sent only through `PerpClient::tx`. |
| [`v1::PerpGuardHook`](v1.rs#L28) | the chain's guard hook, the `hooks` of every served pool key: `IPerpGuardHook` whole (`registerPerp`, `UnauthorizedPoolAction`) plus its views `PERP_FACTORY` and `perps`, the perp it stores for a pool id; the `IHooks` callbacks are the PoolManager's and not bound | the ABI; the address is the chain's `ChainDeployments::v1_perp_guard_hook` | market registration before reads, USDC approval and writes, and `MarketReader::get_guard_hook_perp` for the stored address at a candidate's pool id. |
| [`v1::IBeacon`](v1.rs#L28) | the `f762da1` beacon: `index` returns the value and its update time, and `IndexUpdated` is its print | the ABI | the index reads on `ChainReader` and `StateAt`, `StateAt::beacon_index` among them, which reads the value with its update time against the market's `latency`; `beacon_prints`, for the print series; `decode_log`. |
| [`v1::IFees`](v1.rs#L28), [`v1::IFunding`](v1.rs#L28), [`v1::IMarginRatios`](v1.rs#L28), [`v1::IPriceImpact`](v1.rs#L28), [`v1::IPricing`](v1.rs#L28) | each module interface whole, plus the module's own views and setter events | the ABI | the market reads in the client: the fees module's rates and `maxSwapFee`, the margin ratios, the price-impact bounds and the pricing module's mark. `IFunding` is bound and unread: the market's own `rates()` states what it set. |
| [`IERC20`](../contracts.rs#L29) | the collateral token | the ABI | the balance reads on [`ChainReader`](../client/DESIGN.md) and [`StateAt`](../client/DESIGN.md); approvals and transfers on [`PerpClient`](../client/DESIGN.md); [`token_transfers`](../history/DESIGN.md). |
| [`IPoolManagerState`](../contracts.rs#L29) | `extsload`, the pool's storage read raw, its three events and its `SafeCastOverflow` error | the ABI | the tick map in [`StateAt::pool`](../client/DESIGN.md), at slots `storage` derives; [`decode_log`](../events/DESIGN.md), for the pool's logs. The error decoder names the liquidity overflow or underflow seen in a maker write. |
| [`IMulticall3`](../contracts.rs#L29) | the batching primitive, `aggregate3` | the ABI | [`ChainReader::get_balances_batch`](../client/DESIGN.md); the pinned reads batch through alloy's builder instead. |
| `abi_lock` (tests) | selectors, struct shapes and event topics as deployed | `forge inspect` at the tag, its JSON ABI in `contracts/v1/abi` | CI. |
| `storage::*_slot` (crate-private) | slot derivation: the Solidity mapping rule over transcribed base slots | the tag's storage-layout file for the Perp, held by a test; the deployed PoolManager layout, locked by the pool snapshot's reconciliation | the tick map in the pool read, the stored EMAs and the X64 close depth. |
| `storage::stored_emas` (crate-private) | the stored EMA pair from its one storage word, `ammPrice` low and `index` high | `eth_getStorageAt` on slot 23, in [`ChainReader`](../client/DESIGN.md) | the mark on [`StateAt`](../client/DESIGN.md) and the snapshot on [`MarketReader`](../client/DESIGN.md): the contract has no `emas()` view. |

The module doc names the tag the bindings are of.

## Edges

- From the [root](../../DESIGN.md): the chain is the deployed one; one
  build.
- To [`client`](../client/DESIGN.md): every call and every batch is a
  binding from here; every raw storage read is a slot from `storage`.
- To [`events`](../events/DESIGN.md): the decoder is the consumer of
  the event bindings. The client's receipt reads also decode four with
  its `decode_raw`, outside `V1Event`: the factory's `PerpCreated` and
  the controller's `ControllerInitialized`, to find a market's first
  controller, the market's `SetWithdrawalController`, and the
  controller's `ClaimReleased`.
- To [`math`](../math/DESIGN.md): each port names the Solidity it
  transcribes; the snapshot types are narrowed from these structs.
- Out to the contracts repository: a change there is a change here only
  when it is deployed.

## Terminology

- **Binding**: a Rust type or function generated from an ABI.
- **Deployed**: a tag whose bytecode is live; the only thing calls
  target. One serves markets: **`v1.0.0`**, on both chains, bound in
  `v1`.
- **ABI lock**: the tests that pin selectors, struct shapes and event
  topics to the tag.
- **Selector probe**: a call whose typed revert proves the selector
  exists on the deployed bytecode.
- **Slot**: a storage address derived from a layout. **Base slot,
  offset**: the layout's transcribed constants. **Mapping rule**:
  `keccak256(abi.encode(key, base))`.

## Accepted structure

The bindings are the deployed contract's shape, and most of them are
islands in the graph: a binding is a word on the wire, not a value the
crate passes around. These are the ones where that is the whole answer.

- **The call-parameter structs are the ABI's word order and nothing
  else.** `OpenTakerParams`, `OpenMakerParams`, `AdjustTakerParams`,
  `AdjustMakerParams` and `MoveMakerParams` are assembled inside the send
  that uses them, from the crate's own twin in
  [`client`](../client/DESIGN.md), and never travel as a value. The twin
  is the point: a caller states a trade in the crate's unit types, and
  the ABI's field order is a detail of the call.
- **The ABI lock records `TickInfo`'s field types and order.** The fields
  hold funding and LP fee growth at a tick.
- **`Modules` is the one binding kept whole.** Its fields are module
  addresses, so there is nothing to narrow, and the reads hold it in a
  crate-private view; a public type whose only holder is private draws no
  edge.
- **`SwapResult` crosses by a crate-private function.** The decoder turns
  it into [`V1Swap`](../events/v1/DESIGN.md), once, for the three taker
  events. The conversion is the decoder's and belongs with it, so the
  graph of the public surface shows none of it.
- **`v1` is bound whole, and the client sends less than it binds.** The
  market's governance setters, the controller's guardian and governor
  actions and the factory's `createPerp` have no typed method: they are
  decisions for whoever holds the key, sent through `PerpClient::tx` with
  the bound call. Every view the market has is read but one:
  `ownershipHandoverExpiresAt`, keyed by the pending owner that the
  decoded `OwnershipHandoverRequested` names. Every event the market or
  its controller emits is decoded.

## Debts

- **Narrowing is field by field, and invisible to the type graph.**
  `Capacity`, `OpenInterest` and `Position` are the only bindings that
  cross into the crate's types through a `From` impl; `PricePair`,
  `Rates`, `Cumulatives`, `SolvencyState` and `PoolKey` are copied field
  by field inside the reads that use them. As `From` and `TryFrom` impls
  those edges would be typed, checked and drawn, and the unit checks of
  #124 would have one place to live.
- **The PoolManager's slot constants are checked only by an outcome.** A
  layout change that the reconciliation sees fails it rather than a test
  that names the slot, so the failure needs reading to be understood, and
  one it does not see (all liquidity out of range, a wrong gross) passes.
  A test against the PoolManager's storage layout would close both.
