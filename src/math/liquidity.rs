//! Liquidity sizing and band amounts for PerpCity maker positions.
//!
//! These functions help determine how much liquidity to provide across a
//! tick range from a flat USD amount, and what token amounts a band's
//! liquidity holds at a price ([`amounts_for_liquidity`]).

use alloy::primitives::{I256, U256};

use crate::constants::Q96;
use crate::errors::ValidationError;
use crate::math::range::{MakerBand, TickRange};
use crate::math::swap::{amount0_delta, amount1_delta};
use crate::units::fixed_point::{Rounding, mul_div};
use crate::units::{LDelta, LUnits, PerpAtoms, PerpDelta, Ratio, SqrtPrice, UsdcAtoms, UsdcDelta};

/// Estimate the liquidity needed to deploy `usd_amount` of value across
/// `range`.
///
/// Uses the Uniswap V3/V4 formula for concentrated liquidity:
///
/// ```text
/// L = (usd_amount_scaled × 2^96) / (sqrtPriceUpper − sqrtPriceLower)
/// ```
///
/// # Errors
///
/// - [`ValidationError::InvalidMargin`] if `usd` is zero
/// - [`ValidationError::Overflow`] if the sqrt price delta is zero, or if
///   the result exceeds the `uint128` the pool stores, which is a size
///   nothing could place rather than a large position
pub fn estimate_liquidity(range: &TickRange, usd: UsdcAtoms) -> Result<LUnits, ValidationError> {
    if usd.is_zero() {
        return Err(ValidationError::InvalidMargin {
            reason: "USD amount must be non-zero".into(),
        });
    }

    let (sqrt_lower, sqrt_upper) = range.sqrt_bounds();

    let delta = sqrt_upper.x96() - sqrt_lower.x96();
    if delta.is_zero() {
        return Err(ValidationError::Overflow {
            context: "sqrtPrice delta is zero".into(),
        });
    }

    let numerator = U256::from(usd.atoms()) * Q96;
    LUnits::try_from(numerator / delta)
}

/// The USDC budget [`estimate_liquidity`] sizes `liquidity` over `range`
/// from: its inverse, `L · (√P_hi − √P_lo) / 2^96`, rounded up so that
/// `estimate_liquidity(margin_for_liquidity(L))` is at least `L`. A sizing
/// inverse, not the margin `v1.0.0` requires, which is the maker margin
/// ratio of the position's value at the mark (`previewPosition`).
///
/// # Errors
///
/// [`ValidationError::Overflow`] if the figure exceeds the width the
/// contracts hold a balance in.
pub fn margin_for_liquidity(
    range: &TickRange,
    liquidity: LUnits,
) -> Result<UsdcAtoms, ValidationError> {
    let (sqrt_lower, sqrt_upper) = range.sqrt_bounds();
    let atoms = mul_div(
        U256::from(liquidity.units()),
        sqrt_upper.x96() - sqrt_lower.x96(),
        Q96,
        Rounding::Up,
    )?;
    UsdcAtoms::try_from(atoms)
}

/// Uniswap `LiquidityAmounts.getAmountsForLiquidity`: what `liquidity`
/// holds across the band `[sqrt_price_a, sqrt_price_b]` at `sqrt_price`,
/// both rounded down.
///
/// In a PerpCity pool currency0 is the perp token and currency1 is USDC, so
/// the two legs are the two assets and come back as their own types. The
/// bounds may come in either order. The price is clamped into the band: at
/// or below it the band holds only perps, at or above it only USDC.
///
/// # Examples
///
/// The perps a band holds at a price: its part above the price, the
/// band's short capacity there:
///
/// ```
/// use perpcity_sdk::math::liquidity::band_amounts;
/// use perpcity_sdk::{LUnits, MakerBand, Price, SqrtPrice, TickRange, band_capacity};
///
/// let sqrt_price = SqrtPrice::try_from(Price::try_from(35.0)?)?;
/// let band = MakerBand::new(TickRange::new(27_090, 38_100)?, LUnits::new(1_757_959));
/// let (perp, _usdc) = band_amounts(sqrt_price, &band)?;
/// assert_eq!(perp, band_capacity(sqrt_price, &band)?.short);
/// # Ok::<(), perpcity_sdk::ValidationError>(())
/// ```
///
/// # Errors
///
/// - [`ValidationError::InvalidPrice`] if any sqrt price is zero
/// - [`ValidationError::Overflow`] if an amount exceeds the width the
///   contracts hold one in
pub fn amounts_for_liquidity(
    sqrt_price: SqrtPrice,
    sqrt_price_a: SqrtPrice,
    sqrt_price_b: SqrtPrice,
    liquidity: LUnits,
) -> Result<(PerpAtoms, UsdcAtoms), ValidationError> {
    if sqrt_price.is_zero() || sqrt_price_a.is_zero() || sqrt_price_b.is_zero() {
        return Err(ValidationError::InvalidPrice {
            reason: "zero sqrt price".into(),
        });
    }
    let (sa, sb) = if sqrt_price_a <= sqrt_price_b {
        (sqrt_price_a.x96(), sqrt_price_b.x96())
    } else {
        (sqrt_price_b.x96(), sqrt_price_a.x96())
    };
    let sp = sqrt_price.x96().clamp(sa, sb);
    let l = liquidity.units();
    let amount0 = amount0_delta(sp, sb, l, Rounding::TowardZero)?;
    let amount1 = amount1_delta(sa, sp, l, Rounding::TowardZero)?;
    Ok((
        PerpAtoms::new(narrow(amount0, "band perp amount")?),
        UsdcAtoms::new(narrow(amount1, "band USDC amount")?),
    ))
}

