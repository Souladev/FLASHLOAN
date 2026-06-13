//! Solver-specific metrics (separate from the arb/sandwich BotMetrics).
//!
//! Tracked per 60-second window and logged alongside the main bot stats.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::time::{interval, Duration};

#[derive(Debug, Default)]
pub struct SolverMetrics {
    /// Total intents received from the API
    pub intents_seen:    AtomicU64,
    /// Intents we computed a profitable route for
    pub fillable:        AtomicU64,
    /// Fills successfully submitted on-chain
    pub fills_submitted: AtomicU64,
    /// Fills confirmed included in a block
    pub fills_included:  AtomicU64,
    /// Gross spread captured (in wei, saturating)
    pub gross_profit_wei: AtomicU64,
    /// Gas + flashloan fees paid (in wei)
    pub total_costs_wei: AtomicU64,
}

impl SolverMetrics {
    pub fn inc_seen(&self)      { self.intents_seen.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_fillable(&self)  { self.fillable.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_submitted(&self) { self.fills_submitted.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_included(&self)  { self.fills_included.fetch_add(1, Ordering::Relaxed); }

    pub fn add_profit(&self, wei: u64) {
        self.gross_profit_wei.fetch_add(wei, Ordering::Relaxed);
    }
    pub fn add_cost(&self, wei: u64) {
        self.total_costs_wei.fetch_add(wei, Ordering::Relaxed);
    }
}

/// Spawn a background task that logs solver stats every 60 seconds.
pub fn spawn_reporter(metrics: Arc<SolverMetrics>) {
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(60));
        ticker.tick().await; // skip first tick (fires immediately)

        loop {
            ticker.tick().await;

            let seen      = metrics.intents_seen.swap(0, Ordering::Relaxed);
            let fillable  = metrics.fillable.swap(0, Ordering::Relaxed);
            let submitted = metrics.fills_submitted.swap(0, Ordering::Relaxed);
            let included  = metrics.fills_included.swap(0, Ordering::Relaxed);
            let profit    = metrics.gross_profit_wei.swap(0, Ordering::Relaxed);
            let costs     = metrics.total_costs_wei.swap(0, Ordering::Relaxed);
            let net       = profit.saturating_sub(costs);

            let fill_rate = if seen > 0 {
                format!("{:.1}%", fillable as f64 / seen as f64 * 100.0)
            } else {
                "0.0%".to_string()
            };

            tracing::info!(
                intents_seen  = seen,
                fillable      = fillable,
                fill_rate     = fill_rate,
                submitted     = submitted,
                included      = included,
                gross_wei     = profit,
                costs_wei     = costs,
                net_wei       = net,
                "🔮 Solver stats (last 60s)"
            );
        }
    });
}
