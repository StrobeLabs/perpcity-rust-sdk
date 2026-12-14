//! Position-level math: size, value, leverage, liquidation price.
//!
//! All functions are pure and take Alloy primitives (`I256`) for on-chain
//! signed values and `f64` for pre-converted human-readable values (margin,
//! ratios). No structs — just functions.
//!
//! # On-chain representation
//!
//! Position deltas are signed 256-bit integers scaled by 1e6:
//! - `perp_delta`: positive = long, negative = short (in base units × 1e6)
//! - `usd_delta`: positive = received USD, negative = paid USD (in USDC × 1e6)
//!
//! Margin and fee ratios are pre-converted to `f64` by the caller.

use alloy::primitives::I256;

use crate::units::Ratio;

/// Scale factor for on-chain 6-decimal values.
const SCALE_1E6: f64 = 1_000_000.0;

/// Convert an `I256` to `f64`.
///
/// For values that fit in `i128` (which covers all practical position sizes),
/// this is a direct cast. Returns `±inf` for values beyond `i128` range.
#[inline]
fn i256_to_f64(x: I256) -> f64 {
    // Fast path: all realistic position sizes fit in i64 → single scvtf instruction
    if let Ok(narrow) = i64::try_from(x) {
        return narrow as f64;
    }
    i256_to_f64_slow(x)
}

/// Slow path for I256 → f64 conversion (values beyond i64 range).
#[cold]
#[inline(never)]
fn i256_to_f64_slow(x: I256) -> f64 {
    if let Ok(narrow) = i128::try_from(x) {
        return narrow as f64;
    }
    // Fallback: convert via absolute value.
    let is_neg = x.is_negative();
    let abs = x.unsigned_abs();
    if let Ok(narrow) = u128::try_from(abs) {
        let f = narrow as f64;
        return if is_neg { -f } else { f };
    }
    // Beyond u128 range: return infinity as a sentinel.
    if is_neg {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    }
}

/// Calculate the position size in base units (not scaled).
///
/// ```text
/// size = perp_delta / 1e6
/// ```
///
/// Positive = long, negative = short.
///
/// # Examples
///
/// ```
/// # use perpcity_sdk::math::position::position_size;
/// # use alloy::primitives::I256;
/// let size = position_size(I256::try_from(2_500_000i64).unwrap());
/// assert!((size - 2.5).abs() < 1e-6);
/// ```
#[inline]
pub fn position_size(perp_delta: I256) -> f64 {
    i256_to_f64(perp_delta) / SCALE_1E6
}

/// The value of a taker's perp leg at a mark, as `v1.0.0` values a taker
/// for its health.
///
/// ```text
/// value = |size| × mark_price
/// ```
///
/// A maker's value also counts its band; read it from `previewPosition`.
///
/// # Examples
///
/// ```
/// # use perpcity_sdk::math::position::position_value;
/// # use alloy::primitives::I256;
/// let val = position_value(I256::try_from(1_000_000i64).unwrap(), 1600.0);
/// assert!((val - 1600.0).abs() < 0.001);
/// ```
#[inline]
pub fn position_value(perp_delta: I256, mark_price: f64) -> f64 {
    let size = position_size(perp_delta);
    size.abs() * mark_price
}

/// Calculate the leverage of a position.
///
/// ```text
/// leverage = position_value / equity
/// ```
///
/// `equity` is the position's, as `previewPosition` reports it. Returns
/// `f64::INFINITY` if it is ≤ 0.
///
/// # Examples
///
/// ```
/// # use perpcity_sdk::math::position::leverage;
/// let lev = leverage(1000.0, 100.0);
/// assert!((lev - 10.0).abs() < 0.001);
/// ```
#[inline]
pub fn leverage(position_value: f64, equity: f64) -> f64 {
    if equity <= 0.0 {
        return f64::INFINITY;
    }
    position_value / equity
}

/// Where a taker's mark turns it liquidatable, from [`liquidation_price`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LiquidationMark {
    /// Liquidatable once the mark falls below this price.
    Below(f64),
    /// Liquidatable once the mark rises above this price.
    Above(f64),
    /// Liquidatable at every mark.
    Always,
    /// Liquidatable at no mark.
    Never,
}

