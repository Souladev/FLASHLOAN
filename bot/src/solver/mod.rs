//! Engine III — Intent-Based Solver
//!
//! Competes in UniswapX off-chain Dutch auctions by finding the optimal
//! fill route for user intents, capturing the spread between what the user
//! accepts and what the market actually offers.
//!
//! Architecture:
//!   intent_listener  — polls UniswapX API for open orders every 500ms
//!   solver_router    — finds optimal fill path using existing pool graph
//!   solver_executor  — submits winning fills via the UniswapX Reactor
//!
//! Capital model:
//!   The UniswapX Reactor transfers the user's input token to our contract
//!   in the `reactorCallback`. We swap it on-chain and return the output.
//!   Aave V3 flashloans (0.05% fee) are used for amplified multi-hop fills.
//!
//! Isolation guarantee:
//!   This engine shares only Arc<PoolCache> and Arc<BundleSubmitter> with
//!   Engine I and Engine II. It has its own channel, its own metrics, and
//!   its own tokio task. A panic here does not affect the other engines.

pub mod intent_listener;
pub mod solver_router;
pub mod solver_executor;
pub mod solver_metrics;
pub mod routing;
pub mod engine;

#[derive(Debug, Clone)]
pub enum SolverEvent {
    NewIntent(SolverIntent),
}

#[derive(Debug, Clone)]
pub enum SolverAction {
    SubmitFill(solver_router::SolverBid),
    ExecuteArbitrage(crate::types::ArbOpportunity),
}

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use dashmap::DashSet;
use tokio::sync::mpsc;
use anyhow::Result;

use alloy::{
    providers::Provider,
    pubsub::PubSubFrontend,
};

use crate::{
    bundle_submitter::BundleSubmitter,
    config::Config,
    metrics::{BotMetrics, TransactionRecord, append_transaction},
    types::PoolCache,
};

pub use intent_listener::SolverIntent;


/// Start the solver engine.
///
/// Called once from `main.rs` inside an `if config.solver_enabled` guard.
/// Spawns two tasks:
///   1. `intent_listener::run` — polls the UniswapX API
///   2. The routing + execution loop below
pub async fn run<P>(
    intent_tracker:  Arc<crate::intent_token_tracker::IntentTokenTracker>,
    pool_cache:      PoolCache,
    provider:        Arc<P>,
    submitter:       Arc<BundleSubmitter>,
    config:          Config,
    _metrics:         Arc<BotMetrics>,
    gas_price:       Arc<std::sync::atomic::AtomicU64>,
) -> Result<()>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    tracing::info!("🔮 Intent Solver engine — routing loop started (Artemis Architecture)");

    // 1. Create Router & Executor
    let router   = solver_router::SolverRouter::new(pool_cache, config.clone(), gas_price);
    let executor = solver_executor::SolverExecutor::new(
        provider.clone(),
        submitter,
        config.clone(),
    );

    // 2. Initialize Artemis Traits
    let strategy = solver_router::IntentStrategy::new(router);
    let collector = Box::new(intent_listener::IntentCollector::new(
        config.clone(),
        intent_tracker,
    ));

    let mut engine = engine::Engine::new();
    engine.add_collector(collector);
    engine.add_strategy(Box::new(strategy));
    engine.add_executor(Box::new(executor));

    let mut set = engine.run().await?;
    
    // Wait for engine to exit
    while let Some(res) = set.join_next().await {
        if let Err(e) = res {
            tracing::error!("Engine task panicked: {}", e);
        }
    }

    tracing::error!("Solver intent channel closed — engine stopped");
    Ok(())
}

/// Monitors a solver transaction receipt and updates metrics when confirmed.
///
/// # Strategy (Bug #3 fix)
///
/// The bundle window is `maxBlockNumber = current_block + 5` ≈ 60 seconds.
/// After that window, the bundle is expired and the tx WILL NEVER be included.
/// There is no point polling for more than ~90 seconds.
///
/// Poll schedule:
///   - Attempts 1-18: every 3 seconds (covers the 54s bundle window + margin)
///   - Attempts 19-36: every 5 seconds (confirmation buffer)
///   - After 36 attempts (~3 min): give up and log a warning
///
/// If the tx is never found, it means the bundle was not included by any builder.
/// This is normal when competition is high or the profit was too low to beat the
/// block builder's alternative bundle selection.
fn spawn_receipt_watcher<P>(
    provider: Arc<P>,
    metrics: Arc<BotMetrics>,
    tx_hash: alloy::primitives::TxHash,
    expected_profit: i64,
)
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    tokio::spawn(async move {
        tracing::info!(hash = %tx_hash, "Spawned receipt watcher for solver tx");

        // Phase 1: fast polling — covers the 5-block bundle window (~60s)
        for attempt in 1..=18u32 {
            tokio::time::sleep(Duration::from_secs(3)).await;

            match provider.get_transaction_receipt(tx_hash).await {
                Ok(Some(receipt)) => {
                    if receipt.status() {
                        tracing::info!(
                            hash   = %tx_hash,
                            profit = expected_profit,
                            block  = receipt.block_number.unwrap_or(0),
                            "🎉 Solver fill CONFIRMED on-chain — updating metrics"
                        );
                        metrics.inc_fills_included();
                        metrics.add_intent_profit(expected_profit);
                    } else {
                        // Tx was mined but reverted — decode revert if possible
                        tracing::warn!(
                            hash  = %tx_hash,
                            block = receipt.block_number.unwrap_or(0),
                            "❌ Solver tx REVERTED on-chain — 0 gas spent but fill failed"
                        );
                    }
                    return;
                }
                Ok(None) => {
                    tracing::debug!(hash = %tx_hash, attempt, "Pending (fast-poll phase)");
                }
                Err(e) => {
                    tracing::debug!(hash = %tx_hash, error = %e, attempt, "RPC error querying receipt");
                }
            }
        }

        // Phase 2: slow polling — confirmation buffer after bundle window
        for attempt in 19..=36u32 {
            tokio::time::sleep(Duration::from_secs(5)).await;

            match provider.get_transaction_receipt(tx_hash).await {
                Ok(Some(receipt)) => {
                    if receipt.status() {
                        tracing::info!(
                            hash   = %tx_hash,
                            profit = expected_profit,
                            block  = receipt.block_number.unwrap_or(0),
                            "🎉 Solver fill CONFIRMED (slow-poll phase) — updating metrics"
                        );
                        metrics.inc_fills_included();
                        metrics.add_intent_profit(expected_profit);
                    } else {
                        tracing::warn!(
                            hash  = %tx_hash,
                            "❌ Solver tx REVERTED (slow-poll phase)"
                        );
                    }
                    return;
                }
                Ok(None) => {
                    tracing::debug!(hash = %tx_hash, attempt, "Pending (slow-poll phase)");
                }
                Err(e) => {
                    tracing::debug!(hash = %tx_hash, error = %e, attempt, "RPC error in slow-poll phase");
                }
            }
        }

        // Bundle window is long past — tx was NOT included by any builder.
        // This is NOT an error in tx signing/submission; it means:
        //   (a) Our bribe was outbid by competing solvers, OR
        //   (b) No builder included our bundle in their block.
        // The order has likely been filled by another solver or expired.
        tracing::warn!(
            hash = %tx_hash,
            "⏱️ Bundle inclusion window expired — tx not mined. \
            This usually means the bribe was too low or another solver won the fill."
        );
    });
}
