# `history/tape`: a market's record

Up: [`history`](../DESIGN.md), for the scan that reads the record and the
handle that owns the scan. Sideways: [`events`](../../events/DESIGN.md)
for the vocabulary each row speaks; [history/fold](../fold/DESIGN.md)
for what is computed over the rows.

## Purpose

The tape is everything the chain said about one market, in the order it
said it. A market's record spans its own
contract, its withdrawal controllers, the beacons that served it,
and the chain's PoolManager, which logs every pool's creation, swaps and
liquidity under the pool's id. This module names
the row, `TapeEvent`; the coordinate rows are ordered and joined by,
`ChainPoint`; the addresses, `TapeAddresses`; the readers that
produce rows from a block range; and custody, `OwnershipLog`, the first
fold over them.

## What matters

**One row, every tense.** A scan's row, a feed's and a recording's are
built through one constructor, so a fold written against the past is
correct in the present, and a file decodes to the tape the chain would
have given. The row carries its block's hash, so a state rebuilt from the
tape can carry a pinned read's block identity, and its transaction, so a
fold can pair one call's logs.

**Chain order is the join key.** A print and a fill in the same block are
ordered by log index; custody at the moment of a trade is the owner
update before it, except at an open: the contract logs the opening
owner update after the opening trade, which already names its holder.
Custody begins at that trade. Every row carries its chain point, every reader returns rows in
that order, and the folds that depend on it assert it.

**A short tape says so.** A log of this vocabulary that will not decode is
counted on the scan's stats and skipped, never dropped in silence and
never fatal: one unreadable log should not cost a scan of millions of
blocks, but a consumer must be able to learn that the tape it holds is
short.

**Custody is a fold, not a field.** A trade's event names the owner at
that moment; who held a position at any other point, and what a wallet
set held, is a join through the position's owner updates, which is why
custody is a fold of the tape and lives beside the row rather than above
the crate.

## The mental model

```text
   the perp, its controller   the beacon             the PoolManager, for this pool id
   every event of both        IndexUpdated           Initialize · Swap · ModifyLiquidity
         └─────────────────────┬──────────────────────────────┘
                               │  two filters over one range, one learned width
                               ▼
                    logs, merged on (block, log index)
                               │  the feed's decoder; stamped with block hash and time
                               ▼
                    TapeEvent, in chain order                      the tape
                               │
                               ▼
                         OwnershipLog                              the fold over it
                         who held each position when
```

A reader is a range, a filter, the decoder, chain order. `market_events`
is the one-address scan, the perp alone. Address-only scans check the configured guard's registration before interpreting logs using the v1 event ABI. The tape includes proxy `Upgraded` events. Registration establishes factory origin, while compatibility of implementations active within the interval remains the caller's responsibility. `market_tape` is the whole
record: the perp, the beacon and the controller share a filter by address,
the PoolManager is filtered by its three pool events and the pool id they index, and the two
scans merge on chain point. The decoder reads a beacon log only as its print
and only while that beacon serves the market. It reads
a PoolManager log only as a pool event, choosing by topic before any
data is read, so the other's topic is no event rather than a gap. `latest_market_events` reads newest-first and
stops when it holds enough. The `History` handle offers the same three
reads with the learned width, concurrency and telemetry added, and a
`Recording` keeps the raw logs so the decode can run again with no node.

Custody is the tape's own fold. An open is an owner update from the zero
address and a close one to it, so `owner_at(pos, point)` is the new owner
of the last update at or before the point, `None` before the open and
after the close. An opening trade states its owner before the confirming owner update.
The fold records that first point and coalesces the confirmation, including
when a segment ends between the two events.

The tape is a type because every fold assumed its order and nothing
checked it. `Tape::new` checks once; `push` and `append` grow it only
forward, refusing a row or a segment that does not follow; rows in any
order, some repeated, collect into one. A `TapeSlice` is any run of a
tape's rows, what the tape derefs to and what `blocks()`,
`transactions()`, `windows(window)` and `segments(n)` yield, so a segment
answers as the whole does: `at(point)`, `between`, `in_blocks` and
`in_time` by binary search, and the lenses `swaps()`, `prints()` and
`of_position(id)`, typed records with their points. `segments` cuts only
between blocks, which is what a fold per core takes; `split_at` cuts at a
row, which is what the combine law is checked at.

