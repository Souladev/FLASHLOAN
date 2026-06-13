//! CloudWatch metrics reporter.
//!
//! Pushes custom metrics to the `FlashloanArbBot` namespace every 60 seconds.
//! Requires the EC2 instance role to have `cloudwatch:PutMetricData` permission.
//!
//! Metrics tracked:
//!   OpportunitiesFound   — raw arb signals from Bellman-Ford
//!   SimulationsPassed    — opportunities that survived eth_call
//!   BundlesSubmitted     — bundles sent to builders
//!   TxIncluded           — bundles actually included in a block
//!   NetProfitWei         — cumulative net profit (wei)
//!   GasSpentWei          — cumulative gas spent on included txs
//!   BundleInclusionRate  — TxIncluded / BundlesSubmitted (%)

use anyhow::Result;
use aws_sdk_cloudwatch::{
    types::{MetricDatum, StandardUnit},
    Client,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    sync::atomic::{AtomicI64, AtomicU64, Ordering},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time;

// ════════════════════════════════════════════════════════════════════════
//  Shared counters (updated lock-free from multiple tasks)
// ════════════════════════════════════════════════════════════════════════

#[derive(Default)]
pub struct BotMetrics {
    pub opportunities_found: AtomicU64,
    pub simulations_passed:  AtomicU64,
    pub bundles_submitted:   AtomicU64,
    pub tx_included:         AtomicU64,
    pub net_profit_wei:      AtomicI64,   // signed: could be negative during tuning
    pub gas_spent_wei:       AtomicU64,

    // ── Intent Solver (Engine III) dedicated counters ──────────────────
    pub intents_seen:        AtomicU64,
    pub intents_fillable:    AtomicU64,
    pub fills_sent:          AtomicU64,
    pub fills_included:      AtomicU64,
    pub intent_profit_wei:   AtomicI64,

    // ── Sandwich MEV (Engine II) dedicated counters ──────────────────
    pub sand_opportunities:  AtomicU64,
    pub sand_simulations:    AtomicU64,
    pub sand_bundles:        AtomicU64,
    pub sand_included:       AtomicU64,
    pub sand_profit_wei:     AtomicI64,
}

#[derive(Serialize, Deserialize, Default)]
struct BotMetricsSnapshot {
    opportunities_found: u64,
    simulations_passed:  u64,
    bundles_submitted:   u64,
    tx_included:         u64,
    net_profit_wei:      i64,
    gas_spent_wei:       u64,
    intents_seen:        u64,
    intents_fillable:    u64,
    fills_sent:          u64,
    fills_included:      u64,
    intent_profit_wei:   i64,
    sand_opportunities:  u64,
    sand_simulations:    u64,
    sand_bundles:        u64,
    sand_included:       u64,
    sand_profit_wei:     i64,
}

impl BotMetrics {
    pub fn load_from_disk() -> Self {
        let snapshot = fs::read_to_string("metrics.json")
            .ok()
            .and_then(|s| serde_json::from_str::<BotMetricsSnapshot>(&s).ok())
            .unwrap_or_default();

        Self {
            opportunities_found: AtomicU64::new(snapshot.opportunities_found),
            simulations_passed:  AtomicU64::new(snapshot.simulations_passed),
            bundles_submitted:   AtomicU64::new(snapshot.bundles_submitted),
            tx_included:         AtomicU64::new(snapshot.tx_included),
            net_profit_wei:      AtomicI64::new(snapshot.net_profit_wei),
            gas_spent_wei:       AtomicU64::new(snapshot.gas_spent_wei),
            intents_seen:        AtomicU64::new(snapshot.intents_seen),
            intents_fillable:    AtomicU64::new(snapshot.intents_fillable),
            fills_sent:          AtomicU64::new(snapshot.fills_sent),
            fills_included:      AtomicU64::new(snapshot.fills_included),
            intent_profit_wei:   AtomicI64::new(snapshot.intent_profit_wei),
            sand_opportunities:  AtomicU64::new(snapshot.sand_opportunities),
            sand_simulations:    AtomicU64::new(snapshot.sand_simulations),
            sand_bundles:        AtomicU64::new(snapshot.sand_bundles),
            sand_included:       AtomicU64::new(snapshot.sand_included),
            sand_profit_wei:     AtomicI64::new(snapshot.sand_profit_wei),
        }
    }

    pub fn save_to_disk(&self) {
        let snapshot = BotMetricsSnapshot {
            opportunities_found: self.opportunities_found.load(Ordering::Relaxed),
            simulations_passed:  self.simulations_passed.load(Ordering::Relaxed),
            bundles_submitted:   self.bundles_submitted.load(Ordering::Relaxed),
            tx_included:         self.tx_included.load(Ordering::Relaxed),
            net_profit_wei:      self.net_profit_wei.load(Ordering::Relaxed),
            gas_spent_wei:       self.gas_spent_wei.load(Ordering::Relaxed),
            intents_seen:        self.intents_seen.load(Ordering::Relaxed),
            intents_fillable:    self.intents_fillable.load(Ordering::Relaxed),
            fills_sent:          self.fills_sent.load(Ordering::Relaxed),
            fills_included:      self.fills_included.load(Ordering::Relaxed),
            intent_profit_wei:   self.intent_profit_wei.load(Ordering::Relaxed),
            sand_opportunities:  self.sand_opportunities.load(Ordering::Relaxed),
            sand_simulations:    self.sand_simulations.load(Ordering::Relaxed),
            sand_bundles:        self.sand_bundles.load(Ordering::Relaxed),
            sand_included:       self.sand_included.load(Ordering::Relaxed),
            sand_profit_wei:     self.sand_profit_wei.load(Ordering::Relaxed),
        };
        if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
            let _ = fs::write("metrics.json", json);
        }
    }
    pub fn inc_opportunities(&self)  { self.opportunities_found.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_simulations(&self)    { self.simulations_passed.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_bundles(&self)        { self.bundles_submitted.fetch_add(1, Ordering::Relaxed); }
    /// Increment when a bundle lands on-chain (tracked by transaction receipt poller).
    #[allow(dead_code)]
    pub fn inc_included(&self)       { self.tx_included.fetch_add(1, Ordering::Relaxed); }


    pub fn add_profit(&self, wei: i64) {
        self.net_profit_wei.fetch_add(wei, Ordering::Relaxed);
    }
    /// Track gas spent on included transactions (updated by receipt poller).
    #[allow(dead_code)]
    pub fn add_gas(&self, wei: u64) {
        self.gas_spent_wei.fetch_add(wei, Ordering::Relaxed);
    }

    // ── Intent Solver counters ──────────────────────────────────────────
    pub fn inc_intents_seen(&self)     { self.intents_seen.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_intents_fillable(&self) { self.intents_fillable.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_fills_sent(&self)       { self.fills_sent.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_fills_included(&self)   { self.fills_included.fetch_add(1, Ordering::Relaxed); }
    pub fn add_intent_profit(&self, wei: i64) {
        self.intent_profit_wei.fetch_add(wei, Ordering::Relaxed);
    }

    // ── Sandwich MEV counters ──────────────────────────────────────────
    pub fn inc_sand_opportunities(&self) { self.sand_opportunities.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_sand_simulations(&self)   { self.sand_simulations.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_sand_bundles(&self)       { self.sand_bundles.fetch_add(1, Ordering::Relaxed); }
    pub fn inc_sand_included(&self)      { self.sand_included.fetch_add(1, Ordering::Relaxed); }
    pub fn add_sand_profit(&self, wei: i64) {
        self.sand_profit_wei.fetch_add(wei, Ordering::Relaxed);
    }
}

// ════════════════════════════════════════════════════════════════════════
//  Persistent Transaction Log
// ════════════════════════════════════════════════════════════════════════

const TX_LOG_FILE: &str = "transactions.json";
const MAX_TX_RECORDS: usize = 10_000;

/// One recorded transaction event — written to transactions.json for every
/// fill attempt (SHADOW or LIVE), sandwich, or arb bundle.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TransactionRecord {
    /// Unix timestamp (seconds)
    pub timestamp:    u64,
    /// Human-readable UTC time string
    pub datetime:     String,
    /// Engine: "ARB", "SANDWICH", "INTENT"
    pub engine:       String,
    /// Mode: "SHADOW" or "LIVE"
    pub mode:         String,
    /// Token pair e.g. "USDC→WETH"
    pub pair:         String,
    /// Profit in wei (as string to preserve precision)
    pub profit_wei:   String,
    /// Profit in ETH (float for display)
    pub profit_eth:   f64,
    /// UniswapX order hash (for INTENT) or tx hash (for ARB/SANDWICH)
    pub order_hash:   String,
    /// On-chain tx hash if submitted (empty if SHADOW)
    pub tx_hash:      String,
    /// Number of hops / pools in route
    pub hops:         u32,
    /// Final status: "SHADOW_FILL", "SUBMITTED", "INCLUDED", "REVERTED"
    pub status:       String,
    /// Raw log line for full traceability
    pub raw_log:      String,
}

impl TransactionRecord {
    pub fn new_intent_shadow(order_hash: &str, token_in: &str, token_out: &str, profit_wei: i64, hops: u32, raw_log: &str) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let ts = now.as_secs();
        let profit_eth = profit_wei as f64 / 1e18;
        Self {
            timestamp:  ts,
            datetime:   chrono_ts(ts),
            engine:     "INTENT".to_string(),
            mode:       "SHADOW".to_string(),
            pair:       format!("{}→{}", token_in, token_out),
            profit_wei: profit_wei.to_string(),
            profit_eth,
            order_hash: order_hash.to_string(),
            tx_hash:    String::new(),
            hops,
            status:     "SHADOW_FILL".to_string(),
            raw_log:    raw_log.to_string(),
        }
    }

    pub fn new_intent_live(order_hash: &str, tx_hash: &str, token_in: &str, token_out: &str, profit_wei: i64, hops: u32, raw_log: &str) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let ts = now.as_secs();
        let profit_eth = profit_wei as f64 / 1e18;
        Self {
            timestamp:  ts,
            datetime:   chrono_ts(ts),
            engine:     "INTENT".to_string(),
            mode:       "LIVE".to_string(),
            pair:       format!("{}→{}", token_in, token_out),
            profit_wei: profit_wei.to_string(),
            profit_eth,
            order_hash: order_hash.to_string(),
            tx_hash:    tx_hash.to_string(),
            hops,
            status:     "SUBMITTED".to_string(),
            raw_log:    raw_log.to_string(),
        }
    }

    pub fn new_arb(pair: &str, profit_wei: i64, hops: u32, raw_log: &str) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let ts = now.as_secs();
        let profit_eth = profit_wei as f64 / 1e18;
        Self {
            timestamp:  ts,
            datetime:   chrono_ts(ts),
            engine:     "ARB".to_string(),
            mode:       "SHADOW".to_string(),
            pair:       pair.to_string(),
            profit_wei: profit_wei.to_string(),
            profit_eth,
            order_hash: String::new(),
            tx_hash:    String::new(),
            hops,
            status:     "BROADCAST".to_string(),
            raw_log:    raw_log.to_string(),
        }
    }
}

fn chrono_ts(unix_secs: u64) -> String {
    // Build a simple UTC string without pulling in `chrono` crate
    use std::time::{Duration as StdDuration, UNIX_EPOCH};
    let dt = UNIX_EPOCH + StdDuration::from_secs(unix_secs);
    // Format as approximate UTC — good enough for logs
    let total = unix_secs;
    let secs  = total % 60;
    let mins  = (total / 60) % 60;
    let hrs   = (total / 3600) % 24;
    let days  = total / 86400;
    // Very rough date calc (no timezone, just UTC offset from epoch)
    format!("Day {} {:02}:{:02}:{:02} UTC", days, hrs, mins, secs)
}

/// Append a new transaction record to transactions.json.
/// Keeps the file capped at MAX_TX_RECORDS entries (oldest trimmed).
pub fn append_transaction(record: TransactionRecord) {
    let mut records: Vec<TransactionRecord> = fs::read_to_string(TX_LOG_FILE)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    records.push(record);

    // Trim to max size (keep newest)
    if records.len() > MAX_TX_RECORDS {
        let drain_count = records.len() - MAX_TX_RECORDS;
        records.drain(0..drain_count);
    }

    if let Ok(json) = serde_json::to_string_pretty(&records) {
        let _ = fs::write(TX_LOG_FILE, json);
    }
}

/// Load transactions.json raw bytes for API serving.
pub fn load_transactions() -> Result<String, std::io::Error> {
    match fs::read_to_string(TX_LOG_FILE) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("[]".to_string()),
        Err(e) => Err(e),
    }
}

// ════════════════════════════════════════════════════════════════════════
//  Reporter loop
// ════════════════════════════════════════════════════════════════════════

/// Spawn a background task that flushes metrics to CloudWatch every 60s.
pub fn spawn_reporter(metrics: Arc<BotMetrics>, region: String) {
    tokio::spawn(async move {
        if let Err(e) = reporter_loop(metrics, &region).await {
            tracing::error!("Metrics reporter crashed: {e}");
        }
    });
}

async fn reporter_loop(metrics: Arc<BotMetrics>, region: &str) -> Result<()> {
    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_sdk_cloudwatch::config::Region::new(region.to_owned()))
        .load()
        .await;

    let client = Client::new(&sdk_config);
    let mut interval = time::interval(Duration::from_secs(60));

    loop {
        interval.tick().await;

        let opps     = metrics.opportunities_found.load(Ordering::Relaxed) as f64;
        let sims     = metrics.simulations_passed.load(Ordering::Relaxed) as f64;
        let bundles  = metrics.bundles_submitted.load(Ordering::Relaxed) as f64;
        let included = metrics.tx_included.load(Ordering::Relaxed) as f64;
        let profit   = metrics.net_profit_wei.load(Ordering::Relaxed) as f64;
        let gas      = metrics.gas_spent_wei.load(Ordering::Relaxed) as f64;

        let inclusion_rate = if bundles > 0.0 {
            (included / bundles) * 100.0
        } else {
            0.0
        };

        let data = vec![
            datum("OpportunitiesFound",   opps,           StandardUnit::Count),
            datum("SimulationsPassed",    sims,           StandardUnit::Count),
            datum("BundlesSubmitted",     bundles,        StandardUnit::Count),
            datum("TxIncluded",           included,       StandardUnit::Count),
            datum("NetProfitWei",         profit,         StandardUnit::None),
            datum("GasSpentWei",          gas,            StandardUnit::None),
            datum("BundleInclusionRate",  inclusion_rate, StandardUnit::Percent),
        ];

        match client
            .put_metric_data()
            .namespace("FlashloanArbBot")
            .set_metric_data(Some(data))
            .send()
            .await
        {
            Ok(_)  => tracing::debug!("CloudWatch metrics pushed"),
            Err(e) => tracing::warn!("CloudWatch push failed: {e}"),
        }

        // Log a human-readable summary to stdout as well
        tracing::info!(
            opps, sims, bundles, included,
            profit_wei = profit as i64,
            gas_spent_wei = gas as u64,
            inclusion_pct = format!("{:.1}%", inclusion_rate),
            "── Bot stats (last 60s window) ──"
        );

        // Save persistent metrics back to disk
        metrics.save_to_disk();
    }
}

fn datum(name: &str, value: f64, unit: StandardUnit) -> MetricDatum {
    MetricDatum::builder()
        .metric_name(name)
        .value(value)
        .unit(unit)
        .build()
}
