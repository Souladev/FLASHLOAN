use alloy::primitives::{Address, U256, U512};
use crate::types::{PoolState, V2State, V3State};

/// A Curve pool snapshot state
#[derive(Debug, Clone)]
pub struct CurvePoolState {
    pub pool: Address,
    pub tokens: Vec<Address>,
    pub balances: Vec<U256>,
    pub a: U256,
    pub fee: U256,
}

/// A Balancer V2 Weighted pool snapshot state
#[derive(Debug, Clone)]
pub struct BalancerWeightedPoolState {
    pub pool: Address,
    pub tokens: Vec<Address>,
    pub balances: Vec<U256>,
    pub weights: Vec<U256>,
    pub swap_fee: U256,
}

fn u512_isqrt(mut n: U512) -> U512 {
    if n.is_zero() {
        return U512::ZERO;
    }
    let mut x = U512::from(1) << (n.bit_len() / 2 + 1);
    let mut y = (x + n / x) >> 1;
    while y < x {
        x = y;
        y = (x + n / x) >> 1;
    }
    x
}

fn isqrt_u256(mut n: U256) -> U256 {
    if n.is_zero() {
        return U256::ZERO;
    }
    let mut x = U256::from(1) << (n.bit_len() / 2 + 1);
    let mut y = (x + n / x) >> 1;
    while y < x {
        x = y;
        y = (x + n / x) >> 1;
    }
    x
}

fn u512_to_u256(val: U512) -> U256 {
    let limbs = val.into_limbs();
    for i in 4..8 {
        if limbs[i] != 0 {
            return U256::MAX;
        }
    }
    U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]])
}

/// Represents a liquidity pool snapshot capable of analytical simulation.
pub trait MarginalPrice {
    /// Marginal price at zero flow, Q128 fixed point, net of fee.
    fn spot_price(&self, token_in: Address, token_out: Address) -> U256;

    /// Returns the input amount (`Δx`) required to push the pool's marginal price
    /// exactly to the target `lambda` (net of fee).
    /// - Returns 0 if `lambda` is worse than `spot_price`.
    /// - Returns the finite exhaustion `Δx` if `lambda` is better than spot but the 
    ///   pool hits a capacity limit (e.g. V3 tick boundary).
    fn amount_in_for_lambda(&self, lambda: U256, token_in: Address, token_out: Address) -> U256;

    /// Simulates the exact discrete output (`Δy`) for a given input (`Δx`),
    /// strictly enforcing EVM integer rounding fidelity and returning post-fee output.
    fn simulate_exact_out(&self, amount_in: U256, token_in: Address, token_out: Address) -> U256;
}

#[derive(Debug, Clone)]
pub enum PoolModel {
    UniswapV2(V2State),
    UniswapV3(V3State),
    Curve(CurvePoolState),
    Balancer(BalancerWeightedPoolState),
}

impl From<PoolState> for PoolModel {
    fn from(state: PoolState) -> Self {
        match state {
            PoolState::V2(s) => PoolModel::UniswapV2(s),
            PoolState::V3(s) => PoolModel::UniswapV3(s),
        }
    }
}

impl MarginalPrice for PoolModel {
    fn spot_price(&self, token_in: Address, token_out: Address) -> U256 {
        match self {
            PoolModel::UniswapV2(state) => state.spot_price(token_in, token_out),
            PoolModel::UniswapV3(state) => state.spot_price(token_in, token_out),
            PoolModel::Curve(state) => state.spot_price(token_in, token_out),
            PoolModel::Balancer(state) => state.spot_price(token_in, token_out),
        }
    }

    fn amount_in_for_lambda(&self, lambda: U256, token_in: Address, token_out: Address) -> U256 {
        match self {
            PoolModel::UniswapV2(state) => state.amount_in_for_lambda(lambda, token_in, token_out),
            PoolModel::UniswapV3(state) => state.amount_in_for_lambda(lambda, token_in, token_out),
            PoolModel::Curve(state) => state.amount_in_for_lambda(lambda, token_in, token_out),
            PoolModel::Balancer(state) => state.amount_in_for_lambda(lambda, token_in, token_out),
        }
    }

    fn simulate_exact_out(&self, amount_in: U256, token_in: Address, token_out: Address) -> U256 {
        match self {
            PoolModel::UniswapV2(state) => state.simulate_exact_out(amount_in, token_in, token_out),
            PoolModel::UniswapV3(state) => state.simulate_exact_out(amount_in, token_in, token_out),
            PoolModel::Curve(state) => state.simulate_exact_out(amount_in, token_in, token_out),
            PoolModel::Balancer(state) => state.simulate_exact_out(amount_in, token_in, token_out),
        }
    }
}

