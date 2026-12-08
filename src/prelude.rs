//! Convenience re-export of the SDK's everyday public surface.
//!
//! `use perpcity_sdk::prelude::*;` pulls in the same items already
//! available individually at the crate root (see `lib.rs`'s own
//! `#[doc(inline)] pub use` blocks) — this module just bundles them behind
//! one import instead of naming each one: the client, readers and
//! transport (`PerpClient`, `ChainReader`, `MarketReader`, `StateAt`,
//! `HftTransport`, `TransportConfig`, `TxBuilder`), the
//! well-known chain ids/addresses (`ARBITRUM_CHAIN_ID`,
//! `ARBITRUM_SEPOLIA_USDC`, ...), errors (`PerpCityError`, `Result`,
//! `ContractError`, `TransactionError`, `ValidationError`, `RevertClass`), gas/urgency
//! (`GasLimits`, `Urgency`), the event vocabulary and the feed that
//! streams it (`MarketEvent`, `decode_log`, `MarketFeed`, ...), the
//! client-facing params/result types
//! (`ExactOpenTakerParams`, `ExactOpenMakerParams`, `SolvencyState`, ...),
//! a position's stored row (`PositionRow`), the market's margin-ratio
//! thresholds (`MarginRatios`, `MarginRatioTriple`), liquidity sizing
//! (`estimate_liquidity`, `amounts_for_liquidity`), a maker's geometry (`TickRange`,
//! `MakerBand`), taker capacity (`Side`, `Capacity`, `MarketCapacity`,
//! `band_capacity`, `liquidity_for_capacity`), the
//! contract's mark (`Mark`, `Emas`), the
//! units every exact figure is denominated in (`UsdcAtoms`, `UsdcDelta`,
//! `PerpAtoms`, `PerpDelta`, `Price`, `SqrtPrice`), and tick/price
//! conversion (`price_to_tick`, `tick_to_price`, ...).
//!
//! It re-exports exactly that set, nothing more: lower-level ABI/
//! contract-interface types (`contracts::*`) and the fine-grained
//! `math::swap`/`convert` helpers are not included, since they're reached
//! for far less often than everything above.

#[doc(no_inline)]
pub use crate::{
    ARBITRUM_CHAIN_ID, ARBITRUM_POOL_MANAGER, ARBITRUM_SEPOLIA_CHAIN_ID,
    ARBITRUM_SEPOLIA_POOL_MANAGER, ARBITRUM_SEPOLIA_USDC, ARBITRUM_SEPOLIA_V1_PERP_FACTORY,
    ARBITRUM_SEPOLIA_V1_PERP_FACTORY_BLOCK, ARBITRUM_SEPOLIA_V1_PERP_GUARD_HOOK,
    ARBITRUM_SEPOLIA_V1_PERP_IMPL, ARBITRUM_SEPOLIA_V1_WITHDRAWAL_CONTROLLER_IMPL, ARBITRUM_USDC,
    ARBITRUM_V1_PERP_FACTORY, ARBITRUM_V1_PERP_FACTORY_BLOCK, ARBITRUM_V1_PERP_GUARD_HOOK,
    ARBITRUM_V1_PERP_IMPL, ARBITRUM_V1_WITHDRAWAL_CONTROLLER_IMPL, BlockContext, BlockHeaderFeed,
    Bounds, Capacity, ChainDeployments, ChainReader, ContractError, Earnings, Emas,
    ExactAdjustMakerParams, ExactAdjustTakerParams, ExactOpenMakerParams, ExactOpenTakerParams,
    Factor, FeeGrowth, Fees, Funding, FundingRate, GasLimits, HftTransport, LDelta, LUnits,
    LiveTakerMarket, LiveTakerMarketPublisher, MAX_ROW_BATCH, MakerBand, MarginRatioTriple,
    MarginRatios, Mark, MarketCapacity, MarketConfig, MarketEvent, MarketFeed, MarketReader,
    MarketSnapshot, OpenInterest, PerSide, PerpAtoms, PerpCityError, PerpClient, PerpDelta,
    PositionRow, Price, Ratio, Result, RevertClass, RowOutcome, Share, Side, SolvencyState,
    SqrtPrice, StateAt, TickRange, TransactionError, TransportConfig, TxBuilder, Urgency,
    UsdcAtoms, UsdcDelta, UtilizationRate, ValidationError, align_tick_down, align_tick_up,
    amounts_for_liquidity, band_capacity, decode_log, estimate_liquidity, get_sqrt_ratio_at_tick,
    get_tick_at_sqrt_ratio, liquidity_for_capacity, margin_for_liquidity, price_to_tick,
    tick_to_price,
};
