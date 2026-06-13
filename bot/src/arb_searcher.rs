//! Arbitrage searcher.
//!
//! Algorithm:
//!   1. At startup: build a directed graph of all token pairs.
//!      Edge A→B in pool P has weight = -log(effective_output_rate_with_fee).
//!      A negative cycle in this graph = profitable arbitrage.
//!
//!   2. Pre-compute all candidate 2-hop and 3-hop routes at startup.
//!
//!   3. On each `pool_updated` notification: re-evaluate only routes that
//!      touch the updated pool (O(routes) not O(all_edges) — fast).
//!
//!   4. For each candidate route with positive gross profit:
//!      • Use ternary search to find the optimal flashloan amount.
//!      • Deduct gas estimate + loan fee + bribe to get minNetProfit.
//!      • Emit ArbOpportunity if minNetProfit > config.min_profit_wei.

use crate::{
    config::Config,
    types::{ArbOpportunity, DexType, PoolCache, PoolState, SwapStep},
};
use alloy::primitives::{Address, U256};
use tokio::sync::{broadcast, mpsc};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::collections::HashMap;


// ════════════════════════════════════════════════════════════════════════
//  Constants
// ════════════════════════════════════════════════════════════════════════

/// Estimated gas units for a 2-hop arb. Adjust after profiling on mainnet.
const GAS_ESTIMATE_2HOP: u64 = 175_000;
/// Estimated gas units for a 3-hop arb.
const GAS_ESTIMATE_3HOP: u64 = 245_000;
/// Aave V3 flash loan fee in basis points (5 bps = 0.05%).
const AAVE_FEE_BPS: u128 = 5;
/// Balancer V2 flash loan fee (currently 0%).
#[allow(dead_code)]
const BALANCER_FEE_BPS: u128 = 0;


// ════════════════════════════════════════════════════════════════════════
//  Entry point
// ════════════════════════════════════════════════════════════════════════

/// Start the arb searcher loop.
///
/// Receives `pool_updated` notifications, re-evaluates affected routes,
/// and sends `ArbOpportunity` on the output channel.
pub async fn run(
    cache:         PoolCache,
    mut pool_rx:   broadcast::Receiver<Address>,
    opp_tx:        mpsc::Sender<ArbOpportunity>,
    config:        Config,
    gas_price_wei: Arc<AtomicU64>,  // updated by main loop from eth_gasPrice
) {
    // Build candidate route list once at startup.
    let mut routes = build_routes(&cache);
    tracing::info!("Pre-computed {} candidate arb routes", routes.len());

    let mut pool_to_routes: HashMap<Address, Vec<usize>> = HashMap::new();
    for (idx, route) in routes.iter().enumerate() {
        for hop in &route.hops {
            let entry = pool_to_routes.entry(hop.0).or_default();
            if entry.last() != Some(&idx) {
                entry.push(idx);
            }
        }
    }
    
    let mut last_cache_len = cache.len();

    loop {
        // Wait for a pool state update.
        let updated_pool = match pool_rx.recv().await {
            Ok(addr) => addr,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("Arb searcher lagged {n} events — some opportunities missed");
                continue;
            }
            Err(_) => break,
        };
        
        if cache.len() > last_cache_len {
            routes = build_routes(&cache);
            pool_to_routes.clear();
            for (idx, route) in routes.iter().enumerate() {
                for hop in &route.hops {
                    let entry = pool_to_routes.entry(hop.0).or_default();
                    if entry.last() != Some(&idx) {
                        entry.push(idx);
                    }
                }
            }
            last_cache_len = cache.len();
            tracing::info!("Re-computed {} candidate arb routes (cache grew to {})", routes.len(), last_cache_len);
        }

        // Re-evaluate only routes that include the updated pool using the index
        let current_gas = gas_price_wei.load(Ordering::Relaxed) as u128;
        if let Some(affected_indices) = pool_to_routes.get(&updated_pool) {
            for &idx in affected_indices {
                let route = &routes[idx];
                if let Some(opp) = evaluate_route(route, &cache, &config, current_gas) {
                    tracing::info!(
                        profit_wei = %opp.min_net_profit_wei,
                        loan_amount = %opp.flashloan_amount,
                        steps = opp.steps.len(),
                        "Opportunity found"
                    );
                    let _ = opp_tx.send(opp).await;
                }
            }
        }
    }
}

// ════════════════════════════════════════════════════════════════════════
//  Route definition
// ════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone)]
pub struct CandidateRoute {
    /// Ordered list of (pool_address, token_in, token_out, dex_type, fee).
    pub hops: Vec<(Address, Address, Address, DexType, u32)>,
}

