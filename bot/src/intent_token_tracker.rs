//! Intent Token Tracker — Engine 0 / Pool Intelligence Layer
//!
//! Learns from real UniswapX intents which tokens are actively being traded.
//! Any `token_in` or `token_out` seen in a live intent is immediately added
//! to a priority fast-lane set. These tokens bypass the DexScreener volume
//! gate and are immediately queued for pool crawling, ensuring we never miss
//! a pair that real users are actually trading on UniswapX.
//!
//! This closes the feedback loop between Engine III (Intent Solver) and
//! Engine 0 (Pool Intelligence) — the more intents we see, the smarter
//! our routing graph becomes.

use alloy::primitives::Address;
use dashmap::DashSet;
use std::sync::Arc;
use tokio::sync::mpsc;

// ════════════════════════════════════════════════════════════════════════
//  Intent Token Tracker
// ════════════════════════════════════════════════════════════════════════

/// Shared set of tokens seen in live UniswapX intents.
/// These are given priority in the pool crawler's work queue.
#[derive(Clone)]
pub struct IntentTokenTracker {
    /// All token addresses ever seen in a real UniswapX intent.
    seen: Arc<DashSet<Address>>,
    /// Channel for notifying the crawler of newly-seen tokens.
    notify_tx: mpsc::Sender<Vec<Address>>,
}

impl IntentTokenTracker {
    pub fn new(notify_tx: mpsc::Sender<Vec<Address>>) -> Self {
        Self {
            seen:      Arc::new(DashSet::new()),
            notify_tx,
        }
    }

    /// Called by the intent listener for every incoming order.
    /// Extracts `token_in` and `token_out`, adds them to the fast-lane
    /// set, and notifies the crawler if they are new.
    pub async fn observe_intent(&self, token_in: Address, token_out: Address) {
        let mut new_tokens = Vec::new();

        if self.seen.insert(token_in) {
            new_tokens.push(token_in);
            tracing::debug!(
                token = %token_in,
                "IntentTokenTracker: new token_in seen in UniswapX intent — queued for crawl"
            );
        }

        // token_out = Address::ZERO means "ETH" (native) — skip
        if !token_out.is_zero() && self.seen.insert(token_out) {
            new_tokens.push(token_out);
            tracing::debug!(
                token = %token_out,
                "IntentTokenTracker: new token_out seen in UniswapX intent — queued for crawl"
            );
        }

        if !new_tokens.is_empty() {
            // Best-effort notify — if the channel is full, skip (crawler will
            // still pick it up on the next regular scoring refresh).
            let _ = self.notify_tx.try_send(new_tokens);
        }
    }

    /// Snapshot of all tokens seen so far.
    pub fn all_seen(&self) -> Vec<Address> {
        self.seen.iter().map(|r| *r).collect()
    }

    /// Total count of unique tokens seen.
    pub fn seen_count(&self) -> usize {
        self.seen.len()
    }
}
