//! Pool state monitor.
//!
//! Responsibilities:
//!   1. On startup: batch-read all pool states (sequential eth_call per pool).
//!   2. Subscribe to two WebSocket log streams:
//!      • V2/Sushi `Sync(uint112,uint112)` events
//!      • V3 `Swap(...)` events (sqrtPriceX96, liquidity, tick)
//!   3. On each event: atomically overwrite the DashMap entry + notify watchers.
//!
//! No math in the hot path — raw state overwrites only.

use crate::types::{DexType, PoolCache, PoolDescriptor, PoolState, V2State, V3State};
use alloy::{
    primitives::{Address, Bytes, U256},
    providers::Provider,
    pubsub::PubSubFrontend,
    rpc::types::{BlockNumberOrTag, Filter},
    sol,
    sol_types::{SolCall, SolEvent},
};

use anyhow::Result;
use futures_util::StreamExt;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};

// ════════════════════════════════════════════════════════════════════════
//  ABI definitions — events we subscribe to
// ════════════════════════════════════════════════════════════════════════

sol! {
    /// Uniswap V2 / SushiSwap — emitted after every swap/mint/burn.
    event SyncEvt(uint112 reserve0, uint112 reserve1);

    /// Uniswap V3 — emitted after every swap.
    event SwapEvt(
        address indexed sender,
        address indexed recipient,
        int256  amount0,
        int256  amount1,
        uint160 sqrtPriceX96,
        uint128 liquidity,
        int24   tick
    );

    // Function calls used during the initial pool state seed
    function getReserves() external view
        returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);

    function slot0() external view
        returns (
            uint160 sqrtPriceX96,
            int24   tick,
            uint16  observationIndex,
            uint16  observationCardinality,
            uint16  observationCardinalityNext,
            uint8   feeProtocol,
            bool    unlocked
        );

    function liquidity() external view returns (uint128);
}

// ════════════════════════════════════════════════════════════════════════
//  Public API
// ════════════════════════════════════════════════════════════════════════

/// Seed the cache and spawn WebSocket subscription tasks.
///
/// Returns:
///   - `broadcast::Sender<Address>` — fires on every pool state change (→ arb searcher)
///   - `mpsc::Sender<PoolDescriptor>` — send new pools discovered post-startup here
///     and they will be automatically seeded + subscribed to live events.
pub async fn start<P>(
    provider: Arc<P>,
    pools:    &[PoolDescriptor],
    cache:    PoolCache,
) -> Result<(broadcast::Sender<Address>, mpsc::Sender<PoolDescriptor>)>
where
    P: Provider<PubSubFrontend> + Clone + Send + Sync + 'static,
{

    let (tx, _) = broadcast::channel::<Address>(4096);

    // 1. Bootstrap initial state
    seed_cache(provider.clone(), pools, cache.clone()).await?;
    tracing::info!("Pool cache seeded ({} pools)", cache.len());

    // 2. Split pools by type
    let v2_addrs: Vec<Address> = pools
        .iter()
        .filter(|p| matches!(p.dex_type, DexType::UniswapV2 | DexType::SushiSwap))
        .map(|p| p.address)
        .collect();

    let v3_addrs: Vec<Address> = pools
        .iter()
        .filter(|p| p.dex_type == DexType::UniswapV3)
        .map(|p| p.address)
        .collect();

    // 3. Spawn V2 subscription
    if !v2_addrs.is_empty() {
        let prov   = provider.clone();
        let cache2 = cache.clone();
        let tx2    = tx.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = subscribe_v2(prov.clone(), v2_addrs.clone(), cache2.clone(), tx2.clone()).await {
                    tracing::error!("V2 subscription crashed: {e} — restarting in 2s");
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        });
    }

    // 4. Spawn V3 subscription
    if !v3_addrs.is_empty() {
        let prov   = provider.clone();
        let cache3 = cache.clone();
        let tx3    = tx.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = subscribe_v3(prov.clone(), v3_addrs.clone(), cache3.clone(), tx3.clone()).await {
                    tracing::error!("V3 subscription crashed: {e} — restarting in 2s");
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        });
    }

    // 5. Spawn dynamic pool registration handler
    //    Receives newly discovered PoolDescriptors from the crawler and
    //    hot-adds them: seed state via eth_call, then subscribe to events.
    let (dyn_tx, mut dyn_rx) = mpsc::channel::<PoolDescriptor>(4096);
    {
        let prov  = provider.clone();
        let cache = cache.clone();
        let tx_notify = tx.clone();

        tokio::spawn(async move {
            while let Some(desc) = dyn_rx.recv().await {
                // Skip if we already have this pool
                if cache.contains_key(&desc.address) {
                    continue;
                }

                // Seed initial state
                if let Err(e) = seed_cache(prov.clone(), &[desc.clone()], cache.clone()).await {
                    tracing::warn!(pool = %desc.address, "dynamic seed failed: {e}");
                    continue;
                }

                tracing::info!(
                    pool     = %desc.address,
                    dex_type = ?desc.dex_type,
                    "PoolMonitor: hot-added new pool to cache"
                );

                // Subscribe the new pool to the appropriate live event stream
                match desc.dex_type {
                    DexType::UniswapV2 | DexType::SushiSwap => {
                        let prov2  = prov.clone();
                        let cache2 = cache.clone();
                        let tx2    = tx_notify.clone();
                        let addr   = desc.address;
                        tokio::spawn(async move {
                            loop {
                                if let Err(e) = subscribe_v2(prov2.clone(), vec![addr], cache2.clone(), tx2.clone()).await {
                                    tracing::debug!(pool = %addr, "V2 sub ended: {e}");
                                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                                }
                            }
                        });
                    }
                    DexType::UniswapV3 => {
                        let prov2  = prov.clone();
                        let cache2 = cache.clone();
                        let tx2    = tx_notify.clone();
                        let addr   = desc.address;
                        tokio::spawn(async move {
                            loop {
                                if let Err(e) = subscribe_v3(prov2.clone(), vec![addr], cache2.clone(), tx2.clone()).await {
                                    tracing::debug!(pool = %addr, "V3 sub ended: {e}");
                                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                                }
                            }
                        });
                    }
                }
            }
        });
    }

    Ok((tx, dyn_tx))
}

