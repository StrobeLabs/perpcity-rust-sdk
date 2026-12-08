# A market's authorities, at a block

Up: the [client](../../DESIGN.md). The reads are on [`StateAt`](../../DESIGN.md).

A market is a proxy with an owner and a governor. The owner can replace the implementation until the governor abdicates upgrades. The governor sets the modules and the withdrawal controller. The chain's guard registers the proxy for its pool. The authority reads identify who holds each power and which implementation the proxy runs at the requested block. Before increasing a USDC allowance, the client compares that implementation with the configured Perp implementation.

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`V1Authority`](../authority.rs#L24) | the owner, the governor, the fee manager, the controller, the donation permission and whether `upgradeToAndCall` is abdicated, all at one block | [`StateAt::authority`](../../DESIGN.md), one multicall | The strategy layer, which decides what a market's counterparties can change under it. |
| [`V1FeeFund`](../authority.rs#L48) | the insurance reserve and the two finalized fee claims, held apart from active collateral | [`StateAt::fee_fund`](../../DESIGN.md) | The strategy layer; a creator or the protocol collects what it states. |

## Accepted structure

- **The implementation is a storage read.** The proxy has no view for it; `StateAt::implementation` reads the ERC-1967 slot at the handle's block, and a test holds the slot to its definition.
