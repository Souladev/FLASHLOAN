//! Solver Router — finds the optimal fill path for a SolverIntent.
//!
//! Optimized routing engine with:
//!   - Real-time gas price oracle (no more hardcoded 1 gwei)
//!   - Multi-pool best-price selection (picks cheapest of all V2/V3/Sushi pools)
//!   - 4 bridge tokens: WETH, USDC, USDT, DAI (not just WETH)
//!   - 3-hop routes: token_in → bridge1 → bridge2 → token_out
//!   - Balancer zero-fee flashloans for two-hop fills (saves 0.05% vs Aave)
//!
//! Capital model:
//!   The UniswapX Reactor delivers `amount_in` of `token_in` to our contract
//!   via the reactorCallback. We swap it for `token_out` on-chain. Any amount
//!   above `min_amount_out` that the user requires is our gross profit.
//!
//! Profitability formula:
//!   gross_spread  = simulated_output - min_amount_out
//!   flashloan_fee = amount_in * fee_bps / 10000  (0% Balancer, 0.05% Aave)
//!   gas_cost      = gas_units * live_gas_price_wei
//!   net_profit    = gross_spread - flashloan_fee - gas_cost

use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use alloy::primitives::{Address, U256, U512};

use crate::{
    config::Config,
    types::{PoolCache, PoolState, SwapStep},
};
use crate::solver::routing::johnsons::{TokenGraph, Edge, PotentialUpdate};
use crate::solver::routing::models::{PoolModel, MarginalPrice};
use crate::solver::routing::water_filler::WaterFillingSolver;
use super::intent_listener::{SolverIntent, AAVE_FLASH_FEE_BPS};
use crate::solver::engine::Strategy;
use crate::solver::{SolverEvent, SolverAction};
use async_trait::async_trait;
use dashmap::DashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ── Constants ──────────────────────────────────────────────────────────────

/// Gas estimate for a single-hop fill (approve + swap + transfer)
const GAS_SINGLE_HOP: u64 = 180_000;

/// Gas estimate for a two-hop fill (two swaps + flashloan overhead)
const GAS_TWO_HOP: u64 = 280_000;

/// Gas estimate for a three-hop fill (three swaps + flashloan overhead)
const GAS_THREE_HOP: u64 = 370_000;

/// Gas estimate for the Reactor.execute() overhead
const GAS_REACTOR_OVERHEAD: u64 = 80_000;

/// Balancer V2 flashloan fee — 0% (completely free)
const BALANCER_FEE_BPS: u128 = 0;

/// Bug #4 fix: Safety margin applied to all simulated swap outputs (in basis points).
///
/// The V3 sqrt-price simulation is a linear approximation that does NOT account for:
///   - Tick crossings (concentrated liquidity depth changes at each tick)
///   - Price impact near tick boundaries
///   - Slippage from multiple hops
///
/// Applying a 10% haircut ensures we ONLY submit fills where even if the real
/// on-chain output is 10% lower than simulated, we can still meet min_amount_out.
/// This prevents the reactorCallback from reverting due to insufficient output.
const SIMULATION_SAFETY_MARGIN_BPS: u128 = 1000; // 10% haircut on simulated outputs


/// Bridge tokens used for multi-hop routing (Ethereum Mainnet)
/// Ordered by liquidity depth — WETH first (deepest), then stablecoins
const BRIDGE_TOKENS_ETH: &[&str] = &[
    "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", // WETH
    "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48", // USDC
    "0xdAC17F958D2ee523a2206206994597C13D831ec7", // USDT
    "0x6B175474E89094C44Da98b954EedeAC495271d0F", // DAI
];

/// Bridge tokens used for multi-hop routing (Base Mainnet)
const BRIDGE_TOKENS_BASE: &[&str] = &[
    "0x4200000000000000000000000000000000000006", // WETH
    "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913", // USDC
    "0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA", // USDbC
];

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

    /// Route to swap the profit to WETH (empty if profit is already WETH)
    pub bribe_route: Vec<SwapStep>,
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
    /// Live gas price shared with arb_searcher — avoids hardcoded 1 gwei
    gas_price:     Arc<AtomicU64>,
    /// Detect chain (true = Ethereum, false = Base/L2)
    is_ethereum:   bool,
}

impl SolverRouter {
    pub fn new(pool_cache: PoolCache, config: Config, gas_price: Arc<AtomicU64>) -> Self {
        // Detect chain from RPC URL — affects which bridge tokens we try
        let is_ethereum = !config.base_rpc_ws_url.is_some();
        Self { pool_cache, config, gas_price, is_ethereum }
    }