// Q128 scale constant
const Q128: U256 = U256::from_limbs([0, 0, 1, 0]); // 2^128

// --- Uniswap V2 Implementation ---
impl MarginalPrice for V2State {
    fn spot_price(&self, token_in: Address, token_out: Address) -> U256 {
        let (reserve_in, reserve_out) = if token_in == self.token0 {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        };

        if reserve_in == 0 { return U256::ZERO; }

        let r_in = U256::from(reserve_in);
        let r_out = U256::from(reserve_out);
        let fee_multiplier = U256::from(self.fee_num);
        let fee_denominator = U256::from(self.fee_denom);

        // Spot price dy/dx = (r_out / r_in) * (fee_num / fee_denom)
        // Scaled to Q128
        let num = (r_out * Q128) * fee_multiplier;
        let den = r_in * fee_denominator;
        
        num / den
    }

    fn amount_in_for_lambda(&self, lambda: U256, token_in: Address, token_out: Address) -> U256 {
        let spot = self.spot_price(token_in, token_out);
        if lambda >= spot {
            return U256::ZERO; // target price is worse than or equal to current spot
        }
        if lambda.is_zero() {
            return U256::MAX; // wants to trade infinitely
        }

        let (reserve_in, reserve_out) = if token_in == self.token0 {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        };

        let r_in = U256::from(reserve_in);
        let r_out = U256::from(reserve_out);
        let f_num = U256::from(self.fee_num);
        let f_den = U256::from(self.fee_denom);

        // Marginal price at Δx:
        // dy/dx = r_in * r_out * f_num * f_den / (r_in * f_den + Δx * f_num)^2
        // We want this to equal lambda (in Q128).
        // lambda / Q128 = (r_in * r_out * f_num * f_den) / (r_in * f_den + Δx * f_num)^2
        // (r_in * f_den + Δx * f_num)^2 = (r_in * r_out * f_num * f_den * Q128) / lambda
        // r_in * f_den + Δx * f_num = sqrt( (r_in * r_out * f_num * f_den * Q128) / lambda )
        // Δx = [ sqrt( ... ) - r_in * f_den ] / f_num
        
        let numerator = r_in * r_out * f_num * f_den * Q128;
        let right_side = numerator / lambda;
        let sqrt_val = isqrt_u256(right_side); // integer sqrt approximation
        
        let subtrahend = r_in * f_den;
        if sqrt_val <= subtrahend {
            return U256::ZERO;
        }

        (sqrt_val - subtrahend) / f_num
    }

    fn simulate_exact_out(&self, amount_in: U256, token_in: Address, _token_out: Address) -> U256 {
        let (reserve_in, reserve_out) = if token_in == self.token0 {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        };

        let r_in = U256::from(reserve_in);
        let r_out = U256::from(reserve_out);
        
        // dy = (amount_in * fee_num * reserve_out) / (reserve_in * fee_denom + amount_in * fee_num)
        let amount_in_with_fee = amount_in * U256::from(self.fee_num);
        let numerator = amount_in_with_fee * r_out;
        let denominator = (r_in * U256::from(self.fee_denom)) + amount_in_with_fee;

        if denominator.is_zero() {
            return U256::ZERO;
        }
        numerator / denominator
    }
}

// --- Uniswap V3 Implementation ---
impl MarginalPrice for V3State {
    fn spot_price(&self, token_in: Address, _token_out: Address) -> U256 {
        let sqrt_p_512 = U512::from(self.sqrt_price_x96);
        let s2_512 = sqrt_p_512 * sqrt_p_512;
        let fee_multiplier = U512::from(1000000 - self.fee);
        let fee_denom = U512::from(1000000);

        if token_in == self.token0 {
            // lambda = (s^2 / 2^64) * (1-f)
            let lambda_512 = (s2_512 * fee_multiplier) / (fee_denom << 64);
            u512_to_u256(lambda_512)
        } else {
            // lambda = (2^320 / s^2) * (1-f)
            if s2_512.is_zero() { return U256::ZERO; }
            let num_512 = (U512::from(1) << 320) * fee_multiplier;
            let lambda_512 = num_512 / (s2_512 * fee_denom);
            u512_to_u256(lambda_512)
        }
    }

