# `math`: the contract's arithmetic, without the contract

Up: the [root](../../DESIGN.md). Sideways: [`client`](../client/DESIGN.md)
fills the snapshots defined here; `contracts` and `storage` are the
shapes the ports were transcribed from; `convert`, documented with
[`client`](../client/DESIGN.md), is the boundary the f64 twins cross.

## Purpose

Pure functions compute a trade's cost, a band's geometry and capacity, and the EMAs the mark is made from, out of market inputs.

It is deliberately provider-free. Nothing in `math` sees a network, a
block, or a cache; the same call with the same snapshot returns the same
result on any machine at any time, which is what makes it testable against
the chain: a port is right when it reproduces a real on-chain outcome from
the chain state before it, and the golden tests are those reproductions.

## What matters

**Exactness is binary.** The contract settles in integers with defined
rounding, so a port off by an atom disagrees with the health check, the
liquidation test or the settle the chain will perform. The arithmetic is
transcribed one-to-one in `U256` and `I256` with the contract's rounding,
overflow behaviour and order of operations, and every port is anchored to
a golden vector from real chain state: a taker swap's fill and fees
reproduced to the atom, an EMA advance matched against a live accrue.
The f64 twins exist for
simulators and dashboards and are named so that nothing exact can be
built on them by accident.

**A snapshot is a contract between a read and a computation.** The read
fills it at one block; the math trusts it completely. Every input a port
needs is a field on the snapshot, so the port's signature is its
dependency list and a missing input is a compile error, not a stale
value.

**Invariants are checked once, at the boundary.** A tick range with
`lower >= upper` is not a range, and every function that took two loose
ticks used to check it, or forgot to. `TickRange` is constructed once,
where the ticks entered, and the math downstream trusts it; every
validated value has one check, its constructor, and no unchecked twin.

**Geometry is in pool-price space; value is at the mark.** A band's
capacity, a swap's path through the tick map, and the token amounts a
band holds are all functions of the pool price and the tick grid. A
position's value, its health and its settle are functions of the mark.
The module keeps the two apart by type: `PoolSnapshot` and the capacity
math take the pool price; `Mark` carries the mark, and nothing here
converts one into the other silently.

## The mental model

There are five kinds of computation here, and each is a submodule.

**Geometry** (`tick`, `range`, `liquidity`): the pool's price grid and a
maker's place on it. Ticks map to sqrt prices exactly as Uniswap defines
them; a `TickRange` is an aligned, validated interval; liquidity is the
pool's own unit `L`, sized from collateral and converted back to the
token amounts a band holds at a price.

```text
   tick        lower                        current                        upper
               │      spacing 30              │                              │
   ────────────┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼──┼─────►
   price       1.0001^lower                pool price                 1.0001^upper
   sqrt × 2^96 √P_lower                       √P                        √P_upper

               │◄──────── L held as USD ─────►│◄────────── L held as perp ─────►│
               │  usd  = L · (√P − √P_lower)  │  perp = L · (1/√P − 1/√P_upper)  │
               │  backs longs                 │  backs shorts                    │
               └──────────────────────────────┴──────────────────────────────────┘
                          MakerBand { range: TickRange [lower, upper), liquidity: L }
```

Three coordinate systems for one axis, and the geometry lives in the
third. A tick is an integer on a grid of spacing 30; its price is
`1.0001^tick`; the pool stores the square root of that price times
`2^96`, and every amount formula is linear in that square root or in
its reciprocal. That is why liquidity `L` is the pool's own unit rather
than a token amount: for a fixed `L`, the USD a band holds below the
price is a difference of square roots and the perp it holds above is a
difference of their reciprocals, so moving the price just slides the
boundary between the two legs. The lower leg is USD waiting
to buy, so it takes the perp a long sells to close: it backs longs. The
upper leg is perp waiting to be sold, so it fills the buy a short closes
with: it backs shorts. The contract's `calcCapacityX64` names the legs
the other way round and maps them crosswise into close depth; a
`Capacity` keys each leg by the side it backs. A `MakerBand` is the range and the `L`, and every sizing
and capacity function is one of these two formulas or its inverse.