    /// Find the most profitable way to fill this intent.
    ///
    /// Tries routes in order of profitability:
    ///   1. Direct single-hop (cheapest gas)
    ///   2. Two-hop via any bridge token (WETH, USDC, USDT, DAI)
    ///   3. Three-hop via two bridge tokens (widest coverage)
    fn q128_to_f64(val: U256) -> f64 {
    let limbs = val.into_limbs();
    let mut f = 0.0;
    f += limbs[0] as f64 * 2.9387358770557188e-39;
    f += limbs[1] as f64 * 5.421010862427522e-20;
    f += limbs[2] as f64;
    f += limbs[3] as f64 * 1.8446744073709552e19;
    f
}

    pub async fn find_best_fill(
        &self, 
        intent: &SolverIntent,
        action_sender: Option<tokio::sync::broadcast::Sender<SolverAction>>
    ) -> FillDecision {
        let gas_price_wei: u128 = self.gas_price.load(Ordering::Relaxed) as u128;
        let gas_price_wei = gas_price_wei.max(100_000_000).min(500_000_000_000);

        let weth: Address = if self.is_ethereum {
            BRIDGE_TOKENS_ETH[0].parse().unwrap()
        } else {
            BRIDGE_TOKENS_BASE[0].parse().unwrap()
        };

        let mut token_in = intent.token_in;
        let mut token_out = intent.token_out;
        if token_in.is_zero() { token_in = weth; }
        if token_out.is_zero() { token_out = weth; }

        let mut graph = TokenGraph::new();
        let mut all_models = std::collections::HashMap::new();

        for entry in self.pool_cache.iter() {
            let state = entry.value();
            let pool_model: PoolModel = state.clone().into();
            let pool_addr = state.address();
            all_models.insert(pool_addr, pool_model.clone());

            let (t0, t1) = (state.token0(), state.token1());

            let spot_0_to_1 = pool_model.spot_price(t0, t1);
            if !spot_0_to_1.is_zero() {
                let rate = Self::q128_to_f64(spot_0_to_1);
                if rate > 0.0 {
                    graph.add_edge(t0, Edge {
                        source: t0,
                        target: t1,
                        pool: pool_addr,
                        base_weight: -rate.ln(),
                    });
                }
            }

            let spot_1_to_0 = pool_model.spot_price(t1, t0);
            if !spot_1_to_0.is_zero() {
                let rate = Self::q128_to_f64(spot_1_to_0);
                if rate > 0.0 {
                    graph.add_edge(t1, Edge {
                        source: t1,
                        target: t0,
                        pool: pool_addr,
                        base_weight: -rate.ln(),
                    });
                }
            }
        }

        let mut retries = 0;
        let max_retries = 1000;
        let mut converged = false;

        while retries < max_retries {
            match graph.recompute_potentials() {
                PotentialUpdate::Updated => {
                    converged = true;
                    break;
                }
                PotentialUpdate::ArbitrageCycle { edges, log_profit } => {
                    tracing::info!("ArbitrageCycle detected: profit_log={}, len={}", log_profit, edges.len());
                    
                    if let Some(ref sender) = action_sender {
                        let mut hops = Vec::new();
                        for e in &edges {
                            if let Some(entry) = self.pool_cache.get(&e.pool) {
                                let state = entry.value();
                                let (dex_type, fee) = match state {
                                    crate::types::PoolState::V2(s) => (s.dex_type, s.fee_num),
                                    crate::types::PoolState::V3(s) => (crate::types::DexType::UniswapV3, s.fee),
                                };
                                hops.push((e.pool, e.source, e.target, dex_type, fee));
                            }
                        }
                        if hops.len() == edges.len() {
                            let route = crate::arb_searcher::CandidateRoute { hops };
                            let current_gas = self.gas_price.load(std::sync::atomic::Ordering::Relaxed) as u128;
                            if let Some(opp) = crate::arb_searcher::evaluate_route(&route, &self.pool_cache, &self.config, current_gas) {
                                tracing::info!(
                                    profit_wei = %opp.min_net_profit_wei,
                                    "Engine III pure arbitrage verified. Emitting Execution Action."
                                );
                                let _ = sender.send(crate::solver::SolverAction::ExecuteArbitrage(opp));
                            }
                        }
                    }

                    // Find min edge
                    if let Some(min_edge) = edges.iter().min_by(|a, b| a.base_weight.partial_cmp(&b.base_weight).unwrap()) {
                        graph.remove_pool(min_edge.pool);
                    }
                    retries += 1;
                }
            }
        }

        if !converged {
            tracing::warn!("Bellman-Ford failed to converge after {} retries. Aborting routing.", max_retries);
            return FillDecision::Unprofitable;
        }

        let path = graph.find_best_route(token_in, token_out);
        if path.is_empty() {
            return FillDecision::Unprofitable;
        }

        let mut current_token = token_in;
        let mut current_amount = intent.amount_in;
        let mut fill_route = Vec::new();

        let mut hop_index = 0;
        for edge in &path {
            let next_token = edge.target;
            let parallel = graph.parallel_edges(current_token, next_token);
            let mut pools_for_hop = Vec::new();
            for p_edge in parallel {
                if let Some(model) = all_models.get(&p_edge.pool) {
                    pools_for_hop.push((p_edge.pool, model.clone()));
                }
            }

            let mut filler = WaterFillingSolver::new(pools_for_hop.clone());
            let splits = match filler.solve(current_amount, current_token, next_token) {
                Ok(s) => s,
                Err(_) => {
                    tracing::debug!("WaterFillingSolver failed for {} -> {}", current_token, next_token);
                    return FillDecision::Unprofitable;
                }
            };

            let mut next_amount = U256::ZERO;
            
            let mut active_splits: Vec<_> = splits.into_iter().filter(|(_, a)| !a.is_zero()).collect();
            let num_splits = active_splits.len();
            
            for (i, (pool_addr, amt)) in active_splits.into_iter().enumerate() {
                let model = &all_models[&pool_addr];
                let out = model.simulate_exact_out(amt, current_token, next_token);
                
                if out.is_zero() {
                    tracing::debug!("Depth limit hit for pool {}", pool_addr);
                    return FillDecision::Unprofitable;
                }
                next_amount += out;

                if let Some(state_entry) = self.pool_cache.get(&pool_addr) {
                    let mut step = self.pool_to_swap_step(&state_entry.value(), current_token, next_token);
                    if i == num_splits - 1 && hop_index > 0 {
                        step.amount_in = U256::ZERO;
                    } else {
                        step.amount_in = amt;
                    }
                    fill_route.push(step);
                }
            }
            current_token = next_token;
            current_amount = next_amount;
            hop_index += 1;
        }

        let final_out = current_amount;

        let gas_cost = u128::from(path.len() as u64 * 100_000 + 150_000) * gas_price_wei;

        let required_retention_wei = U256::from(gas_cost)
            .saturating_add(U256::from(self.config.solver_min_profit_wei));
            
        let required_retention = match self.wei_to_token_out(required_retention_wei, intent.token_out) {
            Some(amt) => amt,
            None      => return FillDecision::Unprofitable,
        };

        // Slippage margin: 200 bps on final output to ensure we don't revert due to minor state drift
        let slippage = final_out * U256::from(200) / U256::from(10000);
        let conservative_out = final_out.saturating_sub(slippage);

        if conservative_out <= required_retention {
            return FillDecision::Unprofitable;
        }
        
        let target_max_out = conservative_out - required_retention;

        let mut bribe_route = vec![];
        if intent.token_out != weth {
            if let Some(p) = self.find_best_pool(intent.token_out, weth, target_max_out) {
                bribe_route.push(self.pool_to_swap_step(&p, intent.token_out, weth));
            }
        }

        let make_bid = move |offered: U256, simulated: U256| -> SolverBid {
            let gross = simulated.saturating_sub(offered);
            let gross_wei = self.token_out_to_wei(gross, intent.token_out).unwrap_or(U256::ZERO);
            let net_wei = gross_wei.try_into().unwrap_or(u128::MAX).saturating_sub(gas_cost);
            SolverBid {
                intent:           intent.clone(),
                fill_route:       fill_route.clone(),
                offered_amount:   offered + U256::from(1),
                expected_profit:  net_wei,
                needs_flashloan:  false,
                flashloan_token:  Address::ZERO,
                flashloan_amount: U256::ZERO,
                bribe_route:      bribe_route.clone(),
            }
        };

        self.dutch_fill_decision(intent, target_max_out, conservative_out, make_bid)
    }

