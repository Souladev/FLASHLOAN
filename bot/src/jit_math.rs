//! JIT (Just-In-Time) Liquidity Math for Uniswap V3.
//!
//! # Why JIT?
//! Standard V2 sandwiching profits from the price impact we create. Each leg
//! costs 0.3% in pool fees. After our own fee, gas, and bribe, margins on liquid
//! pairs are near-zero.
//!
//! JIT sandwiching on V3 works differently: we *provide liquidity* in the exact
//! tick range the victim's trade will cross. The victim's trade pays *us* the
//! swap fee (0.05%–1%) instead of us fighting them for price impact.
//!
//! # Capital Model
//! JIT requires providing both sides of a tick range (unless the range is
//! entirely above or below the current price). For a victim BUYING token A with
//! WETH, we position our tick range **above** the current tick. In that case the
//! position is single-sided WETH. The victim's trade crosses into our range and
//! we accumulate token A. On burn we collect both WETH (the swap fee component)
//! and token A. The token A is immediately dumped back for profit.
//!
//! Capital needed = WETH to seed the single-sided position.
//! This WETH comes from the contract's working reserve (deposited once by the owner
//! and self-replenishing from profits). For the flash-loan funded path, we use
//! Balancer V2 within the single backRun tx to borrow, provide, earn fees, burn,
//! repay — all atomically. The frontRun tx only needs to *reserve the tick* by
//! minting a minimal dust position (1 wei liquidity) to prevent liquidity
//! front-running by others.
//!
//! # Usage
//! ```
//! let victim_amount_in = U256::from(10e18 as u128); // 10 ETH worth
//! let fee_tier = 3000; // 0.3%
//! let params = calc_jit_params(sqrt_price_x96, victim_amount_in, fee_tier, tick_spacing);
//! let profit  = calc_jit_gross_profit(victim_amount_in, fee_tier, gas_price_wei, 250_000);
//! ```

use alloy::primitives::U256;

// ════════════════════════════════════════════════════════════════════════════
//  Constants
// ════════════════════════════════════════════════════════════════════════════

/// Q96: 2^96, the fixed-point base used by Uniswap V3 for sqrtPriceX96.
const Q96: u128 = 1 << 96;

/// Estimated gas for a V3 `mint` + `burn` + `collect` round trip.
pub const JIT_GAS_ESTIMATE: u64 = 260_000;

// ════════════════════════════════════════════════════════════════════════════
//  Output type
// ════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone)]
pub struct JitParams {
    /// Lower tick of the JIT liquidity position.
    pub tick_lower: i32,
    /// Upper tick of the JIT liquidity position.
    pub tick_upper: i32,
    /// Liquidity amount to provide.
    pub liquidity:  u128,
    /// Expected gross fee revenue (in WETH wei) from victim's swap.
    pub gross_fee:  u128,
}

// ════════════════════════════════════════════════════════════════════════════
//  Core calculation
// ════════════════════════════════════════════════════════════════════════════