**Capacity** (`capacity`): what a band can back. The perp its liquidity
spans below the pool price backs longs, above it backs shorts, at the
price the liquidity was placed: the band adds that much to the market's
physical close depth, which every swap rotates and every trade is checked
against, and a removal takes back the removed liquidity's share at the
removal's price. The market's `capacity()` is another figure, the
utilization band, recomputed at each touch from the pool's live liquidity
inside the price-impact bounds; it gates nothing. Open interest draws on
both; headroom is the remainder; utilization is open interest over the
band, the ratio the fees module prices from.

**Pricing** (`pricing`): the three prices and the one relation. The pool
price and the index are observations; the EMAs are the contract's
smoothing of both, advanced from the last touch by the exact exponential
the contract uses; the mark is the fair price of all four. `Mark` is
those inputs at one block with the pricing module's answer, which is
what every health check prices at: the rule is the market's module and
governance can swap it, so it is read, not ported. `Emas` is the stored
pair with its touch, for a cache that follows the feed and must keep the
pair current between touches.

```text
      the pool                      the beacon
      poolState().ammPrice          index()
      ──────────┬─────────          ────┬────
                │ observed              │ observed
                ▼                       ▼
          ┌────────────┐          ┌───────────┐
          │ pool price │          │   index   │        at one block
          └─────┬──────┘          └─────┬─────┘
                │                       │
                │     stored EMAs       │
                │  (as of last touch)   │
                │     ┌───────────┐     │
                ├────►│ ema(pool) │◄────┤   advanced to the block's timestamp
                │     │ ema(index)│     │   by exp(−Δt / EMA_WINDOW)
                │     └─────┬─────┘     │
                │           │           │
                ▼           ▼           ▼
          ┌──────────────────────────────────┐
          │ fairPrice(pool, index,           │
          │           ema_pool, ema_index)   │   = the MARK
          └────────────────┬─────────────────┘
                           │
           ┌───────────────┴───────────────────┐
           ▼                                   ▼
     priced AT the mark                  lives IN pool-price space
     ──────────────────                  ────────────────────────
     health checks, valPnl               band geometry, capacity
     liquidation, backstop               the tick map, the quote
     utilization accrual                 what a trade moves
     maker equity                        where a band sits
```

Two things the picture says that the sentence cannot. The mark has a
time input: the stored EMAs are the contract's smoothing as of the last
touch, and the contract advances them to the block it is valuing at, so
between touches the mark drifts even when nothing trades, and a mark
computed from the last events alone is stale. And the fork at the bottom
is the whole reason the two prices have two names. Everything on the
left is a valuation the contract performs, and it uses the mark.
Everything on the right is geometry on the pool's own grid, and it uses
the pool price.

**The swap** (`swap`): what a taker trade does, computed by walking the
pool's tick map exactly as V4 does, in Q64.96 with V4's rounding, for the
two paths Perp City uses (exact-output buy, exact-input sell). A
`PoolSnapshot` is the pool at a block with its tick map, rejected unless
the map reconciles with the pool's active liquidity; a quote is the
trade's deltas, the price it ends at, and which constraint stopped it.

**Position arithmetic** (`position`): the taker-side derived values,
size, value, leverage, liquidation price, as plain functions over the
position's deltas. No entry price: a quote fold moves the stored USD leg,
so it stops being one. Older than the rest and shaped differently:
no snapshot, no exactness claim, f64 out. `liquidation_price` solves
`previewPosition`'s liquidatable test for the mark, fee included, from the
stored legs and the settled margin, so a quote fold does not move it, and
says which side of the price liquidates. A zero liquidation ratio is
always satisfied. For a flat position the value denominator is one atom.
The Sepolia valuation fork checks a taker's estimate against the contract's
preview on both sides of the threshold.

