//! Toxic token classifier.
//!
//! Problem (from OSINT / PET.sol analysis):
//!   Tokens like `PET.sol` implement a hidden sell fee via a `sellTopUp` variable
//!   that is applied inside `_transfer()`. Our `sandwich_math.rs` quadratic formula
//!   assumes a standard constant-product AMM and is therefore WRONG for these tokens
//!   — the backrun will receive fewer tokens than expected and may net-lose money.
//!
//! Solution:
//!   Before allowing a token to enter the sandwich pipeline, probe it with a local
//!   revm simulation: execute `token.transfer(pair, amount)` and check how many
//!   tokens the pair *actually* received. The delta vs the sent amount is the
//!   effective transfer tax. Results are cached for 1 hour (TTL) so the hot path
//!   (per-block mempool scanning) has zero overhead.
//!
//! Classification:
//!   Clean      — deviation ≤ tax_threshold_bps. Safe to sandwich.
//!   TaxToken(n)— sell-side fee of n bps. Sandwich only if adjusted profit > min.
//!   Honeypot   — transfer always reverts or returns 0. Never sandwich.

use alloy::{
    primitives::{Address, U256},
    providers::Provider,
    pubsub::PubSubFrontend,
    sol,
};
use anyhow::Result;
use dashmap::DashMap;
use revm::{
    primitives::{ExecutionResult, TransactTo},
    Evm,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};



// ── TTL ─────────────────────────────────────────────────────────────────────
const TOKEN_CACHE_TTL: Duration = Duration::from_secs(3600);

// ── Solidity bindings ────────────────────────────────────────────────────────
sol! {
    #[sol(rpc)]
    interface IUniswapV2Pair {
        function getReserves() external view returns (
            uint112 reserve0,
            uint112 reserve1,
            uint32  blockTimestampLast
        );
        function token0() external view returns (address);
    }
}

// ════════════════════════════════════════════════════════════════════════════
//  Public result type
// ════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenClass {
    /// Actual output matches theoretical — safe to sandwich.
    Clean,
    /// Sell-side fee detected. Value = effective fee in basis points.
    /// Sandwich only if (gross_profit × (10_000 - fee_bps) / 10_000) > min_profit.
    TaxToken(u32),
    /// Transfer always reverts or returns 0 — never sandwich.
    Honeypot,
}

// ════════════════════════════════════════════════════════════════════════════
//  Classifier
// ════════════════════════════════════════════════════════════════════════════

struct CacheEntry {
    class:     TokenClass,
    cached_at: Instant,
}

pub struct TokenClassifier {
    cache:             Arc<DashMap<Address, CacheEntry>>,
    tax_threshold_bps: u32,
}

impl TokenClassifier {
    pub fn new(tax_threshold_bps: u32) -> Arc<Self> {
        Arc::new(Self {
            cache:             Arc::new(DashMap::new()),
            tax_threshold_bps,
        })
    }

    /// Fast path: return cached result if still valid, else `None`.
    pub fn get(&self, token: Address) -> Option<TokenClass> {
        self.cache.get(&token).and_then(|e| {
            if e.cached_at.elapsed() < TOKEN_CACHE_TTL {
                Some(e.class.clone())
            } else {
                None
            }
        })
    }

    /// Slow path (background task): run probe, cache, and return result.
    /// `provider` is used only if revm needs to load unknown bytecode / storage.
    pub async fn classify_and_cache<P>(
        self: &Arc<Self>,
        token:    Address,
        weth:     Address,
        pair:     Address,
        provider: Arc<P>,
    ) -> TokenClass
    where
        P: Provider<PubSubFrontend> + Send + Sync + 'static,
    {
        // If already cached, skip the probe.
        if let Some(c) = self.get(token) {
            return c;
        }

        let class = self
            .run_probe(token, weth, pair, provider)
            .await
            .unwrap_or(TokenClass::Clean); // default to Clean on any probe error

        tracing::info!(%token, ?class, "Token classified");

        self.cache.insert(token, CacheEntry { class: class.clone(), cached_at: Instant::now() });
        class
    }