impl CandidateRoute {
    pub fn touches(&self, pool: Address) -> bool {
        self.hops.iter().any(|h| h.0 == pool)
    }

    pub fn step_count(&self) -> usize {
        self.hops.len()
    }
}

// ════════════════════════════════════════════════════════════════════════
//  Route building — 2-hop and 3-hop cycles
// ════════════════════════════════════════════════════════════════════════

fn build_routes(cache: &PoolCache) -> Vec<CandidateRoute> {
    let pools: Vec<_> = cache.iter().map(|e| e.value().clone()).collect();
    let mut routes = Vec::new();

    // ── 2-hop: buy token B from pool 1, sell token B on pool 2 ────────
    for i in 0..pools.len() {
        for j in 0..pools.len() {
            if i == j { continue; }

            let pi = &pools[i];
            let pj = &pools[j];

            // Find a common token pair: A→B via pool_i, B→A via pool_j
            for &(ta, tb) in &[
                (pi.token0(), pi.token1()),
                (pi.token1(), pi.token0()),
            ] {
                // pool_j must go from tb back to ta
                let pj_t0 = pj.token0();
                let pj_t1 = pj.token1();
                if (pj_t0 == tb && pj_t1 == ta) || (pj_t0 == ta && pj_t1 == tb) {
                    let (dex_i, fee_i) = pool_dex_fee(pi);
                    let (dex_j, fee_j) = pool_dex_fee(pj);

                    routes.push(CandidateRoute {
                        hops: vec![
                            (pi.address(), ta, tb, dex_i, fee_i),
                            (pj.address(), tb, ta, dex_j, fee_j),
                        ],
                    });
                }
            }
        }
    }

    // ── 3-hop: A→B→C→A via three different pools ──────────────────────
    for i in 0..pools.len() {
        for j in 0..pools.len() {
            for k in 0..pools.len() {
                if i == j || j == k || i == k { continue; }

                let pi = &pools[i];
                let pj = &pools[j];
                let pk = &pools[k];

                for &(ta, tb) in &[
                    (pi.token0(), pi.token1()),
                    (pi.token1(), pi.token0()),
                ] {
                    // pj: tb → tc
                    for &tc in &[pj.token0(), pj.token1()] {
                        if tc == ta || tc == tb { continue; }
                        let pj_other = if pj.token0() == tb { pj.token1() } else { pj.token0() };
                        if pj_other != tc { continue; }

                        // pk: tc → ta
                        let pk_matches =
                            (pk.token0() == tc && pk.token1() == ta)
                            || (pk.token0() == ta && pk.token1() == tc);
                        if !pk_matches { continue; }

                        let (dex_i, fee_i) = pool_dex_fee(pi);
                        let (dex_j, fee_j) = pool_dex_fee(pj);
                        let (dex_k, fee_k) = pool_dex_fee(pk);

                        routes.push(CandidateRoute {
                            hops: vec![
                                (pi.address(), ta, tb, dex_i, fee_i),
                                (pj.address(), tb, tc, dex_j, fee_j),
                                (pk.address(), tc, ta, dex_k, fee_k),
                            ],
                        });
                    }
                }
            }
        }
    }

    // Deduplicate
    routes.sort_by_key(|r| {
        r.hops.iter().map(|h| format!("{:?}-{:?}", h.0, h.1)).collect::<Vec<_>>().join(",")
    });
    routes.dedup_by_key(|r| {
        r.hops.iter().map(|h| format!("{:?}-{:?}", h.0, h.1)).collect::<Vec<_>>().join(",")
    });

    routes
}

fn pool_dex_fee(state: &PoolState) -> (DexType, u32) {
    match state {
        PoolState::V2(s) => (s.dex_type, s.fee_num),
        PoolState::V3(s) => (DexType::UniswapV3, s.fee),
    }
}

// ════════════════════════════════════════════════════════════════════════
//  Route evaluation
// ════════════════════════════════════════════════════════════════════════

