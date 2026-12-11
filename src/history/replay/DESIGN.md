# `history/replay`: the market rebuilt from its record

Up: [`history`](../DESIGN.md). Sideways: [history/tape](../tape/DESIGN.md)
for the rows it reads; [`client`](../../client/DESIGN.md) for the pinned
reads it is compared with; [`events`](../../events/DESIGN.md) for what
each row states.

## Purpose

The replay reads a market's tape from before its first event and keeps the
state those events determine. Reconciliation compares it with contract reads
at the same block. Stored rows and market counters can be compared directly.
Maker and taker checkpoints are compared field by field against
`makerDetails` and `takerDetails`. A mismatch identifies the first block where
the tape and the contract disagree.

## What matters

**Stated where stated, derived where not.** Most of the state is in the
events: a settlement states the row it left, an accrual the cumulatives,
a refresh the rates and EMAs. What an event leaves out, a maker open's
margin, a move's legs and checkpoints, a taker's utilization
checkpoints, a crossing's tick words, is derived the way the contract
derives it from the state before it, in integers, with the contract's
rounding.

**Sequential, not a fold.** A derived value reads the state the event
lands on, so a segment cannot be folded without the state before it and
the replay has no `combine`. It is a state machine fed in chain order.

**Replay rejects inconsistencies at the row.** Chain points advance
strictly. Proxy and controller initialization and beacon prints can
precede pool initialization. Market activity requires that initialization.
Positions open in ID order from one. An event about an unopened position
returns `InvalidTape`, and so does a maker open whose own margin transfer
is not the row right before it: `openMaker` logs `MarginTransferred`
last, then `MakerOpened`, so an earlier transfer of the same transaction
is another action's.

## The mental model

```text
   TapeEvent, in chain order, from the market's first block
        │
        ▼
   MarketReplay::apply       stated: rows, cumulatives, rates, EMAs, capacity,
        │                    open interest, close depth, pool price, ticks
        │                    derived: maker open margin, MakerMoved row and
        │                    checkpoints, taker checkpoints, crossed tick words, solvency
        ▼
   accessors  ── reconciliation ──   StateAt and raw details at one block
```

## The type system

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`MarketReplay`](mod.rs#L44) | one market's state from its tape, with the last applied chain point and its block's hash retained across serialization, so a restored replay refuses a row from another version of that block; a checkpoint of another shape does not load. `Default` starts before creation; a refused row leaves it unchanged | `Default`, advanced by `apply` one row at a time | [`ReplayedPosition`](mod.rs#L71), through its accessors. A reconciliation in the strategy layer compares them with `StateAt` reads at the same block; the fork test does exactly that. |
| [`ReplayedPosition`](mod.rs#L71) | one open position: its owner, its stored row, and what it holds beyond the row | [`MarketReplay::position`](mod.rs#L211) and [`MarketReplay::positions`](mod.rs#L216) | nothing in the crate. The strategy layer's reconciliation, field by field against `StateAt::owners`, `StateAt::positions` and the raw maker and taker detail views at the same block. |
| [`ReplayedKind`](mod.rs#L91) | a maker's band, range-funding checkpoints and funding correction, or a taker's [`TakerCheckpoints`](mod.rs#L82): the fields of `makerDetails` and `takerDetails` the events determine | `apply`, from a position's events | [`ReplayedPosition`](mod.rs#L71), which holds it. The strategy layer compares its fields with the maker and taker detail views. |
| [`TakerCheckpoints`](mod.rs#L82) | Utilization and reserve utilization checkpoints at the taker's last settlement. | Replay takes the stored [`Earnings`](../../units/DESIGN.md) accumulators for the taker's side when it applies a position event. | [`ReplayedKind`](mod.rs#L91) holds both checkpoints for comparison with `takerDetails`. |

## Edges

- From [history/tape](../tape/DESIGN.md): `apply` takes a `TapeEvent`
  and needs its chain point for ordering and its transaction to pair a
  maker open with its margin.
- From [`client`](../../client/DESIGN.md): the accessors return
  `MarketRates`, `PositionRow` and [`SolvencyState`](../../client/DESIGN.md) for direct comparison with pinned reads.
  Replay computes the new checkpoints of a moved maker from its range and
  the stored funding accumulators.
- From `math`: the tick map is the one `PoolSnapshot` holds, kept by the
  same function, and a move's legs are `liquidity_change_delta`.

## Terminology

- **Replay**: a market's state rebuilt from its events, compared with
  its reads. A fold computes over the tape; a replay reconstructs what
  the contract stores.
- **Stated** and **derived**: a value an event carries, and one the
  replay computes from the state before the event.

## Accepted structure

- **The events do not determine everything, and the replay keeps only
  what they do.** The market's creation sets
  its modules, EMAs and rates without events, so `rates` and `emas` are
  `None` until the first touch; a module set before the tape starts is
  not seen. `stated_cumulatives` names that its LP fee growth is the
  last stated one, since a swap grows it unannounced.
- **The accessors return the reads' own types.** `capacity` and
  `open_interest` are a `PerSide` of `PerpAtoms`, `close_capacity_x64`
  the two raw X64 words, `pool_liquidity` the `LUnits` a `PoolSnapshot`
  holds, `stated_cumulatives` and `emas` the decoded structs: each
  compares with its read directly. Position checkpoints use replay types
  and reconcile against the raw bindings.
- **Solvency is exact at completed actions.** A taker event states nominal
  protocol, creator and insurance fees and the finalized fee fund credit.
  Their difference retires debt across both legs of a flip. An outgoing
  margin transfer retires its gross claim less the actual decrease in
  total margin. Reserve realization states its debt repayment, liquidation
  adds uncovered debt and restores insurance coverage to margin, and a
  donation adds its debt payment to margin. `solvency()` returns `None`
  between the pool swap or payout haircut and its settling event. A
  checkpoint preserves those pending amounts across a mid-action cut.
- **A row commits as a unit.** Liquidity changes compute both bounds before updating the tick map. Crossings check all funding words before writing any. The last row and its margin transfer advance only when the row succeeds.
- **`MarketReplay` is not a `Fold`.** A derived row depends on the state
  before its event, so two segments have no combination that does not
  replay the second over the first.

## Debts

- **The LP fee growth a swap distributes is not rebuilt**, so neither
  are the global growth after a swap, the ticks' growth outside or a
  maker's LP fee checkpoint. A port of the swap's per-segment fee
  accrual would close it.
- **The funding ledger and the fee fund are not rebuilt.** A swap moves
  `fundingState`'s inventory by segment and a liquidity change by range
  with no event, and the fee fund's accounts move with the swap's fees;
  each is a port owed.