/// Where a taker turns liquidatable as the mark `P` moves, by `v1.0.0`'s
/// rule (`PerpPreviewLogic.previewPosition`): equity less the nominal
/// liquidation fee falls below the liquidation ratio of the value, both
/// at the mark.
///
/// ```text
/// margin + usd + perp·P − fee·|perp|·P < ratio·|perp|·P
/// margin + usd < ((ratio + fee)·|perp| − perp)·P
/// ```
///
/// A short is liquidatable above the price. A long is liquidatable below
/// it while the ratio and fee together stay under 100%, and above it once
/// they pass 100%, where the fee grows faster than the equity. A threshold
/// at or below zero is a position every mark or none liquidates.
/// A zero liquidation ratio is always satisfied. A flat position uses
/// one atom as the ratio denominator, as the contract does.
///
/// Legs and margin are as stored, so a quote fold, which moves quote into
/// margin without changing equity, leaves the price where it was.
/// `settled_margin` is margin net of the funding and utilization accrued
/// since the last touch (`previewPosition().settledMargin`), so the price
/// drifts between touches. The chain floors the ratio and rounds the fee
/// in integers; at the boundary `previewPosition().liquidatable` decides.
///
/// # Arguments
///
/// - `perp_delta`, `usd_delta`: the stored legs (I256, scaled 1e6)
/// - `settled_margin`: settled margin in USDC (human-readable f64), which
///   can be negative
/// - `liquidation_margin_ratio`: the taker liquidation ratio
/// - `liquidation_fee`: the fees module's `liqFee()`
///
/// # Examples
///
/// ```
/// # use perpcity_sdk::math::position::{LiquidationMark, liquidation_price};
/// # use perpcity_sdk::Ratio;
/// # use alloy::primitives::I256;
/// // Long 1 ETH for $1500 with $100 margin, 2.5% ratio, 1% fee:
/// // (100 − 1500) / (0.035 − 1) = 1450.78
/// let liq = liquidation_price(
///     I256::try_from(1_000_000i64).unwrap(),
///     I256::try_from(-1_500_000_000i64).unwrap(),
///     100.0,
///     Ratio::from_e6(25_000)?,
///     Ratio::from_e6(10_000)?,
/// );
/// assert!(matches!(liq, LiquidationMark::Below(p) if (p - 1450.78).abs() < 0.01));
/// # Ok::<(), perpcity_sdk::ValidationError>(())
/// ```
#[inline]
pub fn liquidation_price(
    perp_delta: I256,
    usd_delta: I256,
    settled_margin: f64,
    liquidation_margin_ratio: Ratio,
    liquidation_fee: Ratio,
) -> LiquidationMark {
    if liquidation_margin_ratio == Ratio::ZERO {
        return LiquidationMark::Never;
    }
    if perp_delta.is_zero() {
        let equity_atoms = (settled_margin * SCALE_1E6).round() + i256_to_f64(usd_delta);
        let minimum_atoms = liquidation_margin_ratio.e6().div_ceil(1_000_000);
        return if equity_atoms < f64::from(minimum_atoms) {
            LiquidationMark::Always
        } else {
            LiquidationMark::Never
        };
    }
    let size = position_size(perp_delta);
    let cover = settled_margin + i256_to_f64(usd_delta) / SCALE_1E6;
    // The slope's rate in integers, so a ratio and fee that sum to 100%
    // give a slope of exactly zero.
    let rate_e6 = i64::from(liquidation_margin_ratio.e6()) + i64::from(liquidation_fee.e6());
    let slope_e6 = if size > 0.0 {
        rate_e6 - 1_000_000
    } else {
        rate_e6 + 1_000_000
    };
    let slope = size.abs() * slope_e6 as f64 / SCALE_1E6;
    if slope > 0.0 && cover > 0.0 {
        LiquidationMark::Above(cover / slope)
    } else if slope < 0.0 && cover < 0.0 {
        LiquidationMark::Below(cover / slope)
    } else if slope < 0.0 || (slope == 0.0 && cover >= 0.0) {
        LiquidationMark::Never
    } else {
        LiquidationMark::Always
    }
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// 2.5%, the liquidation ratio these fixtures use.
    fn liq_ratio() -> Ratio {
        Ratio::from_e6(25_000).unwrap()
    }

    // Helper to make I256 from i64 without verbosity.
    fn i(val: i64) -> I256 {
        I256::try_from(val).unwrap()
    }

    // ── i256_to_f64 ──────────────────────────────────────────────

    #[test]
    fn i256_to_f64_positive() {
        assert!((i256_to_f64(i(1_000_000)) - 1_000_000.0).abs() < 0.5);
    }

    #[test]
    fn i256_to_f64_negative() {
        assert!((i256_to_f64(i(-1_000_000)) - (-1_000_000.0)).abs() < 0.5);
    }

    #[test]
    fn i256_to_f64_zero() {
        assert_eq!(i256_to_f64(I256::ZERO), 0.0);
    }

    #[test]
    fn i256_to_f64_beyond_i128() {
        // Positive beyond i128 but within u128: the unsigned fallback path
        // must produce a finite result (not the infinity sentinel).
        let beyond_i128 = I256::try_from(i128::MAX).unwrap() + I256::try_from(1i64).unwrap();
        let f = i256_to_f64(beyond_i128);
        assert!(f.is_finite());
        assert!(f > 0.0);

        // Beyond u128 range entirely: returns infinity sentinel.
        assert_eq!(i256_to_f64(I256::MAX), f64::INFINITY);
        assert_eq!(i256_to_f64(I256::MIN), f64::NEG_INFINITY);
    }

    // ── position_size ────────────────────────────────────────────

    #[test]
    fn position_size_basic() {
        let size = position_size(i(2_500_000));
        assert!((size - 2.5).abs() < 1e-6);
    }

    #[test]
    fn position_size_negative() {
        let size = position_size(i(-1_000_000));
        assert!((size - (-1.0)).abs() < 1e-6);
    }

    #[test]
    fn position_size_zero() {
        assert_eq!(position_size(I256::ZERO), 0.0);
    }

    #[test]
    fn position_size_fractional_eth() {
        // 0.001 ETH = 1000 on-chain
        let size = position_size(i(1_000));
        assert!((size - 0.001).abs() < 1e-9);
    }

    // ── position_value ───────────────────────────────────────────

    #[test]
    fn position_value_basic() {
        // 1 ETH at mark price 1600 → value = 1600
        let val = position_value(i(1_000_000), 1600.0);
        assert!((val - 1600.0).abs() < 0.001);
    }

    #[test]
    fn position_value_short() {
        // Short 1 ETH at mark 1600 → value still 1600 (absolute)
        let val = position_value(i(-1_000_000), 1600.0);
        assert!((val - 1600.0).abs() < 0.001);
    }

    #[test]
    fn position_value_half_eth() {
        let val = position_value(i(500_000), 2000.0);
        assert!((val - 1000.0).abs() < 0.001);
    }

    // ── leverage ─────────────────────────────────────────────────

    #[test]
    fn leverage_basic() {
        let lev = leverage(1000.0, 100.0);
        assert!((lev - 10.0).abs() < 0.001);
    }

    #[test]
    fn leverage_1x() {
        let lev = leverage(1000.0, 1000.0);
        assert!((lev - 1.0).abs() < 0.001);
    }

    #[test]
    fn leverage_zero_margin() {
        assert!(leverage(1000.0, 0.0).is_infinite());
    }

    #[test]
    fn leverage_negative_margin() {
        assert!(leverage(1000.0, -50.0).is_infinite());
    }

    // ── liquidation_price ────────────────────────────────────────

    /// 1%, the liquidation fee these fixtures use.
    fn liq_fee() -> Ratio {
        Ratio::from_e6(10_000).unwrap()
    }

    /// `previewPosition`'s test in f64: equity less the nominal fee below
    /// the ratio of the value, at mark `p`.
    fn liquidatable(perp: i64, usd: i64, margin: f64, p: f64, ratio: Ratio, fee: Ratio) -> bool {
        let size = perp as f64 / SCALE_1E6;
        let value = size.abs() * p;
        let equity = margin + size * p + usd as f64 / SCALE_1E6;
        equity - fee.fraction() * value < ratio.fraction() * value
    }

    /// `actual` is `expected`: the same variant, its price within float
    /// noise.
    fn assert_mark(actual: LiquidationMark, expected: LiquidationMark) {
        match (actual, expected) {
            (LiquidationMark::Below(a), LiquidationMark::Below(e))
            | (LiquidationMark::Above(a), LiquidationMark::Above(e)) => {
                assert!((a - e).abs() < 1e-6, "{a} != {e}");
            }
            _ => assert_eq!(actual, expected),
        }
    }

    fn long_at_1500(margin: f64) -> LiquidationMark {
        liquidation_price(
            i(1_000_000),
            i(-1_500_000_000),
            margin,
            liq_ratio(),
            liq_fee(),
        )
    }

    #[test]
    fn liquidation_price_long() {
        // (100 − 1500) / (0.025 + 0.01 − 1)
        assert_mark(long_at_1500(100.0), LiquidationMark::Below(1_400.0 / 0.965));
    }

    #[test]
    fn liquidation_price_short() {
        // (100 + 1500) / (0.025 + 0.01 + 1)
        let liq = liquidation_price(
            i(-1_000_000),
            i(1_500_000_000),
            100.0,
            liq_ratio(),
            liq_fee(),
        );
        assert_mark(liq, LiquidationMark::Above(1_600.0 / 1.035));
    }

    #[test]
    fn liquidation_price_values_at_the_mark_not_the_entry() {
        // Without a fee: v0's entry-notional rule gave 1437.5 here.
        let liq = liquidation_price(
            i(1_000_000),
            i(-1_500_000_000),
            100.0,
            liq_ratio(),
            Ratio::ZERO,
        );
        assert_mark(liq, LiquidationMark::Below(1_400.0 / 0.975));
    }

    /// Each threshold is where the preview's test turns, on the side the
    /// variant names; a 100% fee turns a long's side.
    #[test]
    fn liquidation_price_is_where_the_preview_turns() {
        let full_fee = Ratio::from_e6(1_000_000).unwrap();
        for (perp, usd, margin, fee) in [
            (2_500_000, -3_750_000_000, 120.0, liq_fee()),
            (-2_500_000, 3_750_000_000, 120.0, liq_fee()),
            (1_000_000, -1_500_000_000, 1_600.0, full_fee),
        ] {
            let liq = liquidation_price(i(perp), i(usd), margin, liq_ratio(), fee);
            let (price, below_turns) = match liq {
                LiquidationMark::Below(price) => (price, true),
                LiquidationMark::Above(price) => (price, false),
                other => panic!("{perp}: a threshold, not {other:?}"),
            };
            let at = |p: f64| liquidatable(perp, usd, margin, p, liq_ratio(), fee);
            assert_eq!(at(price * (1.0 - 1e-9)), below_turns, "{perp} below");
            assert_eq!(at(price * (1.0 + 1e-9)), !below_turns, "{perp} above");
        }
    }

    #[test]
    fn liquidation_price_ignores_a_quote_fold() {
        // Folding 40 USDC of loss moves it from the quote leg into margin.
        let after = liquidation_price(
            i(1_000_000),
            i(-1_460_000_000),
            60.0,
            liq_ratio(),
            liq_fee(),
        );
        assert_mark(after, long_at_1500(100.0));
    }

    #[test]
    fn liquidation_price_takes_a_negative_settled_margin() {
        // Funding owed past the margin: liquidatable above the entry.
        let liq = long_at_1500(-10.0);
        assert_mark(liq, LiquidationMark::Below(1_510.0 / 0.965));
        assert!(matches!(liq, LiquidationMark::Below(p) if p > 1500.0));
    }

    #[test]
    fn liquidation_price_long_covered_at_every_price_is_never() {
        // Margin covers the quote leg: no positive mark liquidates it.
        let liq = liquidation_price(i(1_000_000), i(-100_000_000), 200.0, liq_ratio(), liq_fee());
        assert_eq!(liq, LiquidationMark::Never);
    }

    #[test]
    fn liquidation_price_short_underwater_at_every_price_is_always() {
        let liq = liquidation_price(
            i(-1_000_000),
            i(100_000_000),
            -150.0,
            liq_ratio(),
            liq_fee(),
        );
        assert_eq!(liq, LiquidationMark::Always);
    }

    #[test]
    fn liquidation_price_zero_size_is_its_cover() {
        let flat =
            |margin| liquidation_price(I256::ZERO, I256::ZERO, margin, liq_ratio(), liq_fee());
        assert_eq!(flat(100.0), LiquidationMark::Never);
        assert_eq!(flat(-1.0), LiquidationMark::Always);
        assert_eq!(flat(0.0), LiquidationMark::Always);
        assert_eq!(flat(0.000_001), LiquidationMark::Never);

        let ratio = Ratio::from_e6(1_000_001).unwrap();
        let flat_at_high_ratio =
            |margin| liquidation_price(I256::ZERO, i(-1), margin, ratio, liq_fee());
        assert_eq!(flat_at_high_ratio(0.000_002), LiquidationMark::Always);
        assert_eq!(flat_at_high_ratio(0.000_003), LiquidationMark::Never);
    }

    /// Past 100% a long turns liquidatable as the mark rises; at exactly
    /// 100% the mark drops out and only the cover's sign decides.
    #[test]
    fn liquidation_price_long_with_ratio_and_fee_at_or_past_one_hundred_percent() {
        let full_fee = Ratio::from_e6(1_000_000).unwrap();
        let long = |margin, ratio| {
            liquidation_price(i(1_000_000), i(-1_500_000_000), margin, ratio, full_fee)
        };
        // 100 of cover over a 2.5% slope.
        assert_mark(long(1_600.0, liq_ratio()), LiquidationMark::Above(4_000.0));
        assert_eq!(long(1_400.0, liq_ratio()), LiquidationMark::Always);
        assert_eq!(long(1_600.0, Ratio::ZERO), LiquidationMark::Never);
        assert_eq!(long(1_400.0, Ratio::ZERO), LiquidationMark::Never);

        let fee = Ratio::from_e6(975_000).unwrap();
        let zero_slope =
            |margin| liquidation_price(i(1_000_000), i(-100_000_000), margin, liq_ratio(), fee);
        assert_eq!(zero_slope(99.0), LiquidationMark::Always);
        assert_eq!(zero_slope(100.0), LiquidationMark::Never);
        assert_eq!(zero_slope(101.0), LiquidationMark::Never);
    }
}
