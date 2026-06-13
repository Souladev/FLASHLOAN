//! Solver Router — finds the optimal fill path for a SolverIntent.
//!
//! Reuses the existing PoolCache and V2/V3 constant-product math from
//! arb_searcher and sandwich_math to find the cheapest path to acquire
//! `token_out` in exchange for `token_in`, computing the spread profit.
//!
//! Capital model:
//!   The UniswapX Reactor delivers `amount_in` of `token_in` to our contract
//!   via the reactorCallback. We swap it for `token_out` on-chain. Any amount
//!   above `min_amount_out` that the user requires is our gross profit.
//!
//!   Aave V3 flashloan (0.05% fee) is used ONLY for multi-hop fills where
//!   intermediate capital exceeds what the user's input provides.
//!
//! Profitability formula:
//!   gross_spread  = simulated_output - min_amount_out
//!   flashloan_fee = amount_in * AAVE_FLASH_FEE_BPS / 10000  (if needed)
//!   gas_cost      = gas_units * gas_price_wei
//!   net_profit    = gross_spread - flashloan_fee - gas_cost

use alloy::primitives::{Address, U256};

use crate::{
    config::Config,
    types::{PoolCache, PoolState, SwapStep},
};
use super::intent_listener::{SolverIntent, AAVE_FLASH_FEE_BPS};

// ── Constants ──────────────────────────────────────────────────────────────

/// Gas estimate for a single-hop fill (approve + swap + transfer)
const GAS_SINGLE_HOP: u64 = 180_000;

/// Gas estimate for a two-hop fill (two swaps + flashloan overhead)
const GAS_TWO_HOP: u64 = 280_000;

/// Gas estimate for the Reactor.execute() overhead
const GAS_REACTOR_OVERHEAD: u64 = 80_000;

// ── Public types ───────────────────────────────────────────────────────────

/// A profitable fill plan ready for execution.
#[derive(Debug, Clone)]
pub struct SolverBid {
    /// The original intent we are filling
    pub intent: SolverIntent,

    /// Ordered swap steps to execute on-chain
    pub fill_route: Vec<SwapStep>,

    /// Amount of token_out we will transfer to the user
    /// (≥ intent.min_amount_out; excess is our profit)
    pub offered_amount: U256,

    /// Net profit in wei (after gas + flashloan fee)
    pub expected_profit: u128,

    /// Whether this fill requires an Aave V3 flashloan
    pub needs_flashloan: bool,

    /// Flashloan token and amount (if needs_flashloan is true)
    pub flashloan_token: Address,
    pub flashloan_amount: U256,
}

/// The result of evaluating an intent
#[derive(Debug, Clone)]
pub enum FillDecision {
    /// Profitable right now — execute immediately
    ExecuteNow(SolverBid),
    /// Will become profitable at `target_time` (Unix timestamp)
    WaitUntil { target_time: u64, estimated_profit: u128 },
    /// Never profitable (even at auction end)
    Unprofitable,
}

// ── Router ─────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct SolverRouter {
    pool_cache:    PoolCache,
    config:        Config,
}

impl SolverRouter {
    pub fn new(pool_cache: PoolCache, config: Config) -> Self {
        Self { pool_cache, config }
    }

    /// Find the most profitable way to fill this intent.
    ///
    /// Returns None if no route is found or if no route is profitable
    /// above `config.solver_min_profit_wei`.
    pub async fn find_best_fill(&self, intent: &SolverIntent) -> FillDecision {
        // Get current gas price estimate (fallback to 1 gwei for Base L2)
        let gas_price_wei: u128 = 1_000_000_000; // 1 gwei Base default

        let mut best_wait: Option<u64> = None;

        // ── 1. Try direct single-hop route ──────────────────────────────────
        match self.try_direct_fill(intent, gas_price_wei) {
            FillDecision::ExecuteNow(bid) => return FillDecision::ExecuteNow(bid),
            FillDecision::WaitUntil { target_time, .. } => best_wait = Some(target_time),
            FillDecision::Unprofitable => {}
        }

        // ── 2. Try WETH-bridged two-hop route ──────────────────────────────
        match self.try_weth_bridged_fill(intent, gas_price_wei) {
            FillDecision::ExecuteNow(bid) => return FillDecision::ExecuteNow(bid),
            FillDecision::WaitUntil { target_time, .. } => {
                if let Some(w) = best_wait {
                    if target_time < w { best_wait = Some(target_time); }
                } else {
                    best_wait = Some(target_time);
                }
            }
            FillDecision::Unprofitable => {}
        }

        if let Some(target_time) = best_wait {
            FillDecision::WaitUntil { target_time, estimated_profit: self.config.solver_min_profit_wei }
        } else {
            FillDecision::Unprofitable
        }
    }