pub fn evaluate_route(
    route:         &CandidateRoute,
    cache:         &PoolCache,
    config:        &Config,
    gas_price_wei: u128,
) -> Option<ArbOpportunity> {
    // Snap current pool states for this evaluation (avoid holding DashMap locks).
    let mut states: arrayvec::ArrayVec<PoolState, 3> = arrayvec::ArrayVec::new();
    for hop in route.hops.iter() {
        if let Some(entry) = cache.get(&hop.0) {
            states.push(entry.value().clone());
        }
    }

    if states.len() != route.hops.len() {
        return None; // some pool not in cache yet
    }

    // ── Find optimal flashloan amount ────────────────
    let loan_token = route.hops[0].1; // first tokenIn = loan token

    // Search range: 0.001 ETH to config.max_loan_wei
    let lo = U256::from(1_000_000_000_000_000u128); // 0.001 ETH
    let hi = U256::from(config.max_loan_wei);

    let (optimal_amount, gross_profit) = if route.step_count() == 2 
        && matches!(&states[0], PoolState::V2(_)) 
        && matches!(&states[1], PoolState::V2(_)) 
    {
        let opt1 = analytical_optimal_2hop(route, &states).clamp(lo, hi);
        let opt2 = (opt1 + U256::from(1)).clamp(lo, hi);
        let p1 = simulate_profit(route, &states, opt1);
        let p2 = simulate_profit(route, &states, opt2);
        if p2 > p1 { (opt2, p2) } else { (opt1, p1) }
    } else {
        ternary_search_optimal(route, &states, lo, hi)
    };

    if gross_profit == U256::ZERO {
        tracing::debug!("evaluate_route: gross_profit is zero");
        return None;
    }

    // ── Deduct all costs from gross profit ──────────────────────────────
    let gas_units = if route.step_count() == 2 {
        GAS_ESTIMATE_2HOP
    } else {
        GAS_ESTIMATE_3HOP
    } as u128;

    // OP Stack (Base) L1 Data Fee estimate (blobs made this very cheap ~0.00001 ETH)
    let l1_data_fee_estimate_wei = 100_000_000u128; // 0.1 Gwei
    let gas_cost_wei = (gas_units * gas_price_wei) + l1_data_fee_estimate_wei;

    // Use Aave V3 for Base/Arbitrum flashloans (0.05% fee)
    // Balancer is less liquid on these L2s compared to Aave.
    let provider = 0u8; // 0 = No Flashloan (UniswapX solver mode uses user capital)
    let loan_fee_wei = 0u128; // <--- Set to 0 because UniswapX user provides capital

    let gross_u256 = gross_profit;
    let bribe_wei  = (gross_u256 * U256::from(config.bribe_percent)) / U256::from(100);

    let total_costs = U256::from(gas_cost_wei + loan_fee_wei) + bribe_wei;
    if gross_u256 <= total_costs {
        tracing::debug!(
            gross = %gross_u256,
            costs = %total_costs,
            gas = gas_cost_wei,
            loan_fee = loan_fee_wei,
            bribe = %bribe_wei,
            optimal = %optimal_amount,
            "evaluate_route: unprofitable after deductions"
        );
        return None; // not profitable after all deductions
    }

    let min_net_profit_wei = gross_u256 - total_costs;

    // Apply minimum threshold.
    if min_net_profit_wei < U256::from(config.min_profit_wei) {
        tracing::debug!(
            net_profit = %min_net_profit_wei,
            min_profit = config.min_profit_wei,
            "evaluate_route: below min_profit_wei threshold"
        );
        return None;
    }

    // ── Build SwapStep list ──────────────────────────────────────────────
    let steps: Vec<SwapStep> = route
        .hops
        .iter()
        .map(|h| SwapStep {
            pool:      h.0,
            token_in:  h.1,
            token_out: h.2,
            dex_type:  h.3 as u8,
            fee:       h.4,
            amount_in: alloy::primitives::U256::ZERO,
        })
        .collect();

    Some(ArbOpportunity {
        steps,
        flashloan_amount:   optimal_amount,
        gross_profit_wei:   gross_profit,
        min_net_profit_wei,
        provider,
        bribe_percent:      config.bribe_percent,
        loan_token,
    })
}

// ════════════════════════════════════════════════════════════════════════
//  Closed-Form Analytical Optimal Math (2-hop V2)
// ════════════════════════════════════════════════════════════════════════

fn u512_to_u256(val: alloy::primitives::U512) -> U256 {
    let limbs = val.into_limbs();
    U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]])
}

fn u512_isqrt(mut n: alloy::primitives::U512) -> alloy::primitives::U512 {
    if n == alloy::primitives::U512::ZERO {
        return alloy::primitives::U512::ZERO;
    }
    let mut x = n;
    let mut y = (x + alloy::primitives::U512::from(1)) / alloy::primitives::U512::from(2);
    while y < x {
        x = y;
        y = (n / y + y) / alloy::primitives::U512::from(2);
    }
    x
}

