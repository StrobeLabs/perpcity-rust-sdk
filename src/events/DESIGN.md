# `events`: the market's vocabulary

Up: the [root](../../DESIGN.md). Sideways: `feeds` streams these in the
present and [`history`](../history/DESIGN.md) replays them from the
past; `contracts` holds the ABI shapes decoded here.

## Purpose

This module is the one place the chain's logs become the market's
language. It defines `MarketEvent`, every event a market, its pool, its
beacon or its withdrawal controller emits, each quantity in its unit's
type. A market's own logs and its controller's are a
[`V1Event`](v1/DESIGN.md), every event of the two ABIs; the beacon's
print and the pool's three complete its record. Everything above that
consumes events, the live cache, the tape folds, the economics, the
series, speaks this vocabulary and only this vocabulary.

It is a module and not a corner of `feeds` because it belongs to neither
tense. A feed delivers logs as they happen and a scan delivers them from
the past, and both hand them here. If decoding lived in either, the other
would re-decode or diverge.

## What matters

**One vocabulary, decoded once.** A fold over events, ownership over
time, a market's economics, an index series, must run unchanged on a live
stream and on a stored tape. That holds only if both produce identical
values from identical logs, which holds only if there is one decoder. The
feed and the history never interpret a log themselves.

**A market's logs stay decodable.** Calls target the deployed contracts,
but a scan from a market's deploy block meets every event shape that
market ever emitted. So the decoder knows every event of the build's two
ABIs, by an exhaustive match over the binding's event interface, and a
later build's shapes are added beside these and none removed.

**The vocabulary is exact, and the human view is a method.** A consumer
used to read `swap.usd_delta` as dollars because the decoder had already
converted — which meant the exact word was gone upstream of every
consumer, and a fold over a million fee legs carried rounding it had no
way to avoid. Now every quantity is its unit's type, holding the
contract's own integer: the decoder narrows and never scales, a fold sums
atoms, and `.usdc()` or `.to_f64()` is called once, by the code that
wants a number for a person. The unit is in the type rather than in the
field's documentation, so a fee *rate* cannot be passed where a settled
fee belongs even if someone names them alike.

**Which way positive points is the field's.** The contract's words decide
signedness — `int256` becomes a delta type, `uint256` a count — and a
signed field says its own direction, because the market's do not agree: a
swap's deltas are positive when the position receives, while a settle's
`funding` is positive when the position *pays*. The types carry the
width and the asset; only the field can carry the direction.

**Unknown is `None`, never a guess; unreadable is an error.** A log that
is not this vocabulary's, an admin event, returns `None` and the caller
skips it. A log that *is* this vocabulary's and will not decode is an
error naming the field or the signature, because a gap in a tape is
worse than a failure and the two were one `None` until #146.

**Who emitted a log is part of what it is.** A topic names an event only
within an ABI, so a perp's or a controller's event is a market's only
from that market's own perp or controller. The tape and the feed decode
by emitter, and a log from any other address is read as the beacon's or
the pool's or not at all. A receipt's payouts take the controller's route
only from the controller the caller bound, and a transfer only from its
USDC. `decode_log` reads a bare log
by its topic alone, for a caller that holds no addresses.

## The mental model

A market's life is a sequence of events, and every event is one of a
small number of kinds.

**Position events** say what happened to one position: opened, adjusted,
closed, converted, liquidated, backstopped, for makers and takers. A
taker event carries the swap that caused it, a `V1Swap`: the two deltas,
the price the pool ended at, and the fee legs exactly. An event that
settles a position carries the row it left. Every one names the position
id; most name its owner too, but a liquidation names its fee recipient
and a backstop names the incoming holder in `pos_recipient`. The custody
timeline identifies the prior holder at the trade.

**Market events** say what the market's state became: capacity, open
interest, rates and EMAs at a touch, the cumulatives, ticks crossed or
initialized or deleted, the solvency moves. From these a consumer
reconstructs the market's live state without a read: the pool price from
the last swap, the index from the beacon, funding and the EMAs from the
last touch, open interest and capacity from their updates.

**Events from outside the Perp** belong to the market anyway: its
withdrawal controller's, since a payout is spread over the market's
events and the controller's; the PoolManager's `ModifyLiquidity`, since a
maker's liquidity change is logged by the pool with the position id as
its salt; and its `Initialize` and `Swap`, as `PoolInitialized` and
`PoolSwapped`, since they state the pool's exact price and tick, which a
liquidity change moves its amounts at.

**Governance events** say which rules were in force. A market prices,
funds, fees and bounds by six modules governance can swap, and each swap
is one `ModuleSet` naming the module. A consumer that rebuilds the market
from its events reads these to know whose fair price it was marking at.

A `MarketEvent` does not carry where it happened. Its market is the
address that emitted it, and its chain position is the log's block and
index; `history` attaches those as a `TapeEvent`, and the feed's consumer
already knows which subscription delivered it.