// ════════════════════════════════════════════════════════════════════════
//  Cache seeding — one eth_call per pool at startup
// ════════════════════════════════════════════════════════════════════════

async fn seed_cache<P>(
    provider: Arc<P>,
    pools:    &[PoolDescriptor],
    cache:    PoolCache,
) -> Result<()>
where
    P: Provider<PubSubFrontend> + Send + Sync,
{
    for desc in pools {
        let mut retries = 0;
        let max_retries = 5;

        loop {
            match desc.dex_type {
                DexType::UniswapV2 | DexType::SushiSwap => {
                    let calldata = Bytes::from(getReservesCall {}.abi_encode());
                    let tx = alloy::rpc::types::TransactionRequest::default()
                        .to(desc.address)
                        .input(calldata.into());

                    match provider.call(&tx).await {
                        Ok(raw) => {
                            if let Ok(ret) = getReservesCall::abi_decode_returns(&raw, false) {
                                cache.insert(desc.address, PoolState::V2(V2State {
                                    pool:      desc.address,
                                    token0:    desc.token0,
                                    token1:    desc.token1,
                                    reserve0:  ret.reserve0.to::<u128>(),
                                    reserve1:  ret.reserve1.to::<u128>(),
                                    fee_num:   997,
                                    fee_denom: 1000,
                                    dex_type:  desc.dex_type,
                                }));
                                tracing::debug!(pool = %desc.address, "V2 pool seeded");
                                break; // Success
                            }
                        }
                        Err(e) => {
                            tracing::debug!("RPC error on V2 pool {}: {}", desc.address, e);
                        }
                    }
                }

                DexType::UniswapV3 => {
                    let s0_cd = Bytes::from(slot0Call {}.abi_encode());
                    let s0_tx = alloy::rpc::types::TransactionRequest::default()
                        .to(desc.address)
                        .input(s0_cd.into());

                    let liq_cd = Bytes::from(liquidityCall {}.abi_encode());
                    let liq_tx = alloy::rpc::types::TransactionRequest::default()
                        .to(desc.address)
                        .input(liq_cd.into());

                    let (s0_res, liq_res) = tokio::join!(
                        provider.call(&s0_tx),
                        provider.call(&liq_tx)
                    );

                    match (s0_res, liq_res) {
                        (Ok(s0_raw), Ok(liq_raw)) => {
                            let liq = liquidityCall::abi_decode_returns(&liq_raw, false).ok();

                            if s0_raw.len() >= 64 && liq.is_some() {
                                let sqrt_price_x96 = U256::from_be_slice(&s0_raw[0..32]);
                                let tick = i32::from_be_bytes(s0_raw[60..64].try_into().unwrap());
                                let liq_val = liq.unwrap()._0;

                                cache.insert(desc.address, PoolState::V3(V3State {
                                    pool:           desc.address,
                                    token0:         desc.token0,
                                    token1:         desc.token1,
                                    sqrt_price_x96,
                                    liquidity:      liq_val,
                                    tick,
                                    fee:            desc.fee,
                                }));
                                tracing::debug!(pool = %desc.address, "V3 pool seeded");
                                break; // Success
                            } else {
                                tracing::debug!("Failed to decode V3 pool {} (s0 len={}, liq ok={}). Likely uninitialized.", desc.address, s0_raw.len(), liq.is_some());
                            }
                        }
                        (Err(e1), _) => { tracing::debug!("RPC error on V3 slot0 {}: {}", desc.address, e1); }
                        (_, Err(e2)) => { tracing::debug!("RPC error on V3 liquidity {}: {}", desc.address, e2); }
                    }
                }
            }

            retries += 1;
            if retries >= max_retries {
                tracing::debug!("Failed to seed pool {} after {} retries. Skipping (likely uninitialized).", desc.address, max_retries);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        
        // Gentle rate limiting: max ~6.6 requests per second to avoid QuickNode WS rate limits
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }

    Ok(())
}

// ════════════════════════════════════════════════════════════════════════
//  V2 WebSocket subscription
// ════════════════════════════════════════════════════════════════════════

async fn subscribe_v2<P>(
    provider:  Arc<P>,
    addresses: Vec<Address>,
    cache:     PoolCache,
    notify:    broadcast::Sender<Address>,
) -> Result<()>
where
    P: Provider<PubSubFrontend> + Send + Sync,
{

    let filter = Filter::new()
        .address(addresses)
        .event("Sync(uint112,uint112)")
        .from_block(BlockNumberOrTag::Latest);

    let sub = provider.subscribe_logs(&filter).await?;
    let mut stream = sub.into_stream();

    tracing::info!("V2/Sushi Sync subscription active");

    while let Some(log) = stream.next().await {
        // Decode using the inner primitive log (alloy::primitives::Log)
        if let Ok(ev) = SyncEvt::decode_log(&log.inner, true) {
            let addr = log.inner.address;
            if let Some(mut entry) = cache.get_mut(&addr) {
                if let PoolState::V2(ref mut s) = *entry {
                    s.reserve0 = ev.reserve0.to::<u128>();
                    s.reserve1 = ev.reserve1.to::<u128>();
                }
            }
            let _ = notify.send(addr);
        }
    }

    anyhow::bail!("V2 log subscription stream ended");
}

// ════════════════════════════════════════════════════════════════════════
//  V3 WebSocket subscription
// ════════════════════════════════════════════════════════════════════════

async fn subscribe_v3<P>(
    provider:  Arc<P>,
    addresses: Vec<Address>,
    cache:     PoolCache,
    notify:    broadcast::Sender<Address>,
) -> Result<()>
where
    P: Provider<PubSubFrontend> + Send + Sync,
{

    let filter = Filter::new()
        .address(addresses)
        .event("Swap(address,address,int256,int256,uint160,uint128,int24)")
        .from_block(BlockNumberOrTag::Latest);

    let sub = provider.subscribe_logs(&filter).await?;
    let mut stream = sub.into_stream();

    tracing::info!("V3 Swap subscription active");

    while let Some(log) = stream.next().await {
        if let Ok(ev) = SwapEvt::decode_log(&log.inner, true) {
            let addr = log.inner.address;
            if let Some(mut entry) = cache.get_mut(&addr) {
                if let PoolState::V3(ref mut s) = *entry {
                    s.sqrt_price_x96 = U256::from(ev.sqrtPriceX96);
                    s.liquidity      = ev.liquidity;
                    s.tick           = ev.tick.as_i64() as i32;
                }
            }
            let _ = notify.send(addr);
        }
    }

    anyhow::bail!("V3 log subscription stream ended");
}
