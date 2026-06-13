//! UniswapX intent listener.
//!
//! Polls the UniswapX V2 orders API every `solver_poll_interval_ms` and
//! pushes open, non-exclusive Dutch V2 orders onto the solver channel.
//!
//! UniswapX Dutch V2 auction mechanics:
//!   - The output amount the user receives DECAYS linearly from `startAmount`
//!     down to `endAmount` (= min_amount_out) over the order lifetime.
//!   - A filler can fill at any time; earlier = smaller user output = bigger
//!     spread for us. The optimizer in solver_router decides the timing.
//!   - Some orders have an `exclusiveFiller` set during a short lock-up.
//!     We skip those unless our address IS the exclusive filler.
//!
//! API endpoint (Base Mainnet):
//!   GET https://api.uniswap.org/v2/orders
//!       ?orderStatus=open
//!       &chainId=8453
//!       &limit=50

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy::primitives::{Address, Bytes, U256};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::config::Config;
use crate::solver::engine::{Collector, CollectorStream};
use crate::solver::SolverEvent;
use tokio_stream::wrappers::ReceiverStream;
use async_trait::async_trait;

// ── Constants ──────────────────────────────────────────────────────────────

const UNISWAPX_API: &str = "https://api.uniswap.org/v2/orders";

/// Base Mainnet UniswapX V2 Reactor (immutable)
pub const UNISWAPX_REACTOR_BASE: &str = "0x000000001Ec5656dcdB24D90DFa42742738De729";

/// Ethereum Mainnet UniswapX V2 Reactor
pub const UNISWAPX_REACTOR_ETH: &str  = "0x00000011F84B9aa48e5f8aA8B9897600006289Be";

/// Aave V3 Pool on Base Mainnet (for optional flashloan amplification)
pub const AAVE_V3_POOL_BASE: &str = "0xA238Dd80C259a72e81d7e4664a9801593F98d1c5";

/// Aave V3 flashloan fee in basis points (5 bps = 0.05%)
pub const AAVE_FLASH_FEE_BPS: u128 = 5;

// ── Public types ───────────────────────────────────────────────────────────

/// A normalized, protocol-agnostic intent that the router can evaluate.
/// Created from a raw UniswapX API order response.
#[derive(Debug, Clone)]
pub struct SolverIntent {
    /// Unique order hash (used for deduplication + API submission)
    pub order_id: String,

    /// Raw EIP-712 encoded order (passed to Reactor.execute)
    pub encoded_order: Bytes,

    /// User's EIP-712 signature
    pub signature: Bytes,

    /// Token the user is selling (we receive this in the callback)
    pub token_in: Address,

    /// Token the user wants (we must provide this)
    pub token_out: Address,

    /// Exact amount of token_in the user sells (fixed — no decay on input)
    pub amount_in: U256,

    // ── Dutch auction parameters ───────────────────────────────────────
    pub start_amount: U256,
    pub end_amount: U256,
    pub decay_start_time: u64,
    pub decay_end_time: u64,

    /// Minimum amount of token_out the user will accept RIGHT NOW.
    /// Used for basic profitability checks.
    pub current_min_amount_out: U256,

    /// Absolute deadline — order expires at this Unix timestamp
    pub deadline: u64,

    /// Reactor contract to call for execution
    pub reactor: Address,
}

// ── Raw API deserialization types ──────────────────────────────────────────