## The type system

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`BlockContext`](mod.rs#L48) | one header: number, hash, timestamp; what every snapshot carries | [`StateAt::block`](../client/DESIGN.md), the handle's resolved header | every snapshot here carries one, so a caller can pin further reads to its hash: [`PoolSnapshot`](swap.rs#L71), [`MarketCapacity`](capacity.rs#L64), [`Mark`](pricing.rs#L112), [`TakerQuote`](swap.rs#L113), [`BeaconIndex`](pricing.rs#L141), and [`MarketSnapshot`](../client/DESIGN.md) in `client`. |
| [`TickRange`](range.rs#L25) | `lower < upper`, both in the V4 domain, checked once at construction so every formula downstream trusts it. Built from two ticks, or from two [`Price`](../units/DESIGN.md)s through `between`, which widens them to the enclosing ticks on the pool's spacing — the band a landing zone or a corridor becomes. `geomean` is its centre, the price at which a band's two legs are worth the same | [`TickRange::new`](range.rs#L37); [`TickRange::between`](range.rs#L55), from prices; a chain read, a config, an event | [`estimate_liquidity`](liquidity.rs#L31), [`margin_for_liquidity`](liquidity.rs#L61), [`liquidity_for_capacity`](capacity.rs#L232), every formula over a band — `band_capacity` takes the range inside a `MakerBand`; [`MakerBand`](range.rs#L136), as its range; [`ExactOpenMakerParams`](../client/DESIGN.md). The strategy layer's ladders, which build one per slot. |
| [`MakerLimits`](liquidity.rs#L232) | rounded caps for both deposit legs or floors for both removal legs, with a slippage cushion in millionths | [`maker_limits`](liquidity.rs#L245) from one pool price and tick, the range and the signed liquidity change | The strategy layer passes the two typed amounts as maker open or adjust parameters. |
| [`MakerBand`](range.rs#L136) | a range with liquidity: the shape `makerDetails` stores; the one type for a band wherever it appears | [`MakerBand::new`](range.rs#L145) from a [`TickRange`](range.rs#L25); [`StateAt::maker_band`](../client/DESIGN.md), one position's band at a block | [`band_capacity`](capacity.rs#L194), what the band can back at a pool price; [`band_amounts`](liquidity.rs#L290), the tokens standing in it. [`funding_inventory_x96`](liquidity.rs#L306) preserves the fractional inventory used in funding. The strategy layer's maker views and discovered positions carry one, so a band read from the chain and a band a strategy plans are the same type. |
| [`PricePair`](pricing.rs#L38) | the contract's `(amm, index)` pair, `uint128` each, spot or EMA; narrowed from X96 with the contract's overflow rule | [`PricePair::try_from_x96`](pricing.rs#L53) from two X96 prices; [`calculate_emas`](pricing.rs#L68), the pair advanced | [`calculate_emas`](pricing.rs#L68), as the stored and the spot pair; [`Emas::stored`](pricing.rs#L191), which gives it its touch; [`Mark`](pricing.rs#L112), as its advanced EMAs. The pair is one storage word on chain and advances as one value, so it is one type here. |
| [`Mark`](pricing.rs#L112) | the pool price, the index, the EMAs advanced to the block and the pricing module's fair price of the four, from one block. The price is the module's answer by `eth_call`, not a port: governance can swap the module | [`StateAt::mark`](../client/DESIGN.md) and [`MarketReader::get_mark`](../client/DESIGN.md), which read the views and ask the module | the strategy layer's valuations and health checks, which price at the mark and never at the pool price. |
| [`BeaconIndex`](pricing.rs#L141) | the beacon's index with its update time and the market's latency, from one block: what the market's own freshness test reads | [`StateAt::beacon_index`](../client/DESIGN.md) | a caller that asks, at the timestamp it expects to land in, whether the market would refuse the index. |
| [`Emas`](pricing.rs#L180) | the stored EMA pair as two [`Price`](../units/DESIGN.md)s with the touch it is current as of: a [`PricePair`](pricing.rs#L38) that knows when it was stored; advancing it moves the touch, exactly as the contract would | [`Emas::stored`](pricing.rs#L191), from the contract's pair at its touch; [`Emas::advanced`](pricing.rs#L218), the pair at a later time against the spot prices, by the exact advance; [`StateAt::emas`](../client/DESIGN.md) | [`Emas::pair`](pricing.rs#L204), the contract's `uint128` words back. The strategy layer's live cache, which holds one, replaces it on every touch the feed reports and advances it between touches. |
| [`Capacity`](capacity.rs#L53) | one band's or the market's backing, as `calcCapacityX64` computes it floored to whole atoms: a [`PerSide`](../units/DESIGN.md) of [`PerpAtoms`](../units/DESIGN.md), so a side is read with `on` and the two legs are one field rather than two names. An alias rather than a struct: capacity and open interest are the same quantity in two roles, and the field that holds each names the role | [`band_capacity`](capacity.rs#L194) for a band; the market-wide read narrows the contract's struct | [`MarketCapacity`](capacity.rs#L64), as its capacity leg; the strategy layer's sizing, which asks what a planned band would back before placing it. |
| [`MarketCapacity`](capacity.rs#L64) | Pinned open interest, utilization band and optional physical close depth. | [`StateAt::capacity`](../client/DESIGN.md) at one block and [`MarketReader::get_capacity`](../client/DESIGN.md) at the lagged block. | Headroom and utilization for sizing. `fits_swap` debits the requested buy or filled sell and credits the fill, saturating at the view cap. `fits_maker_removal` subtracts each side's X64 band contribution and floors the remaining depth before checking both sides; its X64 depth and `last` come from the pinned reads. The strategy layer can use this for planning. The write preflight executes the contract's checks. |
| [`PoolSnapshot`](swap.rs#L71), [`TickLiquidity`](swap.rs#L25) | the pool at a block: price, active liquidity as [`LUnits`](../units/DESIGN.md), a tick map of gross `LUnits` and signed net [`LDelta`](../units/DESIGN.md), and the swap bounds. Quotes widen the module band to include the starting square-root price, as v1 permits convergence. The map reconciles with the active liquidity: the sum of the nets at or below the tick | [`StateAt::pool`](../client/DESIGN.md); [`MarketReader::get_pool_snapshot`](../client/DESIGN.md); [`with_liquidity_delta`](swap.rs#L372), the same pool with a band added or removed | its quotes, [`quote_perp`](swap.rs#L252), [`quote_to_price`](swap.rs#L299) and [`ends_on_tick`](swap.rs#L278); [`LiveTakerMarket::from_snapshot`](../feeds/DESIGN.md), which shares it block-atomically. The strategy layer's depth probes, in-memory quoting and closers, which need no provider. |
| [`QuoteConstraints`](swap.rs#L51) | Target-price quotes enforce the impact band by default and accept an optional size cap. A sell takes the largest whole-atom fill within the cap whose ending square-root price stays at or above the target and any enabled floor. | The caller supplies the constraints. | [`quote_to_price`](swap.rs#L299) reports the rule that limits the size. |
| [`TakerFeeRates`](swap.rs#L179) | the two rates a taker trade's fee bound is sized from, each a [`Ratio`](../units/DESIGN.md): the fees module's `maxSwapFee()` and the perp's `protocolFee()`; `max_total_fee` is the TS `maxTotalFeeFor` with the product, round-up and slack in `U256` and a checked conversion back to USDC atoms | [`StateAt::taker_fee_rates`](../client/DESIGN.md) and [`MarketReader::get_taker_fee_rates`](../client/DESIGN.md), at one pinned head block, through [`TakerFeeRates::new`](swap.rs#L188), its one constructor (the struct is `#[non_exhaustive]`, so a third rate is not a break) | nothing in the crate takes one: the taker writes in `client` call `max_total_fee` on it to turn a `MaxTotalFee` volume into the bound on the wire. |
| [`TakerQuote`](swap.rs#L113), [`QuoteLimit`](swap.rs#L34) | a swap's outcome and the rule that stopped it: the limit that bound the trade is named, not inferred, and the depth it ends on is an [`LUnits`](../units/DESIGN.md) rather than a bare integer beside the atom counts | [`quote_perp`](swap.rs#L252) and [`quote_to_price`](swap.rs#L299) on a [`PoolSnapshot`](swap.rs#L71) | nothing in the crate. The strategy layer turns [`amt1_limit`](swap.rs#L148) into a trade's limit and reads the `QuoteLimit` it carries to know why a size was cut. |
| [`LiquidationMark`](position.rs#L127) | where a taker's mark turns it liquidatable: `Below` or `Above` a price, or `Always` or `Never`. A side and a price rather than a bare price, because the side follows the position's sign and whether the ratio and fee pass 100%, and a lone number could not say which | [`liquidation_price`](position.rs#L189), from the stored legs, the settled margin, the ratio and the fee | nothing in the crate. The strategy layer, for display; `previewPosition().liquidatable` decides at the boundary. |

Two conventions carry the exactness claim. A quantity's unit is its type, from
[`units`](../units/DESIGN.md), and the `f64` twin names itself so:
`usdc()` beside `atoms()`; where no unit
type exists yet a wire suffix (`_x96`, `_e6`) stands in, exact in the
contract's encoding, until the type lands. And every port's doc names the
contract function and commit it transcribes, so a contract change is a search.

## Efficiency

This module spends no requests and reads no clock; its currency is time
on the caller's thread, all of it integer arithmetic in `U256` and `I256`,
with no allocation on the hot path beyond the tick map a snapshot owns.

- **A swap quote walks the tick map.** Cost is linear in the initialized
  ticks the trade crosses, each step a few 512-bit multiply-divides. The
  map itself is fixed by the tick spacing: at spacing 30 the whole
  domain is 36 bitmap words, so a `PoolSnapshot` is small and a quote
  over it is microseconds, which is what lets a taker quote in memory on
  every event.
- **An EMA advance is one exponential.** A Solady `expWad` and two
  weighted sums: cheap enough to compute at every read rather than cache.
- **Geometry is closed-form.** Capacity, band amounts and liquidity
  sizing are single formulas in square-root prices; the inverse for a
  capacity target is a division, not a search.

## Edges

- From the [root](../../DESIGN.md): exactness, the unit boundary, the
  snapshot shape.
- From [`client`](../client/DESIGN.md): every snapshot here is filled by
  a read there. The contract between the two is the snapshot type; `math`
  never learns where its inputs came from.
- To `contracts`: the Solidity each port transcribes, and the ABI structs
  a snapshot's fields are narrowed from. `storage` derives the slots the
  stored EMAs and the tick map are read from; the math does not know a
  slot exists.
- To `convert`, which is [`client`](../client/DESIGN.md)'s: the f64 twins
  and the unit conversions live at the surface. `math` produces exact values and offers f64 accessors;
  `convert` is where a caller's human input becomes a wire unit.
- Out to the strategy layer: a strategy's band is a `MakerBand`, its
  sizing goes through `estimate_liquidity`, its quoting through
  `PoolSnapshot`. The layer above ports no contract math; where a
  consumer once did, that was the defect this module fixes.

## Terminology

- **Range**: a validated tick interval, half-open. **Band**: a range with
  liquidity. **Liquidity**: the pool's unit `L`.
- **Sqrt price**: `sqrt(price) × 2^96`. **Tick**: `price = 1.0001^tick`,
  aligned to the spacing.
- **Capacity**: what a band can back, at the price it was placed; the
  market's `capacity()` is the utilization band, recomputed at each
  touch. **Headroom**:
  capacity less open interest. **Utilization**: open interest over
  capacity.
- **Pool price, index, EMAs, mark, fair price**: as the root defines them;
  this module is their home. **Advance**: moving the stored EMAs from the
  last touch to a timestamp by the contract's exponential.
- **Tick map**: the pool's initialized ticks with their gross and net
  liquidity; **reconcile**: the check that the map's net up to the current
  tick equals the pool's active liquidity.
- **Quote**: a simulated swap's outcome; **limit**: the constraint that
  stopped it.
- **Funding inventory** is a band’s perp exposure in Q96. Each reciprocal square root price is floored before multiplying the difference by liquidity.
- **Golden vector**: a real on-chain outcome a port must reproduce exactly.
## Accepted structure

- `MarketCapacity` returns headroom in `PerpAtoms`. Its `fits_swap` takes requested and filled sizes in the same unit. For removals, `band_capacity_x64` takes a `MakerBand` and the current `SqrtPrice`. Its `PerSide<U256>` result preserves all 64 fractional bits until `fits_maker_removal` rounds down the remaining depth.
- **`Emas` and `PricePair` convert both ways.** `stored` lifts the
  contract's two `uint128` words into prices that know their touch and
  `pair` narrows them back for the arithmetic that is transcribed over the
  contract's width. One is the wire shape and the other the same two
  numbers as the types the rest of the crate speaks; neither direction is
  a conversion with two homes.

## Debts

- **`position` is inexact.** `f64` over loose deltas, with no snapshot.
  The health port the [root](../../DESIGN.md) owes answers its questions
  exactly, and it goes then.
- **`PoolSnapshot` carries the swap bounds as four loose fields.** The
  protocol's terminal prices and the price-impact module's bounds are
  two pairs with different provenance and should be two validated values.