/// A band leg narrowed to the width the contracts hold an amount in.
fn narrow(amount: U256, what: &str) -> Result<u128, ValidationError> {
    u128::try_from(amount).map_err(|_| ValidationError::Overflow {
        context: format!("{what} {amount} exceeds uint128"),
    })
}

/// Uniswap `Pool.modifyLiquidity`'s principal: what changing `range`'s
/// liquidity by `delta` moves, as the caller's two legs, the position's
/// `delta` in the contract. An add pays both legs in, each rounded up, and
/// comes back negative; a removal takes them out, rounded down, and comes
/// back positive. So a band added and then removed whole is left a few
/// atoms short.
///
/// Which legs move is the pool's `tick` against the bounds, as V4 decides
/// it, and the amounts are taken at `sqrt_price`: both are the pool's own,
/// from its last swap or its creation.
///
/// # Examples
///
/// A band added and removed at the same price comes back an atom short of
/// each leg it held:
///
/// ```
/// use perpcity_sdk::{LDelta, TickRange, get_sqrt_ratio_at_tick, liquidity_change_delta};
///
/// let range = TickRange::new(38_670, 38_760)?;
/// let sqrt_price = get_sqrt_ratio_at_tick(38_692)?;
/// let (perp_in, usd_in) = liquidity_change_delta(sqrt_price, 38_692, &range, LDelta::new(317_573_271))?;
/// let (perp_out, usd_out) = liquidity_change_delta(sqrt_price, 38_692, &range, LDelta::new(-317_573_271))?;
/// assert_eq!((perp_in + perp_out).atoms(), -1);
/// assert_eq!((usd_in + usd_out).atoms(), -1);
/// # Ok::<(), perpcity_sdk::ValidationError>(())
/// ```
///
/// # Errors
///
/// - [`ValidationError::InvalidPrice`] if `sqrt_price` is zero
/// - [`ValidationError::Overflow`] if a leg exceeds the `int128` a balance
///   delta holds
pub fn liquidity_change_delta(
    sqrt_price: SqrtPrice,
    tick: i32,
    range: &TickRange,
    delta: LDelta,
) -> Result<(PerpDelta, UsdcDelta), ValidationError> {
    if sqrt_price.is_zero() {
        return Err(ValidationError::InvalidPrice {
            reason: "zero sqrt price".into(),
        });
    }
    let (sqrt_lower, sqrt_upper) = range.sqrt_bounds();
    let (sa, sb, sp) = (sqrt_lower.x96(), sqrt_upper.x96(), sqrt_price.x96());
    let (perp, usd) = if tick < range.lower() {
        (amount0_change(sa, sb, delta)?, 0)
    } else if tick < range.upper() {
        (
            amount0_change(sp, sb, delta)?,
            amount1_change(sa, sp, delta)?,
        )
    } else {
        (0, amount1_change(sa, sb, delta)?)
    };
    Ok((PerpDelta::new(perp), UsdcDelta::new(usd)))
}