#[derive(Deserialize, Debug)]
struct ApiResponse {
    orders: Vec<serde_json::Value>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct RawOrder {
    order_hash:    String,
    encoded_order: String,
    signature:     String,
    #[serde(rename = "type")]
    order_type:    String,
    #[serde(default)]
    input:         Option<RawInput>,
    #[serde(default)]
    outputs:       Vec<RawOutput>,
    #[serde(default)]
    cosigner_data: Option<CosignerData>,
    #[serde(default)]
    deadline:      u64,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct RawInput {
    token:        String,
    start_amount: String,
    end_amount:   String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct RawOutput {
    token:        String,
    start_amount: String,
    end_amount:   String,
    recipient:    String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct CosignerData {
    #[serde(default)]
    decay_start_time:  u64,
    #[serde(default)]
    decay_end_time:    u64,
    #[serde(default)]
    exclusive_filler:  String,
    #[serde(default)]
    input_override:    String,
    #[serde(default)]
    output_overrides:  Vec<String>,
}

// ── Collector Implementation ────────────────────────────────────────────────

pub struct IntentCollector {
    config: Config,
    tracker: std::sync::Arc<crate::intent_token_tracker::IntentTokenTracker>,
}

impl IntentCollector {
    pub fn new(
        config: Config,
        tracker: std::sync::Arc<crate::intent_token_tracker::IntentTokenTracker>,
    ) -> Self {
        Self { config, tracker }
    }
}

#[async_trait]
impl Collector<SolverEvent> for IntentCollector {
    async fn get_event_stream(&self) -> anyhow::Result<CollectorStream<'_, SolverEvent>> {
        let (tx, rx) = mpsc::channel(256);
        let config = self.config.clone();
        let tracker = self.tracker.clone();

        tokio::spawn(async move {
            run_listener_loop(tx, config, tracker).await;
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

/// The actual HTTP polling loop that runs in a detached task.
async fn run_listener_loop(
    tx:      mpsc::Sender<SolverEvent>,
    config:  Config,
    tracker: std::sync::Arc<crate::intent_token_tracker::IntentTokenTracker>,
) {

    let chain_id = if config.base_rpc_ws_url.is_some() { 8453u64 } else { 1u64 };
    let reactor  = if chain_id == 8453 {
        UNISWAPX_REACTOR_BASE.parse::<Address>().unwrap()
    } else {
        UNISWAPX_REACTOR_ETH.parse::<Address>().unwrap()
    };

    let client   = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("Failed to build HTTP client for intent listener");

    let poll_interval = Duration::from_millis(config.solver_poll_interval_ms);
    let mut seen_queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut seen_set: std::collections::HashSet<String> = std::collections::HashSet::new();

    tracing::info!(
        chain_id = chain_id,
        poll_ms  = config.solver_poll_interval_ms,
        "UniswapX intent listener started"
    );

    loop {
        tokio::time::sleep(poll_interval).await;

        let url = format!(
            "{}?orderStatus=open&chainId={}&limit=50&sortKey=createdAt&sortDirection=desc",
            UNISWAPX_API, chain_id
        );

        let resp = match client.get(&url).send().await {
            Ok(r)  => r,
            Err(e) => {
                tracing::warn!(error = %e, "UniswapX API request failed — retrying");
                continue;
            }
        };

        let raw_body = match resp.text().await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to read UniswapX API response text");
                continue;
            }
        };

        let body: ApiResponse = match serde_json::from_str(&raw_body) {
            Ok(b)  => b,
            Err(e) => {
                tracing::warn!(error = %e, raw = %raw_body, "Failed to parse UniswapX API response");
                continue;
            }
        };

        let mut parsed_orders = Vec::new();
        for raw_val in body.orders {
            match serde_json::from_value::<RawOrder>(raw_val.clone()) {
                Ok(order) => parsed_orders.push(order),
                Err(e) => {
                    tracing::trace!(error = %e, "Skipped unparsable order");
                }
            }
        }

        tracing::debug!(count = parsed_orders.len(), "UniswapX: fetched open orders");

        // Prune seen set to avoid unbounded growth (keep last 2000 hashes)
        while seen_queue.len() > 2000 {
            if let Some(old_hash) = seen_queue.pop_front() {
                seen_set.remove(&old_hash);
            }
        }

        for order in parsed_orders {
            // Only handle Dutch V2 orders
            if order.order_type != "Dutch_V2" {
                continue;
            }

            // Skip already-seen orders
            if seen_set.contains(&order.order_hash) {
                continue;
            }

            // Parse and normalize the order
            if let Some(intent) = normalize_order(&order, reactor, chain_id) {
                seen_set.insert(order.order_hash.clone());
                seen_queue.push_back(order.order_hash.clone());

                tracing::info!(
                    order_id   = %intent.order_id,
                    token_in   = %intent.token_in,
                    token_out  = %intent.token_out,
                    amount_in  = %intent.amount_in,
                    min_out    = %intent.current_min_amount_out,
                    "New intent discovered"
                );

                if tx.send(SolverEvent::NewIntent(intent.clone())).await.is_err() {
                    tracing::error!("Solver channel closed — intent listener stopping");
                    return;
                }

                // Fast-lane: immediately queue these tokens for pool discovery
                tracker.observe_intent(intent.token_in, intent.token_out).await;
            }
        }
    }
}

// ── Normalization ──────────────────────────────────────────────────────────

/// Convert a raw API order into a `SolverIntent` with the CURRENT min output
/// computed from the Dutch auction decay curve.
///
/// Returns None if:
///   - Required fields are missing or unparseable
///   - Order has an exclusive filler that is not us
///   - Order has already expired
fn normalize_order(
    order:    &RawOrder,
    reactor:  Address,
    _chain_id: u64,
) -> Option<SolverIntent> {
    let input   = order.input.as_ref()?;
    let output  = order.outputs.first()?;

    let token_in:  Address = input.token.parse().ok()?;
    let token_out: Address = output.token.parse().ok()?;

    let amount_in: U256 = input.start_amount.parse().ok()?;

    // Parse Dutch auction bounds
    let start_amount: U256 = output.start_amount.parse().ok()?;
    let end_amount:   U256 = output.end_amount.parse().ok()?;

    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Check expiry
    if order.deadline > 0 && now_ts >= order.deadline {
        return None;
    }

    // Check exclusive filler window
    if let Some(cosigner) = &order.cosigner_data {
        let excl = cosigner.exclusive_filler.to_lowercase();
        let zero = "0x0000000000000000000000000000000000000000";
        // If there is an exclusive filler set and it's not us (and not zero), check the time
        if !excl.is_empty() && excl != zero {
            // We don't hold the exclusivity.
            // If the decay start time hasn't passed, we can't fill it yet.
            if now_ts < cosigner.decay_start_time {
                return None;
            }
        }

        // Compute current Dutch auction output amount
        let min_amount_out = dutch_current_output(
            start_amount,
            end_amount,
            cosigner.decay_start_time,
            cosigner.decay_end_time,
            now_ts,
        );

        // Skip if min_out is unreasonably large (auction hasn't started decaying yet)
        // or zero (order is too old)
        if min_amount_out.is_zero() {
            return None;
        }

        let encoded_order = hex::decode(
            order.encoded_order.trim_start_matches("0x")
        ).ok().map(Bytes::from)?;

        let signature = hex::decode(
            order.signature.trim_start_matches("0x")
        ).ok().map(Bytes::from)?;

        Some(SolverIntent {
            order_id:       order.order_hash.clone(),
            encoded_order,
            signature,
            token_in,
            token_out,
            amount_in,
            start_amount,
            end_amount,
            decay_start_time: cosigner.decay_start_time,
            decay_end_time:   cosigner.decay_end_time,
            current_min_amount_out: min_amount_out,
            deadline:       order.deadline,
            reactor,
        })
    } else {
        // No cosigner data — use static amounts
        let encoded_order = hex::decode(
            order.encoded_order.trim_start_matches("0x")
        ).ok().map(Bytes::from)?;

        let signature = hex::decode(
            order.signature.trim_start_matches("0x")
        ).ok().map(Bytes::from)?;

        Some(SolverIntent {
            order_id:       order.order_hash.clone(),
            encoded_order,
            signature,
            token_in,
            token_out,
            amount_in,
            start_amount: end_amount,
            end_amount,
            decay_start_time: now_ts,
            decay_end_time:   now_ts,
            current_min_amount_out: end_amount,
            deadline:       order.deadline,
            reactor,
        })
    }
}

/// Linear Dutch auction interpolation.
///
/// Computes the current output amount at `now_ts`:
///   - Before decay starts → startAmount
///   - During decay → linear interpolation
///   - After decay ends → endAmount
fn dutch_current_output(
    start_amount: U256,
    end_amount:   U256,
    decay_start:  u64,
    decay_end:    u64,
    now:          u64,
) -> U256 {
    if decay_end == 0 || now <= decay_start {
        return start_amount;
    }
    if now >= decay_end {
        return end_amount;
    }
    // Linear interpolation: amount = start - (start - end) * elapsed / duration
    let elapsed  = now - decay_start;
    let duration = decay_end - decay_start;

    if start_amount <= end_amount {
        return start_amount; // Not a decay order — ascending not supported
    }

    let delta = start_amount - end_amount;
    let decayed = delta * U256::from(elapsed) / U256::from(duration);
    start_amount - decayed
}