pub fn analytical_optimal_2hop(route: &CandidateRoute, states: &[PoolState]) -> U256 {
    let s0 = match &states[0] { PoolState::V2(s) => s, _ => return U256::ZERO };
    let s1 = match &states[1] { PoolState::V2(s) => s, _ => return U256::ZERO };

    let hop0 = &route.hops[0];
    let hop1 = &route.hops[1];

    let (a1, b1) = if hop0.1 == s0.token0 {
        (U256::from(s0.reserve0), U256::from(s0.reserve1))
    } else {
        (U256::from(s0.reserve1), U256::from(s0.reserve0))
    };

    let (a2, b2) = if hop1.1 == s1.token0 {
        (U256::from(s1.reserve0), U256::from(s1.reserve1))
    } else {
        (U256::from(s1.reserve1), U256::from(s1.reserve0))
    };

    use alloy::primitives::U512;
    let a1_512 = U512::from(a1);
    let b1_512 = U512::from(b1);
    let f1_512 = U512::from(s0.fee_num);
    
    let a2_512 = U512::from(a2);
    let b2_512 = U512::from(b2);
    let f2_512 = U512::from(s1.fee_num);
    
    let ten_k = U512::from(10000u64);

    let num = f1_512 * b1_512 * f2_512 * b2_512;
    let hundred_m = U512::from(100_000_000u64);
    let den0 = a1_512 * a2_512 * hundred_m;
    let den1 = (a2_512 * ten_k * f1_512) + (f2_512 * f1_512 * b1_512);

    if num <= den0 {
        return U256::ZERO;
    }

    let prod = num * den0;
    let sqrt_val = u512_isqrt(prod);

    if sqrt_val <= den0 {
        return U256::ZERO;
    }

    let optimal_512 = (sqrt_val - den0) / den1;
    u512_to_u256(optimal_512)
}

// ════════════════════════════════════════════════════════════════════════
//  Ternary search — fallback
// ════════════════════════════════════════════════════════════════════════

pub fn ternary_search_optimal(
    route:  &CandidateRoute,
    states: &[PoolState],
    mut lo: U256,
    mut hi: U256,
) -> (U256, U256) {
    for _ in 0..64 {
        if hi <= lo { break; }

        let range = hi - lo;
        let m1 = lo + range / U256::from(3);
        let m2 = hi - range / U256::from(3);

        let p1 = simulate_profit(route, states, m1);
        let p2 = simulate_profit(route, states, m2);

        if p1 < p2 {
            lo = m1;
        } else {
            hi = m2;
        }
    }

    let optimal = (lo + hi) / U256::from(2);
    let profit  = simulate_profit(route, states, optimal);
    (optimal, profit)
}

/// Simulate the profit for a given input amount by chaining AMM formulas.
/// Returns 0 if the route is not profitable at this amount.
pub fn simulate_profit(route: &CandidateRoute, states: &[PoolState], amount_in: U256) -> U256 {
    let mut current = amount_in;

    for (i, hop) in route.hops.iter().enumerate() {
        let state = &states[i];
        current = match state {
            PoolState::V2(s) => {
                let (reserve_in, reserve_out) = if hop.1 == s.token0 {
                    (U256::from(s.reserve0), U256::from(s.reserve1))
                } else {
                    (U256::from(s.reserve1), U256::from(s.reserve0))
                };
                get_amount_out_v2(current, reserve_in, reserve_out, s.fee_num)
            }
            PoolState::V3(s) => {
                // Simplified V3 estimate using current sqrt price.
                // For tick-crossing accuracy use REVM; this is a fast screen.
                get_amount_out_v3_approx(current, s, hop.1 < hop.2)
            }
        };

        if current == U256::ZERO {
            return U256::ZERO;
        }
    }

    // Gross profit = final output − initial input
    if current > amount_in {
        current - amount_in
    } else {
        U256::ZERO
    }
}

// ════════════════════════════════════════════════════════════════════════
//  AMM math helpers
// ════════════════════════════════════════════════════════════════════════

/// Exact Uniswap V2 constant-product formula (0.3% fee → 997/1000).
#[inline]
fn get_amount_out_v2(amount_in: U256, reserve_in: U256, reserve_out: U256, fee_num: u32) -> U256 {
    let fee = U256::from(fee_num);
    let amount_in_fee = amount_in.saturating_mul(fee);
    let numerator     = amount_in_fee.saturating_mul(reserve_out);
    let denominator   = reserve_in.saturating_mul(U256::from(10000)).saturating_add(amount_in_fee);
    if denominator.is_zero() {
        return U256::ZERO;
    }
    numerator / denominator
}