/// `SqrtPriceMath.getAmount0Delta` over a signed liquidity change, from the
/// caller's side: paid in (negative, rounded up) on an add, taken out
/// (positive, rounded down) on a removal.
fn amount0_change(a: U256, b: U256, delta: LDelta) -> Result<i128, ValidationError> {
    let (units, rounding) = change_rounding(delta);
    signed_leg(amount0_delta(a, b, units, rounding)?, delta, "perp leg")
}

/// `SqrtPriceMath.getAmount1Delta`, signed as [`amount0_change`].
fn amount1_change(a: U256, b: U256, delta: LDelta) -> Result<i128, ValidationError> {
    let (units, rounding) = change_rounding(delta);
    signed_leg(amount1_delta(a, b, units, rounding)?, delta, "USDC leg")
}

/// The change's size, and the rounding that leaves the pool never short.
fn change_rounding(delta: LDelta) -> (u128, Rounding) {
    let units = delta.units().unsigned_abs();
    if delta.units() < 0 {
        (units, Rounding::TowardZero)
    } else {
        (units, Rounding::Up)
    }
}

/// An amount signed from the caller's side: taken out on a removal, paid
/// in on an add.
fn signed_leg(amount: U256, delta: LDelta, what: &str) -> Result<i128, ValidationError> {
    let amount = i128::try_from(amount).map_err(|_| ValidationError::Overflow {
        context: format!("{what} {amount} exceeds int128"),
    })?;
    Ok(if delta.units() < 0 { amount } else { -amount })
}

/// Maximum deposits on a maker add or minimum proceeds on a maker removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MakerLimits {
    /// Limit on the perp leg.
    pub amt0_limit: PerpAtoms,
    /// Limit on the USDC leg.
    pub amt1_limit: UsdcAtoms,
}

/// Estimate the maker limits from the pool price and tick at one block.
/// Adds round the cushioned maximum up. Removals round the minimum down.
///
/// # Errors
/// As [`liquidity_change_delta`]. A slippage ratio of 100% or greater
/// returns [`ValidationError::InvalidAmount`].
pub fn maker_limits(
    sqrt_price: SqrtPrice,
    tick: i32,
    range: &TickRange,
    delta: LDelta,
    slippage: Ratio,
) -> Result<MakerLimits, ValidationError> {
    let scale = Ratio::ONE.e6();
    let slippage = slippage.e6();
    if slippage >= scale {
        return Err(ValidationError::InvalidAmount {
            text: slippage.to_string(),
            reason: "maker slippage must be less than 100% in millionths",
        });
    }

    let (perp, usdc) = liquidity_change_delta(sqrt_price, tick, range, delta)?;
    let (factor, rounding) = if delta.units() < 0 {
        (scale - slippage, Rounding::TowardZero)
    } else {
        (scale + slippage, Rounding::Up)
    };
    let cushioned = |amount: u128| {
        let adjusted = mul_div(
            U256::from(amount),
            U256::from(factor),
            U256::from(scale),
            rounding,
        )?;
        u128::try_from(adjusted).map_err(|_| ValidationError::Overflow {
            context: "maker limit exceeds uint128".into(),
        })
    };
    Ok(MakerLimits {
        amt0_limit: PerpAtoms::new(cushioned(perp.magnitude().atoms())?),
        amt1_limit: UsdcAtoms::new(cushioned(usdc.magnitude().atoms())?),
    })
}

/// What `band` holds at `sqrt_price`: [`amounts_for_liquidity`] over the
/// band's own bounds.
///
/// # Errors
///
/// As [`amounts_for_liquidity`].
pub fn band_amounts(
    sqrt_price: SqrtPrice,
    band: &MakerBand,
) -> Result<(PerpAtoms, UsdcAtoms), ValidationError> {
    let (sqrt_lower, sqrt_upper) = band.range.sqrt_bounds();
    amounts_for_liquidity(sqrt_price, sqrt_lower, sqrt_upper, band.liquidity)
}

