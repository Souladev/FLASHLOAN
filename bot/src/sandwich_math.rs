//! Mathematical engine for calculating optimal sandwich attack sizes.
//!
//! For Uniswap V2 (constant product formula):
//! Reserves: R_in, R_out. Fee: gamma (e.g., 997/1000).
//!
//! 1. Frontrun (we buy): Push `x_fr` in, get `y_fr` out.
//!    R_in'  = R_in + x_fr
//!    R_out' = R_out - y_fr
//!    y_fr   = (R_out * 997 * x_fr) / (R_in * 1000 + 997 * x_fr)
//!
//! 2. Victim (they buy): Pushes `x_v` in, gets `y_v` out.
//!    We want to force `y_v == amountOutMin`.
//!    y_v = (R_out' * 997 * x_v) / (R_in' * 1000 + 997 * x_v)
//!
//! By substituting and solving for x_fr, we find the optimal frontrun amount.
//! We use U512 for precision to prevent overflow during quadratic solving.

use alloy::primitives::{U256, U512};

/// Integer square root using Newton's method
fn u512_isqrt(n: U512) -> U512 {
    if n.is_zero() {
        return U512::ZERO;
    }
    let mut x0: U512 = n >> 1;
    if x0.is_zero() {
        return U512::from(1);
    }
    let mut x1 = (x0 + n / x0) >> 1;
    while x1 < x0 {
        x0 = x1;
        x1 = (x0 + n / x0) >> 1;
    }
    x0
}

/// Calculate the exact amount we should frontrun (x_fr) to push the victim's
/// output to exactly their `amount_out_min`.
///
/// Returns `None` if the sandwich is impossible (e.g., victim's amount_out_min
/// is higher than what the current pool state can even provide).
pub fn calc_optimal_frontrun_v2(
    reserve_in: U256,
    reserve_out: U256,
    victim_amount_in: U256,
    victim_amount_out_min: U256,
    fee_num: u64, // e.g., 997
    fee_den: u64, // e.g., 1000
) -> Option<U256> {
    let r_in = U512::from(reserve_in);
    let r_out = U512::from(reserve_out);
    let x_v = U512::from(victim_amount_in);
    let y_v = U512::from(victim_amount_out_min);
    let f_n = U512::from(fee_num);
    let f_d = U512::from(fee_den);

    // If victim wants more than the pool has, impossible.
    if y_v >= r_out {
        return None;
    }

    // Step 1: Without any frontrun, how much does the victim get?
    let y_v_unfrontrunned = (r_out * f_n * x_v) / (r_in * f_d + f_n * x_v);
    
    // If they already get less than their minimum, the tx will revert anyway.
    if y_v_unfrontrunned < y_v {
        return None;
    }

    // To find x_fr, we solve the quadratic equation derived from setting
    // y_v_actual(x_fr) = y_v.
    // 
    // Let R_in' = R_in + x_fr
    // Let R_out' = R_out - (R_out * f_n * x_fr) / (R_in * f_d + f_n * x_fr)
    // R_out' = R_out * R_in * f_d / (R_in * f_d + f_n * x_fr)
    //
    // y_v = (R_out' * f_n * x_v) / (R_in' * f_d + f_n * x_v)
    // 
    // Substituting R_out' and R_in' yields a quadratic: a*x_fr^2 + b*x_fr + c = 0
    //
    // a = f_n^2 * y_v
    // b = f_n * y_v * (2 * R_in * f_d + x_v * f_n)
    // c = y_v * R_in * f_d * (R_in * f_d + x_v * f_n) - R_out * R_in * f_d * f_n * x_v

    let a = f_n * f_n * y_v;
    
    let b_term1 = r_in * f_d * U512::from(2);
    let b_term2 = x_v * f_n;
    let b = f_n * y_v * (b_term1 + b_term2);

    let c_term1 = y_v * r_in * f_d * (r_in * f_d + x_v * f_n);
    let c_term2 = r_out * r_in * f_d * f_n * x_v;

    // c can be negative, so we compute the absolute value and track sign.
    // Since we know y_v <= y_v_unfrontrunned, c_term2 > c_term1. So c is negative.
    // Thus the equation is: a*x^2 + b*x - |c| = 0
    if c_term1 >= c_term2 {
        return Some(U256::ZERO); // No frontrun possible
    }
    let c_abs = c_term2 - c_term1;

    // Quadratic formula: x = (-b + sqrt(b^2 + 4*a*|c|)) / 2a
    let b_sq = b * b;
    let four_a_c = U512::from(4) * a * c_abs;
    let discriminant = b_sq + four_a_c;
    
    let sqrt_d = u512_isqrt(discriminant);

    if sqrt_d <= b {
        return Some(U256::ZERO);
    }

    let numerator = sqrt_d - b;
    let denominator = U512::from(2) * a;

    let x_fr = numerator / denominator;
    
    // We return slightly less than exact x_fr (minus 1) to account for rounding
    // to guarantee we don't push the price *past* the amountOutMin which would revert.
    let safe_x_fr = if x_fr.is_zero() { U512::ZERO } else { x_fr - U512::from(1) };
    
    let result_str = safe_x_fr.to_string();
    let result = result_str.parse::<U256>().unwrap_or(U256::MAX);
    Some(result)
}