    /// Direct fill: token_in → token_out in a single pool.
    fn try_direct_fill(
        &self,
        intent:        &SolverIntent,
        gas_price_wei: u128,
    ) -> FillDecision {
        let pool_state = match self.find_pool(intent.token_in, intent.token_out) {
            Some(p) => p,
            None => return FillDecision::Unprofitable,
        };
        let simulated_out = match self.simulate_swap_output(&pool_state, intent.token_in, intent.amount_in) {
            Some(out) => out,
            None => return FillDecision::Unprofitable,
        };

        // Gas cost for single hop + Reactor overhead
        let gas_cost = u128::from(GAS_SINGLE_HOP + GAS_REACTOR_OVERHEAD) * gas_price_wei;
        let gas_u256 = U256::from(gas_cost);
        let min_profit_u256 = U256::from(self.config.solver_min_profit_wei);

        let required_retention_wei = gas_u256.saturating_add(min_profit_u256);
        let required_retention_token_out = match self.wei_to_token_out(required_retention_wei, intent.token_out) {
            Some(amt) => amt,
            None => return FillDecision::Unprofitable,
        };

        if simulated_out <= required_retention_token_out {
            return FillDecision::Unprofitable;
        }

        let target_max_out = simulated_out - required_retention_token_out;

        if target_max_out >= intent.start_amount {
            // Profitable immediately
            let step = self.pool_to_swap_step(&pool_state, intent.token_in, intent.token_out);
            let gross_profit = simulated_out.saturating_sub(intent.current_min_amount_out);
            let expected_profit_wei = self.token_out_to_wei(gross_profit, intent.token_out).unwrap_or(U256::ZERO);
            let net_profit_wei = expected_profit_wei.try_into().unwrap_or(u128::MAX).saturating_sub(gas_cost);
            
            let bid = SolverBid {
                intent:          intent.clone(),
                fill_route:      vec![step],
                offered_amount:  intent.current_min_amount_out + U256::from(1),
                expected_profit: net_profit_wei,
                needs_flashloan: false,
                flashloan_token: Address::ZERO,
                flashloan_amount: U256::ZERO,
            };
            return FillDecision::ExecuteNow(bid);
        }

        if target_max_out < intent.end_amount {
            return FillDecision::Unprofitable; // Never profitable
        }

        // Calculate target time for Dutch auction decay
        let start = intent.start_amount;
        let end   = intent.end_amount;
        let decayed_needed = start - target_max_out;
        let total_decay    = start - end;
        
        let duration = intent.decay_end_time.saturating_sub(intent.decay_start_time);
        
        // time_fraction = decayed_needed / total_decay
        // We use U256 for precision multiplication before division
        let elapsed_needed_u256 = decayed_needed * U256::from(duration) / total_decay;
        let elapsed_needed: u64 = elapsed_needed_u256.try_into().unwrap_or(duration);
        
        let target_time = intent.decay_start_time + elapsed_needed;
        
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        
        let exact_min_out = if now >= intent.decay_end_time {
            intent.end_amount
        } else if now <= intent.decay_start_time {
            intent.start_amount
        } else {
            let duration = intent.decay_end_time - intent.decay_start_time;
            let elapsed = now - intent.decay_start_time;
            let delta = intent.start_amount - intent.end_amount;
            intent.start_amount - (delta * U256::from(elapsed) / U256::from(duration))
        };

        if now >= target_time {
            // Should be profitable right now
            let step = self.pool_to_swap_step(&pool_state, intent.token_in, intent.token_out);
            let gross_profit = simulated_out.saturating_sub(exact_min_out);
            let expected_profit_wei = self.token_out_to_wei(gross_profit, intent.token_out).unwrap_or(U256::ZERO);
            let net_profit_wei = expected_profit_wei.try_into().unwrap_or(u128::MAX).saturating_sub(gas_cost);

            let bid = SolverBid {
                intent:          intent.clone(),
                fill_route:      vec![step],
                offered_amount:  exact_min_out + U256::from(1),
                expected_profit: net_profit_wei,
                needs_flashloan: false,
                flashloan_token: Address::ZERO,
                flashloan_amount: U256::ZERO,
            };
            FillDecision::ExecuteNow(bid)
        } else {
            FillDecision::WaitUntil { target_time, estimated_profit: self.config.solver_min_profit_wei }
        }
    }