    // ── Core probe logic ────────────────────────────────────────────────────

    async fn run_probe<P>(
        &self,
        token:    Address,
        weth:     Address,
        pair:     Address,
        provider: Arc<P>,
    ) -> Result<TokenClass>
    where
        P: Provider<PubSubFrontend> + Send + Sync + 'static,
    {
        // ── Step 1: fetch reserves via eth_call (read-only, cheap) ───────────
        let pair_iface = IUniswapV2Pair::new(pair, provider.clone());
        let reserves   = pair_iface.getReserves().call().await?;
        let token0     = pair_iface.token0().call().await?._0;

        let (reserve_weth, reserve_token): (u128, u128) = if token0 == weth {
            (reserves.reserve0.saturating_to::<u128>(), reserves.reserve1.saturating_to::<u128>())
        } else {
            (reserves.reserve1.saturating_to::<u128>(), reserves.reserve0.saturating_to::<u128>())
        };

        if reserve_weth == 0 || reserve_token == 0 {
            return Ok(TokenClass::Clean); // empty pool — assume clean
        }

        // ── Step 2: compute expected token output from a tiny buy (pure math) ─
        // We use 0.001 WETH as the probe amount. Small enough not to move price.
        let probe_weth_in: u128 = 1_000_000_000_000_000; // 0.001 ETH
        let expected_token_out = amm_out(probe_weth_in, reserve_weth, reserve_token);
        if expected_token_out == 0 {
            return Ok(TokenClass::Clean);
        }

        // ── Step 3: simulate token.transfer(pair, expected_token_out) via revm ─
        // We set caller = pair (the pair DOES hold tokens), then measure what
        // the pair's balance of `token` changes to. A tax reduces the received
        // amount relative to what was sent.
        let actual_received =
            simulate_transfer_into_pair(token, pair, expected_token_out, provider).await?;

        if actual_received == 0 {
            return Ok(TokenClass::Honeypot);
        }

        // ── Step 4: compute deviation in bps ────────────────────────────────
        let deviation_bps: u32 = if expected_token_out > actual_received {
            let diff = expected_token_out - actual_received;
            ((diff * 10_000) / expected_token_out) as u32
        } else {
            0
        };

        if deviation_bps > self.tax_threshold_bps {
            Ok(TokenClass::TaxToken(deviation_bps))
        } else {
            Ok(TokenClass::Clean)
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════
//  revm-based transfer simulation
// ════════════════════════════════════════════════════════════════════════════

/// Simulates `token.transfer(pair, amount)` with `from = pair` using a local
/// revm instance (backed by `CachedRevmDb`). Returns the actual number of
/// tokens that arrived at `pair` (i.e., balance change).
///
/// If the tx reverts → returns 0 (Honeypot indicator).
async fn simulate_transfer_into_pair<P>(
    token:    Address,
    pair:     Address,
    amount:   u128,
    provider: Arc<P>,
) -> Result<u128>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    use crate::revm_db::CachedRevmDb;

    // Build calldata for: balanceOf(address) → 0x70a08231
    let balance_calldata = {
        let mut v = vec![0x70u8, 0xa0, 0x82, 0x31];
        v.extend_from_slice(&[0u8; 12]);
        v.extend_from_slice(pair.as_slice());
        v
    };

    // Build calldata for: transfer(address,uint256) → 0xa9059cbb
    let transfer_calldata = {
        let mut v = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        v.extend_from_slice(&[0u8; 12]);
        v.extend_from_slice(pair.as_slice());
        let amount_bytes = U256::from(amount).to_be_bytes::<32>();
        v.extend_from_slice(&amount_bytes);
        v
    };

    // Build a shared CachedRevmDb backed by the RPC provider
    let db = CachedRevmDb::new(provider);

    tokio::task::block_in_place(|| {
        // ── Get balance BEFORE transfer ──────────────────────────────────────
        let balance_before = {
            let mut evm = Evm::builder()
                .with_db(db.clone_for_read())
                .modify_tx_env(|tx| {
                    tx.caller          = pair.into();
                    tx.transact_to     = TransactTo::Call(token.into());
                    tx.data            = balance_calldata.clone().into();
                    tx.value           = revm::primitives::U256::ZERO;
                })
                .build();
            match evm.transact() {
                Ok(r) => extract_u128_return(&r.result),
                Err(_) => return Err(anyhow::anyhow!("balanceOf before failed")),
            }
        };

        // ── Execute transfer ─────────────────────────────────────────────────
        {
            let mut evm = Evm::builder()
                .with_db(db.clone_for_commit())
                .modify_tx_env(|tx| {
                    tx.caller      = pair.into();
                    tx.transact_to = TransactTo::Call(token.into());
                    tx.data        = transfer_calldata.clone().into();
                    tx.value       = revm::primitives::U256::ZERO;
                })
                .build();
            let result = evm.transact_commit().map_err(|e| anyhow::anyhow!("transfer sim: {e:?}"))?;
            match &result {
                ExecutionResult::Success { .. } => {}
                ExecutionResult::Revert { .. } | ExecutionResult::Halt { .. } => {
                    return Ok(0); // Honeypot: transfer reverts
                }
            }
        }

        // ── Get balance AFTER transfer ───────────────────────────────────────
        let balance_after = {
            let mut evm = Evm::builder()
                .with_db(db.clone_for_read())
                .modify_tx_env(|tx| {
                    tx.caller      = pair.into();
                    tx.transact_to = TransactTo::Call(token.into());
                    tx.data        = balance_calldata.clone().into();
                    tx.value       = revm::primitives::U256::ZERO;
                })
                .build();
            match evm.transact() {
                Ok(r) => extract_u128_return(&r.result),
                Err(_) => return Err(anyhow::anyhow!("balanceOf after failed")),
            }
        };

        Ok(balance_after.saturating_sub(balance_before))
    })
}

/// Extracts the first 32-byte return value from a successful revm execution
/// as a `u128` (saturating from U256).
fn extract_u128_return(result: &ExecutionResult) -> u128 {
    if let ExecutionResult::Success { output, .. } = result {
        let bytes = output.data();
        if bytes.len() >= 32 {
            let val = U256::from_be_slice(&bytes[..32]);
            return val.saturating_to::<u128>();
        }
    }
    0
}

// ════════════════════════════════════════════════════════════════════════════
//  AMM constant-product helper (fee = 0.3%)
// ════════════════════════════════════════════════════════════════════════════

/// Standard Uniswap V2 AMM output (30 bps fee) — no transfer tax.
#[inline]
pub fn amm_out(amount_in: u128, reserve_in: u128, reserve_out: u128) -> u128 {
    let amount_in_fee = amount_in.saturating_mul(997);
    let numerator     = amount_in_fee.saturating_mul(reserve_out);
    let denominator   = reserve_in.saturating_mul(1000).saturating_add(amount_in_fee);
    if denominator == 0 { 0 } else { numerator / denominator }
}

// ════════════════════════════════════════════════════════════════════════════
//  Adjusted frontrun math for TaxToken
// ════════════════════════════════════════════════════════════════════════════

/// Scale down the expected backrun output by the token's known sell fee.
/// Used in `sandwich_math.rs` to adjust `calc_gross_profit_v2` for tax tokens.
#[inline]
pub fn apply_sell_tax(raw_output: u128, sell_fee_bps: u32) -> u128 {
    if sell_fee_bps == 0 { return raw_output; }
    raw_output.saturating_mul(10_000 - sell_fee_bps as u128) / 10_000
}
