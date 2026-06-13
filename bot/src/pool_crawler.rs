//! Pool Crawler — Engine 0 / Pool Intelligence Layer
//!
//! Queries on-chain Uniswap V2, V3, and SushiSwap factory contracts to
//! discover all deployed pools for a given set of quality-scored tokens.
//!
//! # Strategy
//!   For every token T in the scored token list, call:
//!     UniswapV2Factory.getPair(T, WETH)
//!     UniswapV2Factory.getPair(T, USDC)
//!     UniswapV2Factory.getPair(T, USDT)
//!     SushiFactory.getPair(T, WETH)
//!     SushiFactory.getPair(T, USDC)
//!     UniswapV3Factory.getPool(T, WETH, 500)
//!     UniswapV3Factory.getPool(T, WETH, 3000)
//!     UniswapV3Factory.getPool(T, WETH, 10000)
//!     UniswapV3Factory.getPool(T, USDC, 500)
//!     UniswapV3Factory.getPool(T, USDC, 3000)
//!     UniswapV3Factory.getPool(T, USDT, 500)
//!   = up to 11 calls per token, fully parallelised via tokio::join!
//!
//! # Output
//!   Vec<PoolDescriptor> — ready to inject into the shared PoolCache via
//!   pool_monitor::register_pool().

use crate::types::{DexType, PoolDescriptor};
use alloy::{
    primitives::{address, Address, Bytes, U256},
    providers::Provider,
    pubsub::PubSubFrontend,
    sol,
    sol_types::SolCall,
};
use std::sync::Arc;
use tokio::time::Duration;

// ════════════════════════════════════════════════════════════════════════
//  Factory addresses (Ethereum + Base)
// ════════════════════════════════════════════════════════════════════════

const V2_FACTORIES: &[(Address, DexType)] = &[
    (address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"), DexType::UniswapV2), // UniV2 Eth
    (address!("C0AEe478a3f5da25b32c5e2FD39E70c2C1A8A1e2"), DexType::SushiSwap), // Sushi Eth
    (address!("8909Dc15e40173Ff4699343b6eB8132c65e18eC6"), DexType::UniswapV2), // UniV2 Base
    (address!("7152F5C2F6A17B79d5010B4eb79Bc59aA4660492"), DexType::SushiSwap), // Sushi Base
];

const V3_FACTORIES: &[(Address, DexType)] = &[
    (address!("1F98431c8aD98523631AE4a59f267346ea31F984"), DexType::UniswapV3), // UniV3 Eth
    (address!("33128a8fC17869897dcE68Ed026d694621f6FDfD"), DexType::UniswapV3), // UniV3 Base
];

// Quote tokens we pair every discovered token against (Eth + Base)
const QUOTE_TOKENS: &[Address] = &[
    // Eth Mainnet
    address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"), // WETH
    address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"), // USDC
    address!("dAC17F958D2ee523a2206206994597C13D831ec7"), // USDT
    // Base Mainnet
    address!("4200000000000000000000000000000000000006"), // WETH
    address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"), // USDC
    address!("d9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA"), // USDbC
];

// Uniswap V3 fee tiers to probe (pips)
const V3_FEES: &[u32] = &[100, 500, 3000, 10000];

// ════════════════════════════════════════════════════════════════════════
//  On-chain ABI stubs (minimal — only what we need)
// ════════════════════════════════════════════════════════════════════════

sol! {
    /// Uniswap V2 Factory
    function getPair(address tokenA, address tokenB) external view returns (address pair);

    /// Uniswap V3 Factory
    function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);

    /// Pool token0/token1 (same ABI for V2 & V3)
    function token0() external view returns (address);
    function token1() external view returns (address);
}

// ════════════════════════════════════════════════════════════════════════
//  Pool Crawler
// ════════════════════════════════════════════════════════════════════════

pub struct PoolCrawler<P> {
    provider: Arc<P>,
    semaphore: Arc<tokio::sync::Semaphore>,
}

