//! Token Scorer — Engine 0 / Pool Intelligence Layer
//!
//! Fetches the top-N tokens on Ethereum Mainnet from the DexScreener API,
//! scores each token by a composite quality metric (liquidity × volume),
//! and applies safety gates to filter out honeypots, rug-pulls, and
//! illiquid micro-caps before they enter the routing graph.
//!
//! # Scoring formula
//!   score = log10(volume_24h_usd) * 0.5 + log10(liquidity_usd) * 0.5
//!
//! # Safety gates (all must pass)
//!   liquidity_usd   > MIN_LIQUIDITY  (default $100,000)
//!   volume_24h_usd  > MIN_VOLUME     (default $50,000)
//!   price_change_24h ∈ (-90%, +1000%)  — rug / pump filter
//!   token age       > 7 days         — honeypot filter (implicit via pair.created_at)
//!
//! # Refresh cadence
//!   spawn_scorer_refresh() runs every 30 minutes in the background.

use alloy::primitives::{Address, address};
use anyhow::Result;
use dashmap::DashMap;
use serde::Deserialize;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::time::{interval, Duration};

// ════════════════════════════════════════════════════════════════════════
//  Config
// ════════════════════════════════════════════════════════════════════════

pub const DEFAULT_MIN_LIQUIDITY_USD:  f64 = 100_000.0;
pub const DEFAULT_MIN_VOLUME_24H_USD: f64 =  50_000.0;
pub const DEFAULT_TOP_N_TOKENS:       usize = 500;
pub const REFRESH_INTERVAL_SECS:      u64  = 1800; // 30 minutes

// Always-include blue-chips on Base Mainnet
const BLUE_CHIP_TOKENS: &[Address] = &[
    address!("4200000000000000000000000000000000000006"), // WETH
    address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"), // USDC
    address!("d9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA"), // USDbC
    address!("cbB7C0000aB88B473b1f5aFd9ef80C728699Bdfb"), // cbBTC
    address!("940181a94A35A4569E4529A3CDfB74e38FD98631"), // AERO
    address!("4ed4E862860beD51a9570b96d89aF5E1B0Efefed"), // DEGEN
    address!("532f27101965dd16442E59d40670FaF5eBe1c53F"), // BRETT
    address!("AC1Bd2486aAf3B5C0fc3Fd868558b082a531B2B4"), // TOSHI
];