    fn amount_in_for_lambda(&self, lambda: U256, token_in: Address, _token_out: Address) -> U256 {
        if lambda.is_zero() { return U256::ZERO; }
        
        let lambda_512 = U512::from(lambda);
        let s_512 = U512::from(self.sqrt_price_x96);
        let l_512 = U512::from(self.liquidity);
        let fee_multiplier = U512::from(1000000 - self.fee);
        let fee_denom = U512::from(1000000);

        if token_in == self.token0 {
            // s_new = sqrt( (lambda * 2^64 * fee_denom) / fee_multiplier )
            let s_new_sq = (lambda_512 * (U512::from(1) << 64) * fee_denom) / fee_multiplier;
            let s_new = u512_isqrt(s_new_sq);
            
            if s_new >= s_512 { return U256::ZERO; }
            
            // dx = (L * 2^96 * (s - s_new) * fee_denom) / (s * s_new * fee_multiplier)
            let num = l_512 * (U512::from(1) << 96) * (s_512 - s_new) * fee_denom;
            let den = s_512 * s_new * fee_multiplier;
            let dx_512 = num / den;
            u512_to_u256(dx_512)
        } else {
            // s_new = sqrt( (2^320 * fee_multiplier) / (lambda * fee_denom) )
            let num = (U512::from(1) << 320) * fee_multiplier;
            let den = lambda_512 * fee_denom;
            let s_new_sq = num / den;
            let s_new = u512_isqrt(s_new_sq);
            
            if s_new <= s_512 { return U256::ZERO; }
            
            // dy = (L * (s_new - s) * fee_denom) / (2^96 * fee_multiplier)
            let num2 = l_512 * (s_new - s_512) * fee_denom;
            let den2 = (U512::from(1) << 96) * fee_multiplier;
            let dy_512 = num2 / den2;
            u512_to_u256(dy_512)
        }
    }

    fn simulate_exact_out(&self, amount_in: U256, token_in: Address, _token_out: Address) -> U256 {
        if amount_in.is_zero() { return U256::ZERO; }
        
        let dx_in = U512::from(amount_in);
        let s_512 = U512::from(self.sqrt_price_x96);
        let l_512 = U512::from(self.liquidity);
        let fee_multiplier = U512::from(1000000 - self.fee);
        let fee_denom = U512::from(1000000);

        if token_in == self.token0 {
            // dx_true = dx_in * fee_multiplier / fee_denom
            let dx_true = (dx_in * fee_multiplier) / fee_denom;
            // s_new = (L * 2^96 * s) / (dx_true * s + L * 2^96)
            let l_2_96 = l_512 * (U512::from(1) << 96);
            let num = l_2_96 * s_512;
            let den = dx_true * s_512 + l_2_96;
            let s_new = num / den;
            
            if s_new >= s_512 { return U256::ZERO; }
            
            // dy_out = (L * (s - s_new)) / 2^96
            let dy_out = (l_512 * (s_512 - s_new)) / (U512::from(1) << 96);
            u512_to_u256(dy_out)
        } else {
            // dy_true = dy_in * fee_multiplier / fee_denom
            let dy_true = (dx_in * fee_multiplier) / fee_denom;
            // s_new = s + (dy_true * 2^96) / L
            if l_512.is_zero() { return U256::ZERO; }
            let s_new = s_512 + ((dy_true * (U512::from(1) << 96)) / l_512);
            
            if s_new <= s_512 { return U256::ZERO; }
            
            // dx_out = (L * 2^96 * (s_new - s)) / (s * s_new)
            let num = l_512 * (U512::from(1) << 96) * (s_new - s_512);
            let den = s_512 * s_new;
            let dx_out = num / den;
            u512_to_u256(dx_out)
        }
    }
}

// --- Curve Implementation ---
impl MarginalPrice for CurvePoolState {
    fn spot_price(&self, _token_in: Address, _token_out: Address) -> U256 { unimplemented!() }
    fn amount_in_for_lambda(&self, _lambda: U256, _token_in: Address, _token_out: Address) -> U256 { unimplemented!() }
    fn simulate_exact_out(&self, _amount_in: U256, _token_in: Address, _token_out: Address) -> U256 { unimplemented!() }
}

// --- Balancer Implementation ---
impl MarginalPrice for BalancerWeightedPoolState {
    fn spot_price(&self, _token_in: Address, _token_out: Address) -> U256 { unimplemented!() }
    fn amount_in_for_lambda(&self, _lambda: U256, _token_in: Address, _token_out: Address) -> U256 { unimplemented!() }
    fn simulate_exact_out(&self, _amount_in: U256, _token_in: Address, _token_out: Address) -> U256 { unimplemented!() }
}