    /// Two-hop fill via WETH bridge: token_in → WETH → token_out.
    ///
    /// Used when there's no direct pool but both tokens have WETH pairs.
    /// Requires an Aave V3 flashloan to handle the intermediate WETH step.
    fn try_weth_bridged_fill(
        &self,
        intent:        &SolverIntent,
        gas_price_wei: u128,
    ) -> FillDecision {
        let (weth_eth, weth_base) = self.weth_addresses();
        
        let weth = if self.pool_cache.contains_key(&weth_eth) || self.find_pool(intent.token_in, weth_eth).is_some() {
            weth_eth
        } else if self.find_pool(intent.token_in, weth_base).is_some() {
            weth_base
        } else {
            return FillDecision::Unprofitable;
        };

        // Skip if token_in or token_out IS WETH (direct would have caught it)
        if intent.token_in == weth || intent.token_out == weth {
            return FillDecision::Unprofitable;
        }

        let pool_in   = match self.find_pool(intent.token_in, weth) {
            Some(p) => p,
            None => return FillDecision::Unprofitable,
        };
        let pool_out  = match self.find_pool(weth, intent.token_out) {
            Some(p) => p,
            None => return FillDecision::Unprofitable,
        };

        let weth_mid  = match self.simulate_swap_output(&pool_in,  intent.token_in, intent.amount_in) {
            Some(out) => out,
            None => return FillDecision::Unprofitable,
        };
        let final_out = match self.simulate_swap_output(&pool_out, weth, weth_mid) {
            Some(out) => out,
            None => return FillDecision::Unprofitable,
        };

        // Aave flashloan fee on the WETH intermediate amount (0.05%)
        let flashloan_fee = (weth_mid.try_into().unwrap_or(u128::MAX))
            .saturating_mul(AAVE_FLASH_FEE_BPS)
            / 10_000;

        // Gas cost for two hops + flashloan overhead + Reactor
        let gas_cost = u128::from(GAS_TWO_HOP + GAS_REACTOR_OVERHEAD) * gas_price_wei;

        let required_retention_wei = U256::from(gas_cost)
            .saturating_add(U256::from(self.config.solver_min_profit_wei))
            .saturating_add(U256::from(flashloan_fee));
            
        let required_retention_token_out = match self.wei_to_token_out(required_retention_wei, intent.token_out) {
            Some(amt) => amt,
            None => return FillDecision::Unprofitable,
        };

        if final_out <= required_retention_token_out {
            return FillDecision::Unprofitable;
        }

        let target_max_out = final_out - required_retention_token_out;

        if target_max_out >= intent.start_amount {
            let step_in  = self.pool_to_swap_step(&pool_in,  intent.token_in, weth);
            let step_out = self.pool_to_swap_step(&pool_out, weth, intent.token_out);
            let gross_profit = final_out.saturating_sub(intent.current_min_amount_out);
            let expected_profit_wei = self.token_out_to_wei(gross_profit, intent.token_out).unwrap_or(U256::ZERO);
            let net_profit_wei = expected_profit_wei.try_into().unwrap_or(u128::MAX).saturating_sub(gas_cost).saturating_sub(flashloan_fee);

            let bid = SolverBid {
                intent:           intent.clone(),
                fill_route:       vec![step_in, step_out],
                offered_amount:   intent.current_min_amount_out + U256::from(1),
                expected_profit:  net_profit_wei,
                needs_flashloan:  true,
                flashloan_token:  weth,
                flashloan_amount: weth_mid,
            };
            return FillDecision::ExecuteNow(bid);
        }

        if target_max_out < intent.end_amount {
            return FillDecision::Unprofitable;
        }

        let start = intent.start_amount;
        let end   = intent.end_amount;
        let decayed_needed = start - target_max_out;
        let total_decay    = start - end;
        
        let duration = intent.decay_end_time.saturating_sub(intent.decay_start_time);
        
        let elapsed_needed_u256 = decayed_needed * U256::from(duration) / total_decay;
        let elapsed_needed: u64 = elapsed_needed_u256.try_into().unwrap_or(duration);
        
        let target_time = intent.decay_start_time + elapsed_needed;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();

        let exact_min_out = if now >= intent.decay_end_time {
            intent.end_amount
        } else if now <= intent.decay_start_time {
            intent.start_amount
        } else {
            let duration = intent.decay_end_time - intent.decay_start_time;
            let elapsed = now - intent.decay_start_time;
            let delta = intent.start_amount - intent.end_amount;
            intent.start_amount - (delta * U256::from(elapsed) / U256::from(duration))
        };

        if now >= target_time {
            let step_in  = self.pool_to_swap_step(&pool_in,  intent.token_in, weth);
            let step_out = self.pool_to_swap_step(&pool_out, weth, intent.token_out);
            let gross_profit = final_out.saturating_sub(exact_min_out);
            let expected_profit_wei = self.token_out_to_wei(gross_profit, intent.token_out).unwrap_or(U256::ZERO);
            let net_profit_wei = expected_profit_wei.try_into().unwrap_or(u128::MAX).saturating_sub(gas_cost).saturating_sub(flashloan_fee);

            let bid = SolverBid {
                intent:           intent.clone(),
                fill_route:       vec![step_in, step_out],
                offered_amount:   exact_min_out + U256::from(1),
                expected_profit:  net_profit_wei,
                needs_flashloan:  true,
                flashloan_token:  weth,
                flashloan_amount: weth_mid,
            };
            FillDecision::ExecuteNow(bid)
        } else {
            FillDecision::WaitUntil { target_time, estimated_profit: self.config.solver_min_profit_wei }
        }
    }