/// Approximate V3 output using current sqrt price (no tick simulation).
/// Error is small when amount_in << pool liquidity.
#[inline]
fn get_amount_out_v3_approx(amount_in: U256, state: &crate::types::V3State, zero_for_one: bool) -> U256 {
    // price = sqrtPriceX96^2 / 2^192
    // output ≈ amount_in * price * (1 - fee/1e6)
    let fee_factor = U256::from(1_000_000u64 - state.fee as u64);

    // Avoid overflow by dividing before multiplying
    let sqrt = state.sqrt_price_x96;

    if zero_for_one {
        // sell token0 → get token1
        // amount1_out ≈ amount0_in * sqrt^2 / 2^192 * (1 - fee)
        let price_numerator = sqrt.saturating_mul(sqrt) >> 96;
        let out = amount_in.saturating_mul(price_numerator) >> 96;
        let out_after_fee = out * fee_factor / U256::from(1_000_000u64);
        out_after_fee
    } else {
        // sell token1 → get token0
        // amount0_out ≈ amount1_in * 2^192 / sqrt^2 * (1 - fee)
        if sqrt == U256::ZERO { return U256::ZERO; }
        let price_denominator = sqrt.saturating_mul(sqrt) >> 96;
        if price_denominator == U256::ZERO { return U256::ZERO; }
        let shifted_in = amount_in << 96;
        let out = shifted_in / price_denominator;
        let out_after_fee = out * fee_factor / U256::from(1_000_000u64);
        out_after_fee
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use alloy::primitives::{U256, Address};
    use crate::types::{V2State, PoolState, DexType};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(10000))]
        #[test]
        fn test_analytical_vs_ternary(
            a1 in 1_000_000_000_000_000u128..1_000_000_000_000_000_000_000_000u128, // 0.001 to 1M ETH
            b1 in 1_000_000_000_000_000u128..1_000_000_000_000_000_000_000_000u128,
            a2 in 1_000_000_000_000_000u128..1_000_000_000_000_000_000_000_000u128,
            b2 in 1_000_000_000_000_000u128..1_000_000_000_000_000_000_000_000u128,
            fee1 in 9000u32..10000u32,
            fee2 in 9000u32..10000u32,
        ) {
            let addr = Address::ZERO;
            let s1 = V2State {
                dex_type: DexType::UniswapV2,
                pool: addr,
                token0: addr,
                token1: addr,
                reserve0: a1,
                reserve1: b1,
                fee_num: fee1,
                fee_denom: 10000,
            };
            let s2 = V2State {
                dex_type: DexType::UniswapV2,
                pool: addr,
                token0: addr,
                token1: addr,
                reserve0: a2,
                reserve1: b2,
                fee_num: fee2,
                fee_denom: 10000,
            };

            let states = vec![PoolState::V2(s1), PoolState::V2(s2)];

            let route = CandidateRoute {
                hops: vec![
                    (addr, addr, addr, DexType::UniswapV2, fee1), // hop.1 (tokenIn) = token0 = addr
                    (addr, addr, addr, DexType::UniswapV2, fee2),
                ],
            };
            
            let analytical = analytical_optimal_2hop(&route, &states);
            
            let (mut lo, mut hi) = (U256::ZERO, U256::from(1_000_000_000_000_000_000_000_000u128)); // 1M ETH
            for _ in 0..150 {
                if hi <= lo { break; }
                let range = hi - lo;
                let m1 = lo + range / U256::from(3);
                let m2 = hi - range / U256::from(3);
                let p1 = simulate_profit(&route, &states, m1);
                let p2 = simulate_profit(&route, &states, m2);
                if p1 < p2 { lo = m1; } else { hi = m2; }
            }
            let ternary = (lo + hi) / U256::from(2);

            let profit_ana = simulate_profit(&route, &states, analytical);
            let profit_ter = simulate_profit(&route, &states, ternary);

            if profit_ter == U256::ZERO || profit_ana == U256::ZERO {
                prop_assert_eq!(profit_ana, U256::ZERO);
            } else {
                let diff = if profit_ana > profit_ter { profit_ana - profit_ter } else { profit_ter - profit_ana };
                // Analytical profit must be >= ternary or difference must be tiny
                prop_assert!(profit_ana >= profit_ter || diff <= U256::from(1000), "Analytical: {}, Ternary: {}", profit_ana, profit_ter);
            }
        }
    }
}