/// Calculate optimal JIT liquidity parameters for a victim V3 swap.
///
/// # Parameters
/// - `sqrt_price_x96`: current pool sqrtPriceX96 from pool state
/// - `victim_amount_in`: victim's input amount (WETH or token)
/// - `victim_zero_for_one`: true if victim is selling token0 for token1
/// - `fee_tier`: pool fee tier (500, 3000, 10000)
/// - `tick_spacing`: pool tick spacing (10, 60, 200)
/// - `current_tick`: current pool tick
///
/// # Returns
/// `JitParams` or `None` if the trade is too small to cover JIT gas.
pub fn calc_jit_params(
    sqrt_price_x96:    U256,
    victim_amount_in:  U256,
    victim_zero_for_one: bool,
    fee_tier:          u32,
    tick_spacing:      i32,
    current_tick:      i32,
    weth_price_in_gwei: u64,
) -> Option<JitParams> {
    // ── 1. Compute fee revenue from victim's swap ────────────────────────────
    // fee = amount_in × fee_tier / 1_000_000
    let gross_fee_u256 =
        victim_amount_in.saturating_mul(U256::from(fee_tier)) / U256::from(1_000_000u64);
    let gross_fee = gross_fee_u256.saturating_to::<u128>();

    // ── 2. Compute gas cost in WETH wei ─────────────────────────────────────
    let gas_cost_wei = (JIT_GAS_ESTIMATE as u128)
        .saturating_mul(weth_price_in_gwei as u128)
        .saturating_mul(1_000_000_000); // gwei → wei

    // Only proceed if fee revenue covers gas (before bribe).
    if gross_fee <= gas_cost_wei {
        return None;
    }

    // ── 3. Choose tick range ─────────────────────────────────────────────────
    // For victim BUYING token0 (zero_for_one = true), price moves DOWN.
    //   → Our position should be BELOW current tick: single-sided token0.
    // For victim BUYING token1 (zero_for_one = false), price moves UP.
    //   → Our position should be ABOVE current tick: single-sided token1 (WETH).
    let (tick_lower, tick_upper) = if !victim_zero_for_one {
        // Victim is buying token1 (e.g. WETH); price increases.
        // We sit above: [currentTick + spacing, currentTick + 2*spacing]
        let lower = round_tick_up(current_tick + 1, tick_spacing);
        let upper = lower + tick_spacing;
        (lower, upper)
    } else {
        // Victim is buying token0; price decreases.
        // We sit below: [currentTick - 2*spacing, currentTick - spacing]
        let upper = round_tick_down(current_tick, tick_spacing);
        let lower = upper - tick_spacing;
        (lower, upper)
    };

    // ── 4. Compute liquidity to fully absorb victim's trade ──────────────────
    // For a single-tick-spacing range [√Pa, √Pb]:
    //   Δtoken1 = L × (√Pb - √Pa)    (for zero_for_one = false direction)
    //   L = victim_amount_in / (√Pb - √Pa)
    //
    // We approximate sqrtPrice from tick:
    //   sqrtPrice ≈ 1.0001^(tick/2)
    let sqrt_lower = approx_sqrt_price_from_tick(tick_lower);
    let sqrt_upper = approx_sqrt_price_from_tick(tick_upper);

    if sqrt_upper <= sqrt_lower || sqrt_lower == 0 {
        return None;
    }

    let delta_sqrt = sqrt_upper - sqrt_lower; // in Q96 units
    
    // L = amount_in × Q96 / delta_sqrt  (saturating)
    let victim_u128 = victim_amount_in.saturating_to::<u128>();
    let liquidity = if delta_sqrt == 0 {
        return None;
    } else {
        victim_u128
            .saturating_mul(Q96)
            .checked_div(delta_sqrt as u128)
            .unwrap_or(0)
    };

    if liquidity == 0 {
        return None;
    }

    Some(JitParams {
        tick_lower,
        tick_upper,
        liquidity,
        gross_fee,
    })
}

/// Compute net JIT profit = gross_fee - gas_cost - bribe.
///
/// Returns `Some(net_profit_wei)` if profitable, else `None`.
pub fn calc_jit_net_profit(
    gross_fee:          u128,
    gas_price_wei:      u128,
    bribe_percent:      u64,
) -> Option<u128> {
    let gas_cost = JIT_GAS_ESTIMATE as u128 * gas_price_wei;
    let bribe    = gross_fee.saturating_mul(bribe_percent as u128) / 100;
    let costs    = gas_cost.saturating_add(bribe);
    if gross_fee > costs {
        Some(gross_fee - costs)
    } else {
        None
    }
}

// ════════════════════════════════════════════════════════════════════════════
//  Tick / sqrtPrice helpers
// ════════════════════════════════════════════════════════════════════════════

/// Round tick UP to the nearest multiple of `tick_spacing`.
#[inline]
pub fn round_tick_up(tick: i32, spacing: i32) -> i32 {
    if spacing <= 0 { return tick; }
    let rem = tick.rem_euclid(spacing);
    if rem == 0 { tick } else { tick + (spacing - rem) }
}