    // ── Internal helpers ────────────────────────────────────────────────────

    /// Shared Dutch auction fill decision logic.
    ///
    /// Given a `target_max_out` (what we can offer), determines whether to
    /// fill immediately, wait, or give up.
    fn dutch_fill_decision<F>(
        &self,
        intent:         &SolverIntent,
        target_max_out: U256,
        simulated_out:  U256,
        make_bid:       F,
    ) -> FillDecision
    where
        F: Fn(U256, U256) -> SolverBid,
    {
        if target_max_out >= intent.start_amount {
            return FillDecision::ExecuteNow(make_bid(intent.current_min_amount_out, simulated_out));
        }
        if target_max_out < intent.end_amount {
            return FillDecision::Unprofitable;
        }

        let start    = intent.start_amount;
        let end      = intent.end_amount;
        let duration = intent.decay_end_time.saturating_sub(intent.decay_start_time);
        let decayed  = start - target_max_out;
        let total    = start - end;
        let elapsed  = (decayed * U256::from(duration) / total)
            .try_into().unwrap_or(duration);
        let target_time = intent.decay_start_time + elapsed;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_secs();

        let exact_min_out = if now >= intent.decay_end_time {
            intent.end_amount
        } else if now <= intent.decay_start_time {
            intent.start_amount
        } else {
            let dur = intent.decay_end_time - intent.decay_start_time;
            let el  = now - intent.decay_start_time;
            let delta = intent.start_amount - intent.end_amount;
            intent.start_amount - (delta * U256::from(el) / U256::from(dur))
        };

        if now >= target_time {
            FillDecision::ExecuteNow(make_bid(exact_min_out, simulated_out))
        } else {
            FillDecision::WaitUntil { target_time, estimated_profit: self.config.solver_min_profit_wei }
        }
    }