```text
      the present                                       the past
      ───────────                                       ────────
   WebSocket subscription                        eth_getLogs scan
   (MarketFeed, one market)                      (History, a block range)
            │                                             │
            │ raw Log, as emitted                         │ raw Log, from the archive
            └──────────────────┐         ┌────────────────┘
                               ▼         ▼
                          ┌───────────────────┐
                          │  TapeAddresses::  │   one function
                          │      decode       │   not ours → None
                          └─────────┬─────────┘   ours, unreadable → error
                                    ▼
                          ┌───────────────────┐
                          │    MarketEvent    │   every quantity its unit's type
                          └───┬───────────┬───┘
                    feed      │           │      tape: + ChainPoint
                              ▼           ▼            (block, log index)
                      consumer's loop   TapeEvent ─── in chain order
                      (live cache,           │
                       a strategy)           ▼
                                    folds: OwnershipLog, economics,
                                           a series, a reconciliation

           the same log yields the same MarketEvent from either side
```

The shape is a funnel, and the point is the neck. Two transports deliver
logs, and neither interprets them; both hand the raw log to the one
decoder and receive the same value back. Above the neck the two tenses
diverge only in what is attached: the feed's consumer already knows
which subscription delivered the event, while the tape stamps each one
with its chain point so that folds can join on order. That is why a fold
written over a tape, custody over time, a market's economics, an index
series, runs unchanged on a live stream: it was never written against a
transport, only against the vocabulary.

## The type system

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`MarketEvent`](../events.rs#L117) | one event, either tense: the same value from the same log, however delivered. A market's own and its controller's are `V1`; the beacon's print is `IndexUpdated`; the pool's creation, swaps and liquidity changes are `PoolInitialized`, `PoolSwapped` and `ModifyLiquidity`, a pool's exact price a [`SqrtPrice`](../units/DESIGN.md) | [`decode_log`](../events.rs#L195), by topic alone; [`TapeAddresses::decode`](../history/tape/DESIGN.md), by emitter, for the tape and the feed; live by [`MarketFeed::next`](../feeds/DESIGN.md) | [`TapeEvent`](../history/tape/DESIGN.md), which stamps it with its chain point. The strategy layer's live cache and folds match on it. |
| [`ModuleKind`](../events.rs#L161) | which of the six modules a `ModuleSet` names: beacon, fees, funding, margin ratios, price impact, pricing. Exhaustive, so a seventh module is a compile error in every consumer rather than an unnamed address | the decoder, from the six `Set*Module` events | nothing in the crate. A fold that rebuilds a market's state keeps the six current addresses and derives the rules in force from them. |
| [`V1Cumulatives`](../events.rs#L73) | The eight accrual words retain their units, including signed Q192 funding per square root price. | [`StateAt::cumulatives`](../client/DESIGN.md); the decoder, inside `CumulativesAccrued` | Consumers compare checkpoints in these units. |

The enum is exhaustive on purpose. A new event on the contract is a new
variant, and every `match` over the vocabulary that did not use a
wildcard fails to compile until it says what it does with it. Consumers
that fold economics should not use wildcards; consumers that only watch
one kind may.

## Edges

- From the [root](../../DESIGN.md): the one build and the unit boundary.
- From `contracts`: the ABI shapes, `v1`'s `Perp`, `WithdrawalController`
  and `IBeacon` and the PoolManager's, locked by the ABI tests. The
  decoder is the only consumer of the event bindings.
- To `feeds`: the live stream hands every log here and forwards what
  comes back. It filters by address and topic; it does not interpret.
- To [`history`](../history/DESIGN.md): the scan hands every log here
  too, and attaches the chain position to make a `TapeEvent`. The
  ownership fold, the prints and the economics above are all folds over
  this vocabulary.
- Out to the strategy layer: a live cache's event handler and a research
  tape's folds both match on `MarketEvent`. Neither decodes.

## Terminology

- **Event vocabulary**: `MarketEvent`, the set of things the market can
  say. **Decode**: log in, vocabulary out, once.
- **Position event**: about one position id. **Market event**: about the
  market's state. **Touch**: the event of an accrual,
  `RatesAndEmasRefreshed`.
- **Swap**: a taker's trade against the pool, `V1Swap`.
- **Fee legs**: the LP, protocol, creator and insurance shares of a swap's
  fee, carried exactly.
- **Emitter**: the address a log came from, which says whose ABI its
  topic is read in.
- **Unknown**: a log that is not the market's vocabulary; skipped, never
  guessed.

See [trade receipts](receipt/DESIGN.md) for decoding mined trades.

## Debts

- **`decode_log` does not check the emitter.** A perp's or a
  controller's topic from any address decodes as that event, so a caller
  holding a bare log must know where it came from. The tape and the feed
  decode through `TapeAddresses::decode`, which does.
- **The path `feeds::events` still re-exports this module** from before it
  moved to the crate root. It should go once downstream imports from the
  new path.