## The type system

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`ChainPoint`](mod.rs#L70) | where an event sits: block number and log index; the total order events are joined on | [`TapeEvent::point`](mod.rs#L150) | [`OwnershipLog::owner_at`](custody.rs#L165), custody at that point. The strategy layer's joins, a print against the fills after it, are on this key, which is why it is a type and not two fields. |
| [`Tape`](mod.rs#L454), [`TapeSlice`](mod.rs#L589) | a market's record: rows in strict chain order with one hash and a monotone timestamp per block, checked once at `Tape::new`; grows only forward. `TapeSlice` is a run of its rows, what a `Tape` derefs to and a segment is, with the groupings, lookups and lenses the prose above names | [`History::market_tape`](../DESIGN.md), [`History::markets_tape`](../DESIGN.md) (one per market, from one scan), [`History::market_events`](../DESIGN.md) and [`History::latest_market_events`](../DESIGN.md); [`Recording::tape`](../DESIGN.md), with no node; [`Tape::new`](mod.rs#L463) from rows a caller holds, or a collect of rows in any order | every fold, through `Fold::fold`. The strategy layer's sources hand one out and its interpreters take a slice. |
| [`TapeEvent`](mod.rs#L130) | a [`MarketEvent`](../../events/DESIGN.md) at a chain point, with its emitting address, block hash, timestamp and transaction. Every tense builds it through one constructor, so a scan's row, a feed's and a recording's are the same row; `sample` stamps a value with its point and time, `arrival` a mark with its transaction too | the rows of a [`Tape`](mod.rs#L454), which every reader returns; [`MarketFeed::next_stamped`](../../feeds/DESIGN.md), the present tense | [`OwnershipLog::fold`](custody.rs#L150). The strategy layer's economics, classification and series are folds over a slice of these. |
| [`Swap`](lenses.rs#L26), [`SwapAction`](lenses.rs#L15) | a taker's swap as the event settled it: the position, whether it opened, adjusted or closed, and the [`V1Swap`](../../events/v1/DESIGN.md); `Positioned`, so custody attributes it. The one mark a tape yields unaided | [`Swap::of`](lenses.rs#L37) from a taker's event; the `swaps` lens, as arrivals | `Arrivals::by`, which keeps a wallet set's. The strategy layer's flow readings. |
| [`BeaconHistory`](mod.rs#L100) | ordered beacon changes from initialization onward, serialized as pairs of chain point and address | The market reader builds it inside the inventory. Scans and feeds extend it as they see changes. | [`TapeAddresses`](mod.rs#L223) owns it. [`BeaconHistory::at`](mod.rs#L116) answers which beacon supplied the market at a print's chain point. The strategy layer can inspect the configuration by point. |
| [`TapeAddresses`](mod.rs#L223) | Identifies the Perp, beacon, PoolManager and pool ID, plus the beacon history, the active withdrawal controller and each controller’s first configured chain point. The latest controller rotation in chain order sets the active address, including deactivation. Retired controllers remain sources for outstanding claims. | [`MarketReader::tape_addresses`](../../client/DESIGN.md) resolves the inventory. | [`History::market_tape`](../DESIGN.md), [`market_tape`](read.rs#L101) and [`History::markets_tape`](../DESIGN.md) select logs by emitter and pool ID, follow the rotations they read and advance `controller_block` to the end of the scan, so a poller passing one inventory catches up each block once. Recordings and feeds use the same decoder. |
| [`PoolLogs`](mod.rs#L438) | whether a read includes the PoolManager's logs for each market's pool. They are the densest logs a market has, and a reader that folds no positions and no pool price never needs them | a caller's choice | [`History::markets_tape`](../DESIGN.md). |
| [`OwnershipLog`](custody.rs#L103) | custody over time from opening trades and owner updates in chain order; owner at a point, not merely latest, and whether a `Wallets` held a position then or holds it now. The first instance of [`Fold`](../fold/DESIGN.md): `apply` appends an update, `combine` appends a later segment's timelines | [`OwnershipLog::fold`](custody.rs#L150) over the tape, the trait's fold kept inherent so it is reachable without the import | the custody filter on `Arrivals`. The strategy layer's attribution, which asks who held a position when a trade happened. |
| [`Wallets`](custody.rs#L20), [`Positioned`](custody.rs#L77) | the scope a question is asked at: a set of addresses, one agent's or a cohort's, with no memory of how it was drawn. A `Positioned` mark names the position it is about, which is what custody attributes to a holder | `Wallets::one`, or a collect of addresses; the strategy layer draws a cohort's from its fleet file or a walk of the master's transfers. `Swap` is `Positioned` | `Arrivals::by`, with the custody fold. An outside market maker asks the same question of their own wallets. |

## Edges

- Up to [`history`](../DESIGN.md): the readers run on its scan and share
  its learned width through the handle; `History::market_tape` is the
  read the strategy layer takes, and `History::record` keeps the same
  walk as raw logs.
- From [`events`](../../events/DESIGN.md): every log a reader returns is
  decoded there. Nothing here interprets a log.
- From [`client`](../../client/DESIGN.md): `MarketReader::tape_addresses`
  fills the addresses, which only the client knows.
- Down to [history/fold](../fold/DESIGN.md): `OwnershipLog` implements
  the trait, and `TapeEvent::sample` is how an event's value enters a
  series.
- Out to the strategy layer: economics, classification and attribution
  are folds over a slice of rows, joined to custody by chain point.

## Terminology

- **Tape**: one market's events in chain order; **row**: one `TapeEvent`.
- **Chain point**: block and log index; **chain order**: the order they
  induce, the join key for everything.
- **Print**: one beacon update, which the tape carries as `IndexUpdated`.
- **Custody**: who holds a position; **open** and **close**: the owner
  updates from and to the zero address that begin and end it.
- **Undecodable**: a log of this vocabulary the decoder refused, counted
  by the scan, once per block hash and log index, and skipped by the tape.
- **Scope**: the wallets a question is asked for; one wallet is an agent's
  scope, a set is a cohort's, none is the market's.
- **Run**: a contiguous slice of a tape's rows, a tape by type.
  **Segment**: a run cut between blocks. **Lens**: a filtering view of a
  run yielding typed records with their points.

## Accepted structure

- **The market's tape is two filters over one range.** The perp, its
  beacon and its controller share a filter by address; the PoolManager,
  being every pool on the chain, is filtered by its three pool events'
  signatures (`Initialize`, `Swap`, `ModifyLiquidity`) and the pool id
  they index. The two scans share the learned width and their rows merge
  on chain point. One filter would either miss the pool's events or pull
  every pool's on the chain. The pool's are read because a swap result
  carries the pool price squared from its root and floored, and the pool's
  own swaps state the exact price and tick a liquidity change's amounts
  are computed at.
- **`ChainPoint` goes into `OwnershipLog` and comes back out of it.** It
  is the coordinate the fold is sorted by: `owner_at` takes one and
  searches, and `owner_updates` hands back the point of every change. A sorted
  index takes its key and returns it, so the cycle is the index relation
  rather than a conversion with two homes.
- **`Positioned` names no other type in its signature, by design.** One
  method, the position a mark is about; it appears as the bound on
  `Arrivals::by`, which the graph does not draw, and the mark that carries
  the edge is `Swap`. The same shape as `Fold` and `Factor`: one open
  verb, the types on the implementations.
- **Custody is a parameter of the filter, not a capture.** `Arrivals::by`
  takes the `Wallets` and the `OwnershipLog` together, so a bare
  `Arrivals` never holds a reference to a fold it does not own.
- **`Tape` and `TapeEvent` flow both ways by design.** `Tape::new` takes
  rows in, and `into_vec` and the slice hand them back: one row type, one
  collection, as `Series` and `Sample` in the fold node. `TapeSlice::to_owned`
  is how a run of rows becomes a tape of its own, as `str` to `String`.

The inventory starts with the Perp's initialization. The factory creation
transaction identifies the initial beacon and controller of a rotated
market. The scan batches newly discovered emitters in one follow-up filter
and merges their logs by chain point. Each controller's first configuration
opens its claim history. Each `SetBeacon` ends the previous beacon's span
and starts the next at its log index, including when a previously used
beacon returns. Claims are keyed by emitter and ID.