/// A maker band's contribution to `fundingState().inventoryX96` at the pool price.
/// `PerpFundingLogic.inventoryPerLiquidityX96` and `changeLiquidity` at
/// `v1.0.0` floor the two reciprocals separately before scaling by liquidity.
/// This retains the fractional perp inventory that [`band_amounts`] drops.
///
/// # Errors
///
/// [`ValidationError::InvalidPrice`] if the pool's square root price is zero.
pub fn funding_inventory_x96(
    sqrt_price: SqrtPrice,
    band: &MakerBand,
) -> Result<I256, ValidationError> {
    if sqrt_price.is_zero() {
        return Err(ValidationError::InvalidPrice {
            reason: "zero sqrt price".into(),
        });
    }
    let (lower, upper) = band.range.sqrt_bounds();
    if sqrt_price >= upper {
        return Ok(I256::ZERO);
    }
    let q192 = Q96 * Q96;
    let per_unit = q192 / sqrt_price.max(lower).x96() - q192 / upper.x96();
    // The minimum valid tick bounds the reciprocal below 2^107.
    // Multiplying by uint128 liquidity fits a positive int256.
    Ok(I256::from_raw(
        per_unit * U256::from(band.liquidity.units()),
    ))
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::tick::get_tick_at_sqrt_ratio;

    #[test]
    fn funding_inventory_matches_open_maker_across_the_range() {
        // Perp.fundingState() after one openMaker, perpcity-contracts e68256b.
        // Each case used a fresh market and index Q96 * 99_999_999 / 100_000_000.
        let price = SqrtPrice::from_x96(U256::from(79_228_162_118_123_524_031_870_225_987u128));
        for (lo, hi, expected) in [
            (-60, -30, 0i128),
            (30, 60, 1_188_063_838_983_261_735_016_101_334_200_000_000),
            (-30, 0, 3_969_330_971_734_625_626_260_240_000_000),
        ] {
            let band = MakerBand::new(TickRange::new(lo, hi).unwrap(), LUnits::new(10_020_000_000));
            assert_eq!(
                funding_inventory_x96(price, &band).unwrap(),
                I256::try_from(expected).unwrap()
            );
        }
    }

    #[test]
    fn funding_inventory_clamps_at_each_tick_and_rejects_a_missing_price() {
        let band = MakerBand::new(TickRange::new(-30, 0).unwrap(), LUnits::new(37));
        let (lo, hi) = band.range.sqrt_bounds();
        let inventory = |price| funding_inventory_x96(price, &band).unwrap();
        assert!(inventory(lo).is_positive());
        assert_eq!(
            inventory(lo),
            inventory(SqrtPrice::from_x96(lo.x96() - U256::ONE))
        );
        assert_eq!(inventory(hi), I256::ZERO);
        assert!(matches!(
            funding_inventory_x96(SqrtPrice::from_x96(U256::ZERO), &band),
            Err(ValidationError::InvalidPrice { .. })
        ));
    }

    #[test]
    fn maker_limits_round_both_legs_at_the_w12_maker_price() {
        let price = SqrtPrice::from_x96(U256::from(560_227_709_747_861_399_187_319_382_274u128));
        let tick = get_tick_at_sqrt_ratio(price).unwrap();
        let range = TickRange::new(38_700, 39_540).unwrap();
        let slippage = Ratio::from_e6(10_000).unwrap();
        let add = LDelta::new(335_000_000);
        let remove = LDelta::new(-335_000_000);
        for (delta, cushion, perp, usd) in [
            (add, Ratio::ZERO, 979_407, 49_477_350),
            (add, slippage, 989_202, 49_972_124),
            (remove, slippage, 969_611, 48_982_575),
        ] {
            let limits = maker_limits(price, tick, &range, delta, cushion).unwrap();
            assert_eq!(limits.amt0_limit.atoms(), perp);
            assert_eq!(limits.amt1_limit.atoms(), usd);
        }
        assert!(maker_limits(price, tick, &range, add, Ratio::ONE).is_err());
    }

    /// The W12 maker open vectors: adding each band at the vector price
    /// books these amounts, rounded up, as the contract's forge scenario,
    /// the TS SDK and W12's Python found them.
    #[test]
    fn w12_maker_open_vectors() {
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/w12-maker-open-amounts.json"
        ))
        .unwrap();
        let mut booked = Vec::new();
        for case in cases.as_array().unwrap() {
            let input = |key: &str| case["inputs"][key].as_str().unwrap();
            let expected = |key: &str| {
                -case["expected"][key]
                    .as_str()
                    .unwrap()
                    .parse::<i128>()
                    .unwrap()
            };
            let price = SqrtPrice::from_x96(input("sqrt_price_x96").parse().unwrap());
            let range = TickRange::new(
                input("tick_lower").parse().unwrap(),
                input("tick_upper").parse().unwrap(),
            )
            .unwrap();
            let (perp, usd) = liquidity_change_delta(
                price,
                get_tick_at_sqrt_ratio(price).unwrap(),
                &range,
                LDelta::new(input("liquidity").parse().unwrap()),
            )
            .unwrap();
            assert_eq!(
                (perp.atoms(), usd.atoms()),
                (expected("amount0_in"), expected("amount1_in")),
                "{}",
                case["id"]
            );
            booked.push((perp.atoms(), usd.atoms()));
        }
        assert_eq!(booked, [(-979_407, -49_477_350), (-864_571, -52_712_479)]);
    }

    /// Three of one Arbitrum band's changes (NYCRT v0.2.2, position 29,
    /// range 38670..38760), each at the pool's price and tick then: an add
    /// in range, an add with the price below the band, a removal in range.
    /// The amounts are what the contract added to the position's delta.
    #[test]
    fn a_liquidity_change_moves_what_the_pool_moved() {
        let range = TickRange::new(38_670, 38_760).unwrap();
        let cases = [
            (
                "548325480008142788545567093195",
                38_692,
                317_573_271,
                (-154_189, -2_490_753),
            ),
            // Below the band the price does not enter.
            ("1", 37_719, 797_278_127, (-517_795, 0)),
            (
                "549974192257810920237436044902",
                38_752,
                -316_422_905,
                (16_569, 9_066_387),
            ),
        ];
        for (sqrt, tick, delta, (perp, usd)) in cases {
            let sqrt = SqrtPrice::from_x96(sqrt.parse().unwrap());
            let moved = liquidity_change_delta(sqrt, tick, &range, LDelta::new(delta)).unwrap();
            assert_eq!(
                moved,
                (PerpDelta::new(perp), UsdcDelta::new(usd)),
                "{delta} at tick {tick}"
            );
        }
    }

    /// The legs follow the tick, not the price: at a bound's tick the band
    /// is in range on the lower bound and out of it on the upper.
    #[test]
    fn the_tick_decides_which_legs_move() {
        let range = TickRange::new(38_670, 38_760).unwrap();
        let (lower, upper) = range.sqrt_bounds();
        let add = LDelta::new(1_000_000_000);
        let at_lower = liquidity_change_delta(lower, 38_670, &range, add).unwrap();
        assert!(at_lower.0.is_negative() && at_lower.1.is_zero());
        let at_upper = liquidity_change_delta(upper, 38_760, &range, add).unwrap();
        assert!(at_upper.0.is_zero() && at_upper.1.is_negative());
    }

    /// The margin a depth requires is the inverse of sizing a depth from a
    /// margin, rounded so the round trip never comes back short.
    #[test]
    fn the_margin_for_a_depth_inverts_the_sizing() {
        let range = TickRange::new(46_020, 46_080).unwrap();
        for units in [1u128, 1_000, 1_234_567_891_011, 1 << 100] {
            let depth = LUnits::new(units);
            let margin = margin_for_liquidity(&range, depth).unwrap();
            let back = estimate_liquidity(&range, margin).unwrap();
            assert!(back >= depth, "{units}: {margin:?} sizes only {back:?}");
            // And one atom less does not reach it.
            if margin.atoms() > 1 {
                let less = UsdcAtoms::new(margin.atoms() - 1);
                assert!(estimate_liquidity(&range, less).unwrap() < depth, "{units}");
            }
        }
    }
    use crate::math::tick::get_sqrt_ratio_at_tick;

    fn range(lower: i32, upper: i32) -> TickRange {
        TickRange::new(lower, upper).unwrap()
    }

    /// A USDC amount in atoms.
    fn usd(atoms: u128) -> UsdcAtoms {
        UsdcAtoms::new(atoms)
    }

    /// A pool price of one, which is tick zero.
    fn one() -> SqrtPrice {
        SqrtPrice::from_x96(Q96)
    }

    // ── estimate_liquidity ───────────────────────────────────────

    #[test]
    fn estimate_liquidity_basic() {
        // Small range, 1 USDC → should get a positive liquidity value.
        let liq = estimate_liquidity(&range(-100, 100), usd(1_000_000)).unwrap();
        assert!(!liq.is_zero(), "liquidity should be positive");
    }

    #[test]
    fn estimate_liquidity_wider_range_gives_less_liquidity() {
        // For the same USD amount, a wider range requires less liquidity per unit
        // of price range, but the formula L = usd * Q96 / delta means wider delta
        // → lower L. Verify this inverse relationship.
        let narrow = estimate_liquidity(&range(-100, 100), usd(1_000_000)).unwrap();
        let wide = estimate_liquidity(&range(-1000, 1000), usd(1_000_000)).unwrap();
        assert!(
            narrow > wide,
            "narrower range should concentrate more liquidity: narrow={narrow:?}, wide={wide:?}"
        );
    }

    #[test]
    fn estimate_liquidity_more_usd_gives_more_liquidity() {
        let small = estimate_liquidity(&range(-100, 100), usd(1_000_000)).unwrap();
        let large = estimate_liquidity(&range(-100, 100), usd(10_000_000)).unwrap();
        assert!(
            large > small,
            "more USD should give more liquidity: large={large:?}, small={small:?}"
        );
    }

    #[test]
    fn estimate_liquidity_proportional_to_usd() {
        // Doubling USD should approximately double liquidity (linear relationship).
        // Not exactly 2× due to integer division truncation: 2*(x/d) can differ
        // from (2*x)/d by at most 1.
        let base = estimate_liquidity(&range(-1000, 1000), usd(1_000_000)).unwrap();
        let doubled = estimate_liquidity(&range(-1000, 1000), usd(2_000_000)).unwrap();
        let diff = doubled.units().abs_diff(base.units() * 2);
        assert!(
            diff <= 1,
            "expected proportional within ±1, got diff={diff}"
        );
    }

    #[test]
    fn estimate_liquidity_rejects_zero_amount() {
        assert!(estimate_liquidity(&range(-100, 100), UsdcAtoms::ZERO).is_err());
    }

    // ── amounts_for_liquidity ────────────────────────────────────

    /// Uniswap's three branches, with the price at each band edge landing
    /// on the one-sided result.
    #[test]
    fn amounts_follow_price_position() {
        let sa = get_sqrt_ratio_at_tick(-600).unwrap();
        let sb = get_sqrt_ratio_at_tick(600).unwrap();
        let liquidity = LUnits::new(1_000_000_000);
        let whole = |amount: U256| amount.to::<u128>();
        let full0 = PerpAtoms::new(whole(
            amount0_delta(sa.x96(), sb.x96(), liquidity.units(), Rounding::TowardZero).unwrap(),
        ));
        let full1 = UsdcAtoms::new(whole(
            amount1_delta(sa.x96(), sb.x96(), liquidity.units(), Rounding::TowardZero).unwrap(),
        ));

        let below = get_sqrt_ratio_at_tick(-1200).unwrap();
        let above = get_sqrt_ratio_at_tick(1200).unwrap();
        assert_eq!(
            amounts_for_liquidity(below, sa, sb, liquidity).unwrap(),
            (full0, UsdcAtoms::ZERO)
        );
        assert_eq!(
            amounts_for_liquidity(sa, sa, sb, liquidity).unwrap(),
            (full0, UsdcAtoms::ZERO)
        );
        assert_eq!(
            amounts_for_liquidity(above, sa, sb, liquidity).unwrap(),
            (PerpAtoms::ZERO, full1)
        );
        assert_eq!(
            amounts_for_liquidity(sb, sa, sb, liquidity).unwrap(),
            (PerpAtoms::ZERO, full1)
        );

        let (in0, in1) = amounts_for_liquidity(one(), sa, sb, liquidity).unwrap();
        assert!(!in0.is_zero() && in0 < full0);
        assert!(!in1.is_zero() && in1 < full1);
    }

    #[test]
    fn amounts_accept_bounds_in_either_order() {
        let sa = get_sqrt_ratio_at_tick(-600).unwrap();
        let sb = get_sqrt_ratio_at_tick(600).unwrap();
        assert_eq!(
            amounts_for_liquidity(one(), sa, sb, LUnits::new(1_000_000)).unwrap(),
            amounts_for_liquidity(one(), sb, sa, LUnits::new(1_000_000)).unwrap()
        );
    }

    #[test]
    fn amounts_reject_zero_prices() {
        let sb = get_sqrt_ratio_at_tick(600).unwrap();
        let zero = SqrtPrice::from_x96(U256::ZERO);
        assert!(matches!(
            amounts_for_liquidity(zero, one(), sb, LUnits::new(1)),
            Err(ValidationError::InvalidPrice { .. })
        ));
        assert!(matches!(
            amounts_for_liquidity(one(), zero, sb, LUnits::new(1)),
            Err(ValidationError::InvalidPrice { .. })
        ));
    }
}
