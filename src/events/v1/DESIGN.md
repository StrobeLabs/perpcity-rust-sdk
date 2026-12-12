# A market's own events

Up: [`events`](../DESIGN.md). The shapes are the [contracts](../../contracts/DESIGN.md)' `v1` bindings.

`TapeAddresses::decode` checks the emitter before selecting the ABI. A caller using `decode_v1_perp_log` or `decode_v1_controller_log` directly supplies that provenance. Each decoder is an exhaustive match over the binding's generated event interface, so an event added to the ABI does not compile until it has a variant, and a topic the ABI lacks is `None` for the caller to treat as a gap. The six module setters are one variant; every other event keeps the contract's name.

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`V1Event`](../v1.rs#L123) | one event of a market's `Perp` or `WithdrawalController`, every one of both ABIs, each quantity in its unit's type holding the contract's integer | [`decode_v1_perp_log`](../v1.rs#L460) and [`decode_v1_controller_log`](../v1.rs#L476), one log each | `MarketEvent::V1`, which the tape stamps with its chain point; custody and the lenses in [history/tape](../../history/tape/DESIGN.md). The strategy layer matches on it. |
| [`V1Swap`](../v1.rs#L27) | a taker swap's two legs, the pool price after it, its nominal fees, and what the fee fund finally took | the decoders, inside the three taker events | [`Swap`](../../history/tape/DESIGN.md), the swaps lens's record, which carries it whole; `MarketReplay::apply`, which opens a taker at its perp leg. The strategy layer. |
| [`V1PositionState`](../v1.rs#L52) | a position's stored row after an event: both legs, settled margin, funding checkpoint | the decoders, inside the events that settle a position | `MarketReplay::apply`, which takes it as the position's stored row, whole, since the event states every field together; the strategy layer, which keeps a position's row current from its events. |
| [`V1MakerFunding`](../v1.rs#L65) | a maker's two range-funding checkpoints, X96 and X192, each typed as such | the decoders, inside the maker events | `MarketReplay::apply`, which takes both checkpoints as the maker's range funding, together, as `makerDetails` stores them; the strategy layer. |
| [`V1MakerChange`](../v1.rs#L75), [`V1TakerChange`](../v1.rs#L100) | the payload several events share whole: `MakerAdjusted`, `MakerClosed` and `MakerConverted`; `TakerAdjusted` and `TakerClosed` | the decoders | `MarketReplay::apply`, which applies the settled row, the range funding and the liquidity a change carries in one step, since the contract wrote them together; the strategy layer; the variant says which event it was. |

## Accepted structure

- **Recognized logs must match the ABI encoding.** The decoded event's canonical topics and data are checked against the input before it becomes a market event.

- **One vocabulary for two contracts.** A payout is spread over the market's events and its controller's, read together, so the controller's eleven events are variants of the same enum and one tape row type carries both.
- **The shared payloads are structs, the rest are fields.** Three maker events and two taker events have identical field lists; a struct each keeps them from drifting. The others stay inline, as `MarketEvent`'s do.
