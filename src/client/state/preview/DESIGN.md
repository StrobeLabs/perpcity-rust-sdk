# Previews and close depth, at a block

The [client](../../DESIGN.md) pins valuation inputs and each preview to the handle’s block hash. The first nonempty read also verifies the market’s pool key and guard registration at head. A position preview returns the fifteen contract fields. The single and batch previews read a revert the same way: the missing-position revert is an empty row, and other reverts retain their bytes and selector classification. Batch previews preserve one outcome per input ID, including market identity failures. An empty batch reads nothing. The single preview checks execution evidence before classifying unavailable state. Each multicall holds up to 32 previews. On the Arbitrum Sepolia fork in `v1_valuation_fork`, individual previews reached 211,000 gas rounded up, and 32 calls across four open positions reached 1.9 million gas after an hour of accrual. Maker utilization tick walks make this cost market-dependent. Both preview paths require exactly fifteen words. Physical close capacity reports long and short depth in perp atoms. The X64 depth comes from the two `physicalCap` storage words, because the view rounds down and caps at `u128::MAX`; with `fundingState().makerLiquidity` it supplies the inputs of [`MarketCapacity::fits_maker_removal`](../../../math/DESIGN.md).

| Type | Invariant | Produced by | Consumed by |
|---|---|---|---|
| [`v1::PositionPreview`](../../../contracts/v1.rs#L28) | The contract's settled balances, mark, valuation and full-size risk flags at the block. | [`StateAt::preview_position`](../../DESIGN.md) and [`StateAt::preview_positions`](../../DESIGN.md). | The strategy layer's position reports and liquidation and backstop sweeps. |
| [`v1::FundingState`](../../../contracts/v1.rs#L28) | Signed perp base and maker inventory in Q96, plus total maker liquidity. | [`StateAt::funding_state`](../../DESIGN.md) reads all three at one block. | The strategy layer can compare these balances with the raw position legs and the fractional inventory of all open bands at this block. |
| [`TvlCap`](mod.rs#L24) | The collateral cap and the accounted TVL in USDC atoms. | [`StateAt::tvl_cap`](../../DESIGN.md) reads both at one block. | [`TvlCap::allows_deposit`](mod.rs#L33) checks the inclusive limit for the strategy layer. |

## Accepted structure

Position reports take the mark and health flags from the same preview. Action
sweeps use the flags and maker role to identify candidates. The exact write's
preflight checks the conditions for execution. The stored row and maker band
continue to provide sizes and checkpoints for writes and replay.

`TvlCap` is a terminal read for the strategy layer. `allows_deposit` takes the
deposit in the same units as the cap. `physical_close_capacity_x64` reads two
unrounded storage words for planning queries.

## Debts

- Exposure reporting needs a v1 liquidation-distance calculation. The
  contract preview reports eligibility at its block's mark. A mark sweep
  needs a separate model of valuation and liquidation fees at candidate
  prices, with fork parity for maker and taker positions.