    // ── Internal helpers ────────────────────────────────────────────────────

    fn weth_addresses(&self) -> (Address, Address) {
        let weth_eth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
        let weth_base: Address = "0x4200000000000000000000000000000000000006".parse().unwrap();
        (weth_eth, weth_base)
    }

    fn wei_to_token_out(&self, wei_amount: U256, token_out: Address) -> Option<U256> {
        let (weth_eth, weth_base) = self.weth_addresses();
        if token_out == weth_eth || token_out == weth_base {
            return Some(wei_amount);
        }
        if let Some(p) = self.find_pool(weth_eth, token_out) {
            if let Some(out) = self.simulate_swap_output(&p, weth_eth, wei_amount) { return Some(out); }
        }
        if let Some(p) = self.find_pool(weth_base, token_out) {
            if let Some(out) = self.simulate_swap_output(&p, weth_base, wei_amount) { return Some(out); }
        }
        None
    }

    fn token_out_to_wei(&self, token_amount: U256, token_out: Address) -> Option<U256> {
        let (weth_eth, weth_base) = self.weth_addresses();
        if token_out == weth_eth || token_out == weth_base {
            return Some(token_amount);
        }
        if let Some(p) = self.find_pool(token_out, weth_eth) {
            if let Some(out) = self.simulate_swap_output(&p, token_out, token_amount) { return Some(out); }
        }
        if let Some(p) = self.find_pool(token_out, weth_base) {
            if let Some(out) = self.simulate_swap_output(&p, token_out, token_amount) { return Some(out); }
        }
        None
    }