/// Calculate the gross revenue in WETH (base token) for a sandwich:
/// 1. We swap `x_fr` WETH -> `y_fr` target token.
/// 2. Victim swaps `x_v` WETH -> `y_v` target token.
/// 3. We swap `y_fr` target token -> `x_br` WETH.
///
/// Gross Revenue = `x_br - x_fr`
pub fn calc_gross_profit_v2(
    reserve_in: U256,
    reserve_out: U256,
    x_fr: U256,
    x_v: U256,
    fee_num: u64,
    fee_den: u64,
) -> U256 {
    if x_fr.is_zero() {
        return U256::ZERO;
    }

    let r_in = reserve_in;
    let r_out = reserve_out;
    let f_n = U256::from(fee_num);
    let f_d = U256::from(fee_den);

    // Frontrun
    let amount_in_with_fee_fr = x_fr * f_n;
    let numerator_fr = amount_in_with_fee_fr * r_out;
    let denominator_fr = r_in * f_d + amount_in_with_fee_fr;
    let y_fr = numerator_fr / denominator_fr;

    let r_in_prime = r_in + x_fr;
    let r_out_prime = r_out - y_fr;

    // Victim
    let amount_in_with_fee_v = x_v * f_n;
    let numerator_v = amount_in_with_fee_v * r_out_prime;
    let denominator_v = r_in_prime * f_d + amount_in_with_fee_v;
    let y_v = numerator_v / denominator_v;

    let r_in_double_prime = r_in_prime + x_v;
    let r_out_double_prime = r_out_prime - y_v;

    // Backrun
    let amount_in_with_fee_br = y_fr * f_n;
    let numerator_br = amount_in_with_fee_br * r_in_double_prime;
    let denominator_br = r_out_double_prime * f_d + amount_in_with_fee_br;
    let x_br = numerator_br / denominator_br;

    if x_br > x_fr {
        x_br - x_fr
    } else {
        U256::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_optimal_frontrun() {
        let r_in = U256::from(100_000_000_000_000_000_000u128); // 100 WETH
        let r_out = U256::from(200_000_000_000_000_000_000u128); // 200 TOKEN
        let x_v = U256::from(1_000_000_000_000_000_000u128); // Victim buys with 1 WETH

        // Unfrontrunned victim output:
        // (200 * 0.997 * 1) / (100 * 1 + 0.997 * 1) = ~1.974
        
        // Let's say victim set high slippage: expects only 1.5 TOKEN
        let amount_out_min = U256::from(1_500_000_000_000_000_000u128);

        let opt_in = calc_optimal_frontrun_v2(r_in, r_out, x_v, amount_out_min, 997, 1000);
        assert!(opt_in.is_some());
        
        let fr_amount = opt_in.unwrap();
        println!("Optimal frontrun WETH: {}", fr_amount);
        
        // Basic sanity check: it should be > 0.
        assert!(fr_amount > U256::ZERO);

        let profit = calc_gross_profit_v2(r_in, r_out, fr_amount, x_v, 997, 1000);
        println!("Gross profit WETH: {}", profit);
        assert!(profit > U256::ZERO);
    }
}