    /// Convert a WEI amount into token_out units using the best available pool.
    fn wei_to_token_out(&self, wei_amount: U256, token_out: Address) -> Option<U256> {
        let weth: Address = if self.is_ethereum {
            BRIDGE_TOKENS_ETH[0].parse().unwrap()
        } else {
            BRIDGE_TOKENS_BASE[0].parse().unwrap()
        };

        if token_out == weth { 
            return Some(wei_amount); 
        }

        if let Some(p) = self.find_best_pool(weth, token_out, wei_amount) {
            if let Some(out) = self.simulate_swap_output(&p, weth, wei_amount) {
                return Some(out);
            }
        }
        
        None
    }

    /// Convert token_out units into WEI using the best available pool.
    fn token_out_to_wei(&self, token_amount: U256, token_out: Address) -> Option<U256> {
        let weth: Address = if self.is_ethereum {
            BRIDGE_TOKENS_ETH[0].parse().unwrap()
        } else {
            BRIDGE_TOKENS_BASE[0].parse().unwrap()
        };

        if token_out == weth { 
            return Some(token_amount); 
        }

        if let Some(p) = self.find_best_pool(token_out, weth, token_amount) {
            if let Some(out) = self.simulate_swap_output(&p, token_out, token_amount) {
                return Some(out);
            }
        }
        
        None
    }

    /// Find the pool giving the BEST simulated output for `amount_in` across ALL
    /// matching pools for this token pair (V2, V3-500, V3-3000, V3-10000, Sushi).
    fn find_best_pool(&self, token_a: Address, token_b: Address, amount_in: U256) -> Option<PoolState> {
        let mut best: Option<(PoolState, U256)> = None;
        for entry in self.pool_cache.iter() {
            let state = entry.value();
            let (t0, t1) = match state {
                PoolState::V2(s) => (s.token0, s.token1),
                PoolState::V3(s) => (s.token0, s.token1),
            };
            if (t0 == token_a && t1 == token_b) || (t0 == token_b && t1 == token_a) {
                if let Some(out) = self.simulate_swap_output(state, token_a, amount_in) {
                    if out > U256::ZERO {
                        match &best {
                            None => best = Some((state.clone(), out)),
                            Some((_, best_out)) if out > *best_out => best = Some((state.clone(), out)),
                            _ => {}
                        }
                    }
                }
            }
        }
        best.map(|(s, _)| s)
    }

    /// Simulate the output of swapping `amount_in` of `token_in` through `pool`.
    ///
    /// # Bug #4 Fix: Accurate simulation with safety margin
    ///
    /// V2 pools use exact constant-product math (100% accurate, no change needed).
    ///
    /// V3 pools: The sqrt-price formula is a *single-tick* approximation that
    /// ignores the concentrated liquidity structure (tick crossings). For large
    /// swaps, the real output can be 10-40% lower than the naive estimate.
    ///
    /// Fix: Apply a SIMULATION_SAFETY_MARGIN_BPS (10%) haircut to all V3 outputs
    /// so that our profitability threshold always has a real margin of safety.
    /// We only fill if `simulated_out * 0.9 > min_amount_out + gas_cost`.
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