impl<P> PoolCrawler<P>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    pub fn new(provider: Arc<P>) -> Self {
        // Strict limit to prevent blowing through QuickNode rate limits (15/sec)
        Self { provider, semaphore: Arc::new(tokio::sync::Semaphore::new(1)) }
    }

    /// Crawl all factory combinations for the given token list.
    /// Returns deduplicated PoolDescriptors ready for injection into PoolCache.
    pub async fn crawl(&self, tokens: &[Address]) -> Vec<PoolDescriptor> {
        let mut discovered: Vec<PoolDescriptor> = Vec::new();
        let mut seen_pools: std::collections::HashSet<Address> = std::collections::HashSet::new();

        tracing::info!(
            token_count = tokens.len(),
            "PoolCrawler: starting crawl"
        );

        // Process tokens in parallel batches to avoid overwhelming the RPC
        let batch_size = 20;
        for chunk in tokens.chunks(batch_size) {
            let mut batch_futures = Vec::new();

            for &token in chunk {
                // We don't skip quote tokens here because a quote token on Eth might be paired with a quote token on Base.
                // Just run the exhaustive matrix.
                batch_futures.push(self.crawl_token(token));
            }

            // Execute all crawls in this chunk concurrently
            let results = futures::future::join_all(batch_futures).await;
            for pools in results {
                for p in pools {
                    if seen_pools.insert(p.address) {
                        discovered.push(p);
                    }
                }
            }

            // Gentle rate limiting between batches — 20 calls/batch, ~5ms each
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        tracing::info!(
            pool_count = discovered.len(),
            "PoolCrawler: crawl complete"
        );

        discovered
    }

    /// Crawl all factory/quote/fee combinations for a single token.
    async fn crawl_token(&self, token: Address) -> Vec<PoolDescriptor> {
        let mut pools = Vec::new();

        // ── 1. V2 Factories ──
        let mut v2_futures = Vec::new();
        for &(factory, dex) in V2_FACTORIES {
            for &quote in QUOTE_TOKENS {
                if token != quote {
                    let fut = self.get_v2_pair(factory, token, quote);
                    v2_futures.push(async move { (dex, quote, fut.await) });
                }
            }
        }

        let v2_results = futures::future::join_all(v2_futures).await;
        for (dex, quote, opt_addr) in v2_results {
            if let Some(pool_addr) = opt_addr {
                let (t0, t1) = canonical_order(token, quote);
                pools.push(PoolDescriptor {
                    address:  pool_addr,
                    token0:   t0,
                    token1:   t1,
                    dex_type: dex,
                    fee:      9970, // 0.3%
                });
            }
        }

        // ── 2. V3 Factories ──
        let mut v3_futures = Vec::new();
        for &(factory, dex) in V3_FACTORIES {
            for &quote in QUOTE_TOKENS {
                if token != quote {
                    for &fee in V3_FEES {
                        let fut = self.get_v3_pool(factory, token, quote, fee);
                        v3_futures.push(async move { (dex, quote, fee, fut.await) });
                    }
                }
            }
        }

        let v3_results = futures::future::join_all(v3_futures).await;
        for (dex, quote, fee, opt_addr) in v3_results {
            if let Some(pool_addr) = opt_addr {
                let (t0, t1) = canonical_order(token, quote);
                pools.push(PoolDescriptor {
                    address:  pool_addr,
                    token0:   t0,
                    token1:   t1,
                    dex_type: dex,
                    fee,
                });
            }
        }

        pools
    }

    /// Call UniswapV2 (or SushiSwap) Factory.getPair(tokenA, tokenB).
    /// Returns None if the pair doesn't exist (address(0)).
    async fn get_v2_pair(
        &self,
        factory: Address,
        token_a: Address,
        token_b: Address,
    ) -> Option<Address> {
        let calldata = Bytes::from(getPairCall { tokenA: token_a, tokenB: token_b }.abi_encode());
        let tx = alloy::rpc::types::TransactionRequest::default()
            .to(factory)
            .input(calldata.into());

        let _permit = self.semaphore.acquire().await.ok();
        let mut attempts = 0;
        loop {
            match self.provider.call(&tx).await {
                Ok(raw) => {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    if raw.len() < 32 { return None; }
                    let addr = Address::from_slice(&raw[12..32]);
                    if addr.is_zero() { return None; } else { return Some(addr); }
                }
                Err(e) => {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let err_msg = e.to_string();
                    if err_msg.contains("execution reverted") {
                        return None;
                    }
                    attempts += 1;
                    if attempts > 3 {
                        tracing::debug!("RPC error in get_v2_pair: {}", e);
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(300 * attempts)).await;
                }
            }
        }
    }

    /// Call UniswapV3 Factory.getPool(tokenA, tokenB, fee).
    /// Returns None if the pool doesn't exist (address(0)).
    async fn get_v3_pool(
        &self,
        factory: Address,
        token_a: Address,
        token_b: Address,
        fee:     u32,
    ) -> Option<Address> {
        let calldata = Bytes::from(getPoolCall {
            tokenA: token_a,
            tokenB: token_b,
            fee:    alloy::primitives::Uint::<24, 1>::from(fee),
        }.abi_encode());

        let tx = alloy::rpc::types::TransactionRequest::default()
            .to(factory)
            .input(calldata.into());

        let _permit = self.semaphore.acquire().await.ok();
        let mut attempts = 0;
        loop {
            match self.provider.call(&tx).await {
                Ok(raw) => {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    if raw.len() < 32 { return None; }
                    let addr = Address::from_slice(&raw[12..32]);
                    if addr.is_zero() { return None; } else { return Some(addr); }
                }
                Err(e) => {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let err_msg = e.to_string();
                    if err_msg.contains("execution reverted") {
                        return None;
                    }
                    attempts += 1;
                    if attempts > 3 {
                        tracing::debug!("RPC error in get_v3_pool: {}", e);
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(300 * attempts)).await;
                }
            }
        }
    }
}

// ════════════════════════════════════════════════════════════════════════
//  Helpers
// ════════════════════════════════════════════════════════════════════════

/// Return (token0, token1) in the canonical order that the pool contract uses
/// (lower address is token0 by Uniswap convention).
fn canonical_order(a: Address, b: Address) -> (Address, Address) {
    if a < b { (a, b) } else { (b, a) }
}
