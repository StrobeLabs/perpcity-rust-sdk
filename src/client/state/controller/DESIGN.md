# The withdrawal controller, at a block

Up: the [client](../../DESIGN.md). The reads are on [`StateAt`](../../DESIGN.md).

A market routes payouts through a withdrawal controller, whole: a payout is paid at once when all of it fits the token bucket and releases are not paused, and otherwise all of it is escrowed as one claim. Anyone can release it once the challenge window has elapsed, the claim is pending and both the claim and releases are unpaused. With no controller configured, the market pays the recipient directly. The governor can replace the controller, and claims stay with the one that escrowed them. The controller-state and claim reads, and `PerpClient::release_claim`, verify the controller's market by its `perp()`, which the controller fixes at initialization, so a controller the market replaced still serves it. `ExitRateLimit::available_at` and `WithdrawalClaim::ready_at` are the controller's `_refresh` and `_matured`, in integers.

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`WithdrawalControllerState`](../controller.rs#L93) | one controller's challenge window, bucket, pauses, reserved total and next claim id, read in one multicall at one block; the controller serves this market | [`StateAt::withdrawal_controller_state`](../../DESIGN.md) | The strategy layer, which decides when a claim can be released and whether a payout would be instant. |
| [`ExitRateLimit`](../controller.rs#L63) | the bucket as stored: `available` is as of `last_updated`, before the refill since | `StateAt::withdrawal_controller_state`, inside the state it returns | [`WithdrawalControllerState`](../controller.rs#L93), which holds it; [`ExitRateLimit::available_at`](../controller.rs#L81), the bucket at a timestamp. The strategy layer reads it. |
| [`WithdrawalClaim`](../controller.rs#L32) | one escrowed payout as stored, for an id a claim was created under, read with the controller's `perp()` in one multicall; the controller serves this market; a status the build lacks is an error, not a claim | [`StateAt::claim`](../../DESIGN.md), `None` for an unused id | [`WithdrawalClaim::ready_at`](../controller.rs#L54), under a challenge window. The strategy layer reads it. |
| [`ClaimStatus`](../controller.rs#L20) | Lifecycle of a recorded claim. An unused ID is `Option::None` from the claim read. | The wire enum mapped inside `StateAt::claim` after verifying the controller. | [`WithdrawalClaim`](../controller.rs#L32) carries it so callers can identify pending claims. |

## Accepted structure

- **The controller is an argument.** A payout names the controller it was escrowed in, which after a replacement is not the market's current one; a read that looked the controller up would read the wrong claims.
- **The window is not on the claim.** The contract checks a claim against its current window at the release, so `ready_at` takes the window read now.

The Sepolia tape fork checks `available_at` against the controller at the predicted amount and one atom above it. It also checks a claim release on both sides of `ready_at`.