                // V2: exact constant-product getAmountOut — no haircut needed
                // getAmountOut: (amountIn * fee_num * reserveOut)
                //               / (reserveIn * fee_denom + amountIn * fee_num)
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
                if v3.liquidity == 0 {
                    return None;
                }

                let fee_bps    = v3.fee as u64;
                let fee_factor = 1_000_000u64 - fee_bps;
                let sqrt_price = v3.sqrt_price_x96;

                let zero_for_one = token_in == v3.token0;
                let raw_out = if zero_for_one {
                    let amount_in_512  = U512::from(amount_in);
                    let sqrt_price_512 = U512::from(sqrt_price);
                    let out_512: U512  = (amount_in_512 * sqrt_price_512 * sqrt_price_512) >> 192;
                    let limbs = out_512.into_limbs();
                    let out_u256 = U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]);
                    out_u256 * U256::from(fee_factor) / U256::from(1_000_000u64)
                } else {
                    if sqrt_price.is_zero() {
                        return None;
                    }
                    let amount_in_512  = U512::from(amount_in);
                    let sqrt_price_512 = U512::from(sqrt_price);
                    let price_denom_512 = sqrt_price_512 * sqrt_price_512;
                    if price_denom_512.is_zero() {
                        return None;
                    }
                    let out_512: U512 = (amount_in_512 << 192) / price_denom_512;
                    let limbs = out_512.into_limbs();
                    let out_u256 = U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]);
                    out_u256 * U256::from(fee_factor) / U256::from(1_000_000u64)
                };

                if raw_out.is_zero() { return None; }

                // Bug #4 fix: Apply safety haircut for V3's tick-approximation error.
                // Only fill if we can afford a SIMULATION_SAFETY_MARGIN_BPS miss.
                let haircut = raw_out * U256::from(SIMULATION_SAFETY_MARGIN_BPS) / U256::from(10_000u128);
                let conservative_out = raw_out.saturating_sub(haircut);

                if conservative_out.is_zero() { None } else { Some(conservative_out) }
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
                amount_in: U256::ZERO,
            },
            PoolState::V3(v3) => SwapStep {
                pool:     v3.pool,
                token_in,
                token_out,
                dex_type: 1u8, // UniswapV3
                fee:      v3.fee,
                amount_in: U256::ZERO,
            },
        }
    }
}
// ── Strategy Implementation ────────────────────────────────────────────────

pub struct IntentStrategy {
    pub router: SolverRouter,
    action_sender: Option<tokio::sync::broadcast::Sender<SolverAction>>,
}

impl IntentStrategy {
    pub fn new(router: SolverRouter) -> Self {
        Self { router, action_sender: None }
    }
}

#[async_trait]
impl Strategy<SolverEvent, SolverAction> for IntentStrategy {
    fn set_action_sender(&mut self, sender: tokio::sync::broadcast::Sender<SolverAction>) {
        self.action_sender = Some(sender);
    }

    async fn process_event(&mut self, event: SolverEvent) -> Vec<SolverAction> {
        let SolverEvent::NewIntent(intent) = event;

        let decision = self.router.find_best_fill(&intent, self.action_sender.clone()).await;

        match decision {
            FillDecision::Unprofitable => {
                vec![]
            }
            FillDecision::ExecuteNow(bid) => {
                vec![SolverAction::SubmitFill(bid)]
            }
            FillDecision::WaitUntil { target_time, estimated_profit } => {
                if let Some(sender) = self.action_sender.clone() {
                    let intent_clone = intent.clone();
                    let router_clone = self.router.clone();
                    
                    tracing::info!(
                        order_id = %intent.order_id,
                        target_time,
                        estimated_profit,
                        "Dutch Auction Optimizer: scheduling delayed evaluation"
                    );

                    tokio::spawn(async move {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                            
                        if target_time > now {
                            tokio::time::sleep(std::time::Duration::from_secs(target_time - now)).await;
                        }

                        // Re-evaluate
                        if let FillDecision::ExecuteNow(bid) = router_clone.find_best_fill(&intent_clone, Some(sender.clone())).await {
                            tracing::info!(
                                order_id = %intent_clone.order_id,
                                profit   = bid.expected_profit,
                                "Dutch Auction Optimizer: target time reached, sending action"
                            );
                            let _ = sender.send(SolverAction::SubmitFill(bid));
                        }
                    });
                }
                vec![]
            }
        }
    }
}