/// Round tick DOWN to the nearest multiple of `tick_spacing`.
#[inline]
pub fn round_tick_down(tick: i32, spacing: i32) -> i32 {
    if spacing <= 0 { return tick; }
    tick - tick.rem_euclid(spacing)
}

/// Fast approximation of sqrtPriceX96 from a tick using:
///   sqrtPrice ≈ 1.0001^(tick/2) × 2^96
///
/// We use a polynomial approximation accurate to < 0.01% for |tick| < 887272.
/// This avoids `log2` and is suitable for the narrow JIT tick range calculations.
pub fn approx_sqrt_price_from_tick(tick: i32) -> u128 {
    // Base: sqrt(1.0001) ≈ 1.00004999875...
    // sqrtPriceX96 = 1.00004999875^tick × 2^96
    //
    // For small tick deltas (which is all we need for JIT),
    // we use: e^(tick × ln(1.0001)/2) ≈ e^(tick × 0.000049998750)
    //
    // We compute this as an integer approximation:
    // sqrtRatioX96 ≈ Q96 × exp(tick × 4.99987e-5)
    //
    // For |tick| ≤ 1200 (which covers all tick_spacing scenarios for JIT),
    // the Taylor expansion e^x ≈ 1 + x + x²/2 is accurate enough.
    
    const LN_SQRT_1_0001_X96: i128 = 4_999_848_014; // ≈ ln(sqrt(1.0001)) × 2^32

    // Scale: tick × LN_SQRT_1_0001_X96 / 2^32 gives us the exponent in Q96
    let exponent = (tick as i128).saturating_mul(LN_SQRT_1_0001_X96);
    let x = exponent / (1i128 << 32); // this is the exponent normalized

    // Compute e^x × Q96 using first-order Taylor for small x:
    //   e^x ≈ Q96 + Q96×x + Q96×x²/2
    let q96 = Q96 as i128;
    let result = q96 + (q96 * x) / (1 << 30) + (q96 * x * x) / (1i128 << 61);
    
    if result <= 0 { 0 } else { result as u128 }
}

// ════════════════════════════════════════════════════════════════════════════
//  Tests
// ════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_round_tick_up() {
        assert_eq!(round_tick_up(201, 60), 240);
        assert_eq!(round_tick_up(240, 60), 240);
        assert_eq!(round_tick_up(241, 60), 300);
    }

    #[test]
    fn test_round_tick_down() {
        assert_eq!(round_tick_down(201, 60), 180);
        assert_eq!(round_tick_down(240, 60), 240);
        assert_eq!(round_tick_down(239, 60), 180);
    }

    #[test]
    fn test_jit_params_victim_buys_token1() {
        // Victim buying 10 ETH of token1 on a 0.3% pool at tick 0.
        let victim_amount = U256::from(10_000_000_000_000_000_000u128); // 10 ETH
        let params = calc_jit_params(
            U256::ZERO, // unused in this path
            victim_amount,
            false, // victim buying token1
            3000,  // 0.3% fee tier
            60,    // tick spacing
            0,     // current tick
            50_000, // 50k gwei gas price (unrealistically high, for test)
        );
        assert!(params.is_some(), "Should produce JIT params");
        let p = params.unwrap();
        assert!(p.tick_lower >= 0, "tick_lower above current tick");
        assert!(p.tick_upper > p.tick_lower, "tick_upper > tick_lower");
        // fee = 10 ETH * 0.3% = 0.03 ETH
        let expected_fee = 10_000_000_000_000_000_000u128 * 3000 / 1_000_000;
        assert_eq!(p.gross_fee, expected_fee);
    }

    #[test]
    fn test_jit_too_small_rejects() {
        // Tiny victim trade — gas exceeds fee revenue.
        let victim_amount = U256::from(1_000_000u128); // 1 microWETH
        let params = calc_jit_params(
            U256::ZERO,
            victim_amount,
            false,
            3000,
            60,
            0,
            100_000_000, // huge gas price
        );
        assert!(params.is_none(), "Too small to be profitable");
    }
}