    fn find_pool(&self, token_a: Address, token_b: Address) -> Option<PoolState> {
        for entry in self.pool_cache.iter() {
            let state = entry.value();
            let (t0, t1) = match state {
                PoolState::V2(s) => (s.token0, s.token1),
                PoolState::V3(s) => (s.token0, s.token1),
            };
            if (t0 == token_a && t1 == token_b) || (t0 == token_b && t1 == token_a) {
                return Some(state.clone());
            }
        }
        None
    }

    /// Simulate the output of swapping `amount_in` of `token_in` through `pool`.
    ///
    /// Uses constant-product AMM math (the same as arb_searcher).
    fn simulate_swap_output(
        &self,
        pool:     &PoolState,
        token_in: Address,
        amount_in: U256,
    ) -> Option<U256> {
        match pool {
            PoolState::V2(v2) => {
                let (reserve_in, reserve_out) = if token_in == v2.token0 {
                    (U256::from(v2.reserve0), U256::from(v2.reserve1))
                } else {
                    (U256::from(v2.reserve1), U256::from(v2.reserve0))
                };

                if reserve_in.is_zero() || reserve_out.is_zero() {
                    return None;
                }

                // getAmountOut with fee: (amountIn * fee_num * reserveOut)
                //                       / (reserveIn * fee_denom + amountIn * fee_num)
                let fee_num   = U256::from(v2.fee_num as u64);
                let fee_denom = U256::from(v2.fee_denom as u64);
                let amt_in_fee = amount_in * fee_num;
                let numerator  = amt_in_fee * reserve_out;
                let denominator = reserve_in * fee_denom + amt_in_fee;

                if denominator.is_zero() {
                    return None;
                }

                Some(numerator / denominator)
            }
            PoolState::V3(v3) => {
                // Simplified V3 estimate using current sqrt_price and liquidity.
                // A full tick-level simulation would be more accurate but this
                // gives a good enough estimate for profitability gating.
                // Full REVM simulation happens at execution time.
                if v3.liquidity == 0 {
                    return None;
                }

                // Use V2-style approximation with V3 fee
                let fee_bps    = v3.fee as u128; // fee in ppm (e.g. 3000 = 0.3%)
                let fee_factor = 1_000_000u128 - fee_bps;
                let amt_u128: u128 = amount_in.try_into().ok()?;

                // sqrt_price_x96: price = (sqrtP / 2^96)^2
                let sqrt_price = v3.sqrt_price_x96;
                let q96 = U256::from(1u128 << 96);

                // price of token1 in terms of token0
                let price_sq = (sqrt_price * sqrt_price) / (q96 * q96);

                let zero_for_one = token_in == v3.token0;
                let out = if zero_for_one {
                    // Selling token0 for token1: output ≈ amountIn * price * fee
                    let out_u256 = amount_in * price_sq * U256::from(fee_factor) / U256::from(1_000_000u64);
                    out_u256
                } else {
                    // Selling token1 for token0: output ≈ amountIn / price * fee
                    if price_sq.is_zero() {
                        return None;
                    }
                    let out_u256 = amount_in * U256::from(fee_factor) / (price_sq * U256::from(1_000_000u64));
                    out_u256
                };

                if out.is_zero() { None } else { Some(out) }
            }
        }
    }

    fn pool_to_swap_step(
        &self,
        pool:     &PoolState,
        token_in: Address,
        token_out: Address,
    ) -> SwapStep {
        match pool {
            PoolState::V2(v2) => SwapStep {
                pool:     v2.pool,
                token_in,
                token_out,
                dex_type: v2.dex_type as u8,
                fee:      v2.fee_num as u32,
            },
            PoolState::V3(v3) => SwapStep {
                pool:     v3.pool,
                token_in,
                token_out,
                dex_type: 1u8, // UniswapV3
                fee:      v3.fee,
            },
        }
    }
}