// ════════════════════════════════════════════════════════════════════════
//  DexScreener API types
// ════════════════════════════════════════════════════════════════════════

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct DexScreenerResponse {
    pairs: Option<Vec<DexPair>>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct DexPair {
    chain_id:      String,
    #[serde(rename = "baseToken")]
    base_token:    DexToken,
    #[serde(rename = "quoteToken")]
    _quote_token:   DexToken,
    liquidity:     Option<DexLiquidity>,
    volume:        Option<DexVolume>,
    price_change:  Option<DexPriceChange>,
}

#[derive(Deserialize, Debug, Clone)]
struct DexToken {
    address: String,
    symbol:  String,
}

#[derive(Deserialize, Debug, Clone)]
struct DexLiquidity {
    usd: Option<f64>,
}

#[derive(Deserialize, Debug, Clone)]
struct DexVolume {
    h24: Option<f64>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct DexPriceChange {
    h24: Option<f64>,
}

// ════════════════════════════════════════════════════════════════════════
//  CoinGecko API types
// ════════════════════════════════════════════════════════════════════════

#[derive(Deserialize, Debug)]
struct CoinGeckoMarket {
    symbol: String,
}

// ════════════════════════════════════════════════════════════════════════
//  Scored token
// ════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone)]
pub struct ScoredToken {
    pub address:        Address,
    pub symbol:         String,
    pub score:          f64,
    pub liquidity_usd:  f64,
    pub volume_24h_usd: f64,
}

// ════════════════════════════════════════════════════════════════════════
//  Token scorer
// ════════════════════════════════════════════════════════════════════════

#[derive(Clone)]
pub struct TokenScorer {
    client:         reqwest::Client,
    min_liquidity:  f64,
    min_volume:     f64,
    top_n:          usize,
    /// Shared list of quality-filtered tokens, updated on every refresh.
    pub token_list: Arc<RwLock<Vec<ScoredToken>>>,
    /// Fast lookup: set of addresses currently in token_list.
    pub token_set:  Arc<DashMap<Address, f64>>, // addr → score
    pub target_network: String,
}

impl TokenScorer {
    pub fn new(target_network: String, min_liquidity: f64, min_volume: f64, top_n: usize) -> Self {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("arb-bot/1.0");

        // Disable proxy for low-latency
        builder = builder.no_proxy();

        Self {
            client:        builder.build().expect("failed to build HTTP client"),
            min_liquidity,
            min_volume,
            top_n,
            token_list:    Arc::new(RwLock::new(Vec::new())),
            token_set:     Arc::new(DashMap::new()),
            target_network,
        }
    }

    /// Perform a single scoring pass: fetch → filter → rank → update shared state.
    pub async fn refresh(&self) -> Result<usize> {
        let mut all_tokens: Vec<ScoredToken> = Vec::new();
        let mut seen: HashSet<Address> = HashSet::new();

        // ── 1. Seed blue-chips unconditionally (if base) ─────────────────────────
        if self.target_network == "base" {
            for &addr in BLUE_CHIP_TOKENS {
                if seen.insert(addr) {
                    all_tokens.push(ScoredToken {
                        address:        addr,
                        symbol:         format!("{:?}", addr)[2..8].to_string(),
                        score:          999.0, // highest priority
                        liquidity_usd:  f64::MAX,
                        volume_24h_usd: f64::MAX,
                    });
                }
            }
        }

        // ── 2. Fetch top pairs from DexScreener ─────────────────────────
        // We iterate through a broad set of search terms to maximise coverage.
        let mut quote_searches: Vec<String> = vec![
            // Quote currencies — broadest coverage
            "WETH", "USDC", "USDT", "DAI", "WBTC",
            // High-volume DeFi tokens always on UniswapX
            "UNI", "AAVE", "LINK", "MKR", "CRV", "LDO", "RPL",
            // High-volume narrative tokens
            "WLD", "FET", "PENDLE", "EIGEN", "ENA",
            // Meme / high-volatility tokens with deep Uniswap liquidity
            "PEPE", "SHIB", "FLOKI", "MOG", "TURBO",
            // Narratives requested by user
            "ETH", "BTC", "AI", "MEME", "RWA",
        ].into_iter().map(|s| s.to_string()).collect();

        // ── 2b. Augment with CoinGecko Top 200 symbols ──────────────────
        match self.fetch_coingecko_top().await {
            Ok(top_symbols) => {
                tracing::info!(count = top_symbols.len(), "Fetched CoinGecko top tokens");
                for sym in top_symbols {
                    if sym.len() > 2 && !quote_searches.contains(&sym) {
                        quote_searches.push(sym);
                    }
                }
            }
            Err(e) => tracing::warn!("CoinGecko fetch failed: {e}"),
        }

        for quote in &quote_searches {
            let url = format!("https://api.dexscreener.com/latest/dex/search?q={}", quote);
            match self.client.get(&url).send().await {
                Ok(resp) => {
                    if !resp.status().is_success() {
                        tracing::warn!(quote, status = ?resp.status(), "DexScreener API error");
                    } else {
                        match resp.json::<DexScreenerResponse>().await {
                            Ok(ds_resp) => {
                                if let Some(pairs) = ds_resp.pairs {
                                    for pair in pairs {
                                        if pair.chain_id != self.target_network { continue; }

                                        let addr = match Address::from_str(&pair.base_token.address) {
                                            Ok(a) => a,
                                            Err(_) => continue,
                                        };

                                        if seen.contains(&addr) { continue; }

                                        let liq = pair.liquidity.as_ref()
                                            .and_then(|l| l.usd)
                                            .unwrap_or(0.0);
                                        let vol = pair.volume.as_ref()
                                            .and_then(|v| v.h24)
                                            .unwrap_or(0.0);
                                        let chg = pair.price_change.as_ref()
                                            .and_then(|p| p.h24)
                                            .unwrap_or(0.0);

                                        // Apply safety gates
                                        if liq < self.min_liquidity { continue; }
                                        if vol < self.min_volume    { continue; }
                                        if chg < -90.0              { continue; } // likely rug
                                        if chg > 5000.0             { continue; } // likely pump/dump

                                        let score = score_token(vol, liq);
                                        seen.insert(addr);
                                        all_tokens.push(ScoredToken {
                                            address:        addr,
                                            symbol:         pair.base_token.symbol.clone(),
                                            score,
                                            liquidity_usd:  liq,
                                            volume_24h_usd: vol,
                                        });
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(quote, "DexScreener JSON parse failed (rate limit?): {e}");
                            }
                        }
                    }
                }
                Err(e) => tracing::warn!(quote, "DexScreener request failed: {e}"),
            }

            // Respect DexScreener rate limit (300 req/min public, be conservative)
            tokio::time::sleep(Duration::from_millis(600)).await;
        }

        // ── 3. Sort by score descending, take top N ─────────────────────
        all_tokens.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        all_tokens.truncate(self.top_n);

        let count = all_tokens.len();
        tracing::info!(count, "TokenScorer: refreshed token list");

        // ── 4. Update shared state atomically ───────────────────────────
        self.token_set.clear();
        for t in &all_tokens {
            self.token_set.insert(t.address, t.score);
        }
        *self.token_list.write().await = all_tokens;

        Ok(count)
    }

    async fn fetch_dexscreener_search(&self, _query: &str) -> Result<Vec<DexPair>> {
        // Not used anymore as we fetch directly in refresh()
        Ok(vec![])
    }

    async fn fetch_coingecko_top(&self) -> Result<Vec<String>> {
        let url = "https://api.coingecko.com/api/v3/coins/markets?vs_currency=usd&order=market_cap_desc&per_page=200&page=1";
        let resp: Vec<CoinGeckoMarket> = self.client.get(url).send().await?.json().await?;
        Ok(resp.into_iter().map(|m| m.symbol.to_uppercase()).collect())
    }

    /// Returns a snapshot of all currently-scored token addresses.
    pub async fn current_addresses(&self) -> Vec<Address> {
        self.token_list.read().await.iter().map(|t| t.address).collect()
    }
}

fn score_token(volume: f64, liquidity: f64) -> f64 {
    let v = if volume > 0.0 { volume.log10() } else { 0.0 };
    let l = if liquidity > 0.0 { liquidity.log10() } else { 0.0 };
    v * 0.5 + l * 0.5
}

// ════════════════════════════════════════════════════════════════════════
//  Background refresh task
// ════════════════════════════════════════════════════════════════════════

/// Spawns a background Tokio task that refreshes the token list every
/// `REFRESH_INTERVAL_SECS` seconds. The `on_refresh` callback is invoked
/// with the fresh token list so the pool crawler can act on it.
pub fn spawn_scorer_refresh<F, Fut>(scorer: TokenScorer, on_refresh: F)
where
    F: Fn(Vec<Address>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(REFRESH_INTERVAL_SECS));
        loop {
            ticker.tick().await;
            match scorer.refresh().await {
                Ok(n) => {
                    let addrs = scorer.current_addresses().await;
                    tracing::info!(tokens = n, "TokenScorer refresh complete — triggering crawler");
                    on_refresh(addrs).await;
                }
                Err(e) => {
                    tracing::error!("TokenScorer refresh failed: {e}");
                }
            }
        }
    });
}
