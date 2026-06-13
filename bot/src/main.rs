//! Flashloan Arbitrage Bot — main entry point.
//!
//! Task architecture:
//!
//!   main()
//!     ├── load Config  (AWS Secrets Manager → env var fallback)
//!     ├── build Alloy WS + HTTP providers
//!     ├── pool_monitor::start()  — seeds DashMap + spawns WS tasks
//!     │       └── returns broadcast::Sender<Address>
//!     │
//!     ├── ── FLASHLOAN ARB (isolated) ──────────────────────────────────
//!     │   ├── spawn arb_searcher task  (subscribes pool_updated → ArbOpportunity)
//!     │   └── executor loop: simulate → submit bundle
//!     │
//!     └── ── SANDWICH MEV (isolated) ───────────────────────────────────
//!         ├── mempool_scanner (IPC) → PendingSwapTx channel
//!         ├── token_classifier (pre-flight revm probe, DashMap cache)
//!         ├── BribeOracle (adaptive bribe %)
//!         └── sandwich loop: decode → classify → calc_optimal → JIT/V2 submit

mod arb_searcher;
mod bundle_submitter;
mod config;
mod metrics;
mod pool_monitor;
mod simulator;
mod types;
mod api;
mod tokens;
mod revm_db;
mod mempool_scanner;
mod sandwich_math;
mod tx_decoder;
mod token_classifier;       // toxic token firewall
mod jit_math;               // JIT V3 liquidity math
mod solver;                 // ENGINE III: Intent-Based Solver
mod token_scorer;           // ENGINE 0: Token quality scorer
mod pool_crawler;           // ENGINE 0: On-chain factory crawler
mod pool_registry;          // ENGINE 0: Persistent pool registry
mod intent_token_tracker;   // ENGINE 0: Real-time intent token fast-lane
pub mod sweeper;            // Automated profit sweeper

use anyhow::{Context, Result};
use bundle_submitter::{BundleSubmitter, BribeOracle};
use config::Config;
use metrics::BotMetrics;
use token_classifier::{TokenClassifier, TokenClass};
use std::sync::Arc;
use tokio::sync::mpsc;
use types::{ArbOpportunity, PoolCache};

use alloy::{
    network::EthereumWallet,
    primitives::Address,
    providers::{Provider, ProviderBuilder},
    signers::local::PrivateKeySigner,
    transports::ws::WsConnect,
};



fn main() -> Result<()> {
    let core_ids = core_affinity::get_core_ids().unwrap_or_default();
    if core_ids.len() < 2 {
        println!("WARNING: System has fewer than 2 cores! Affinity pinning will degenerate.");
    } else {
        println!("Detected {} CPU cores. Pinning searcher -> Core 0, I/O -> Core 1", core_ids.len());
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_start(move || {
            if core_ids.len() >= 2 {
                core_affinity::set_for_current(core_ids[1]);
            }
        })
        .build()?;

    rt.block_on(async_main())
}

async fn async_main() -> Result<()> {
    // ── Crypto Provider ────────────────────────────────────────────────
    let _ = rustls::crypto::ring::default_provider().install_default();

    // ── Logging ────────────────────────────────────────────────────────
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "arb_bot=debug,warn".parse().unwrap()),
        )
        .with_target(false)
        .compact()
        .init();

    tracing::info!("═══════════════════════════════════════════");
    tracing::info!("  Flashloan Arb Bot  |  Rust + Alloy 0.8  ");
    tracing::info!("═══════════════════════════════════════════");


    // ── Config ─────────────────────────────────────────────────────────
    let config = Config::load().await.context("Failed to load config")?;

    let sandwich_active = !config.sandwich_contract.is_empty();
    tracing::info!(
        arb_contract      = %config.arb_contract,
        sandwich_contract = %config.sandwich_contract,
        min_profit_wei    = config.min_profit_wei,
        bribe_range       = format!("{}%–{}%", config.min_bribe_percent, config.max_bribe_percent),
        jit_min_wei       = config.jit_min_size_wei,
        tax_threshold_bps = config.tax_threshold_bps,
        sandwich_mode     = if sandwich_active { "LIVE" } else { "SHADOW" },
        "Config loaded"
    );

    // ── Providers ──────────────────────────────────────────────────────

    // Parse the bot signer for address lookup
    let bot_signer: PrivateKeySigner = config.private_key.trim().parse()
        .map_err(|e| anyhow::anyhow!("Failed to parse private key: '{}'. Error: {}", config.private_key, e))?;
    let bot_address = bot_signer.address();
    let wallet      = EthereumWallet::from(bot_signer);

    // WebSocket provider — supports both eth_subscribe AND eth_call/eth_estimateGas
    let ws_url = config.base_rpc_ws_url.as_ref().unwrap_or(&config.rpc_ws_url);
    
    let ws_provider = Arc::new(
        ProviderBuilder::new()
            .with_recommended_fillers()
            .wallet(wallet)
            .on_ws(WsConnect::new(ws_url))
            .await
            .context("Failed to connect WebSocket provider (check WS_URL)")?,
    );


    tracing::info!(
        bot_address = %bot_address,
        "WS provider connected"
    );


    // ── Engine 0: Pool Intelligence Layer ────────────────────────────────
    //
    // Step 1: Load persisted pool registry (instant — no RPC needed).
    //         On first run this is empty; on subsequent runs it seeds
    //         the cache with thousands of previously discovered pools.
    let registry_path = std::env::var("POOL_REGISTRY_PATH")
        .unwrap_or_else(|_| "/etc/arb-bot/pool_registry.json".to_string());
    let pool_registry = pool_registry::PoolRegistry::new(&registry_path).await;

    let pool_cache: PoolCache = Arc::new(dashmap::DashMap::new());

    // Merge registry pools with static hardcoded pools (registry wins on overlap)
    let mut seed_pools = tokens::load_target_pools();
    let registry_pools = pool_registry.to_descriptors().await;
    tracing::info!(
        static_pools  = seed_pools.len(),
        registry_pools = registry_pools.len(),
        "Pool Intelligence: merging static + registry pools"
    );
    // Deduplicate: registry pools add to static list without duplication
    let static_addrs: std::collections::HashSet<_> = seed_pools.iter().map(|p| p.address).collect();
    for p in registry_pools {
        if !static_addrs.contains(&p.address) {
            seed_pools.push(p);
        }
    }

    // ── Start pool monitor (now returns hot-add sender too) ─────────────
    let (pool_updated_tx, pool_dyn_tx) = pool_monitor::start(
        ws_provider.clone(),
        &seed_pools,
        pool_cache.clone(),
    )
    .await
    .context("Failed to start pool monitor")?;

    // ── Create IntentTokenTracker for Engine III -> Engine 0 feedback ───
    let (tracker_tx, mut tracker_rx) = tokio::sync::mpsc::channel::<Vec<Address>>(1024);
    let intent_tracker = Arc::new(intent_token_tracker::IntentTokenTracker::new(tracker_tx));

    // ── Engine 0: Background crawler pipeline ──────────────────────────
    // Runs concurrently at low priority: score → crawl → hot-add → persist
    {
        let min_liq = std::env::var("POOL_CRAWLER_MIN_LIQUIDITY")
            .ok().and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(token_scorer::DEFAULT_MIN_LIQUIDITY_USD);
        let min_vol = std::env::var("POOL_CRAWLER_MIN_VOLUME")
            .ok().and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(token_scorer::DEFAULT_MIN_VOLUME_24H_USD);
        let top_n = std::env::var("POOL_CRAWLER_MAX_TOKENS")
            .ok().and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(token_scorer::DEFAULT_TOP_N_TOKENS);
        let target_network = std::env::var("TARGET_NETWORK").unwrap_or_else(|_| "base".to_string());

        let scorer  = token_scorer::TokenScorer::new(target_network, min_liq, min_vol, top_n);
        let crawler = Arc::new(pool_crawler::PoolCrawler::new(ws_provider.clone()));
        let reg     = pool_registry.clone();
        let dyn_tx  = pool_dyn_tx.clone();
        let _prov_clone = ws_provider.clone();

        // One-shot initial scoring pass (runs 5s after startup to not block boot)
        // ── Initial one-shot scoring + crawl (runs immediately, 5s after boot) ──
        // IMPORTANT: This must complete BEFORE spawn_scorer_refresh() starts its
        // 30-minute ticker, to avoid a registry race where the refresh fires first
        // and saves an empty registry over newly-crawled pools.
        let scorer_init   = scorer.clone();
        let crawler_init  = crawler.clone();
        let reg_init      = reg.clone();
        let dyn_tx_init   = dyn_tx.clone();
        let refresh_scorer  = scorer.clone();
        let refresh_crawler = crawler.clone();
        let refresh_reg     = reg.clone();
        let refresh_dyn_tx  = dyn_tx.clone();

        tokio::spawn(async move {
            // Give the WS provider 5s to fully stabilise before hitting DexScreener
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;

            tracing::info!("Engine 0: starting initial token scoring pass");
            match scorer_init.refresh().await {
                Ok(n) => {
                    tracing::info!(tokens = n, "Engine 0: initial scoring done — starting factory crawl");
                    let addrs    = scorer_init.current_addresses().await;
                    let discovered = crawler_init.crawl(&addrs).await;
                    let new_count  = reg_init.upsert_pools(&discovered, 0.0, 0.0, 0.0).await;

                    tracing::info!(
                        discovered = discovered.len(),
                        new        = new_count,
                        "Engine 0: initial crawl complete — hot-adding pools"
                    );

                    // Hot-add all discovered pools into live WS subscriptions
                    for desc in &discovered {
                        let _ = dyn_tx_init.try_send(desc.clone());
                    }

                    // Persist registry AFTER upsert is complete (fixes race)
                    if let Err(e) = reg_init.save().await {
                        tracing::warn!("Engine 0: registry save failed: {e}");
                    } else {
                        tracing::info!(pools = discovered.len(), "Engine 0: registry persisted to disk");
                    }

                    // NOW start the 30-minute recurring refresh loop — after initial
                    // crawl is done so there's no race against the empty registry.
                    token_scorer::spawn_scorer_refresh(refresh_scorer, move |addrs| {
                        let crawler = refresh_crawler.clone();
                        let reg     = refresh_reg.clone();
                        let dyn_tx  = refresh_dyn_tx.clone();
                        async move {
                            let discovered = crawler.crawl(&addrs).await;
                            let new_count  = reg.upsert_pools(&discovered, 0.0, 0.0, 0.0).await;
                            tracing::info!(
                                discovered = discovered.len(),
                                new        = new_count,
                                "Engine 0: refresh crawl complete"
                            );
                            for desc in &discovered {
                                let _ = dyn_tx.try_send(desc.clone());
                            }
                            if let Err(e) = reg.save().await {
                                tracing::warn!("Engine 0: registry save failed: {e}");
                            }
                        }
                    });
                }
                Err(e) => tracing::error!("Engine 0: initial scoring failed: {e}"),
            }
        });

        // ── Fast-lane: Crawl tokens seen in live intents ──────────────────
        let tracker_crawler = crawler.clone();
        let tracker_reg     = pool_registry.clone();
        let tracker_dyn_tx  = pool_dyn_tx.clone();
        tokio::spawn(async move {
            while let Some(addrs) = tracker_rx.recv().await {
                let discovered = tracker_crawler.crawl(&addrs).await;
                if !discovered.is_empty() {
                    let new_count = tracker_reg.upsert_pools(&discovered, 0.0, 0.0, 0.0).await;
                    tracing::info!(
                        discovered = discovered.len(), 
                        new = new_count, 
                        "Engine 0: intent fast-lane crawl complete"
                    );
                    for desc in &discovered {
                        let _ = tracker_dyn_tx.try_send(desc.clone());
                    }
                    let _ = tracker_reg.save().await;
                }
            }
        });
    }


    // ── Shared sandwich components ─────────────────────────────────────
    // These are sandwich-MEV exclusive — completely isolated from the arb path.
    let bribe_oracle     = BribeOracle::new(&config);
    let token_classifier = TokenClassifier::new(config.tax_threshold_bps);

    // ── Bundle submitter ───────────────────────────────────────────────
    let submitter = Arc::new(BundleSubmitter::new(&config)
        .context("Failed to init bundle submitter")?);

    // ── Channels ───────────────────────────────────────────────────────
    // arb_searcher → executor
    let (opp_tx, mut opp_rx) = mpsc::channel::<ArbOpportunity>(128);

    // mempool_scanner → sandwich shadow/live mode
    let (sandwich_tx, mut sandwich_rx) = mpsc::channel::<mempool_scanner::PendingSwapTx>(1024);

    // ── Shared metrics ─────────────────────────────────────────────────
    let bot_metrics = Arc::new(BotMetrics::load_from_disk());

    // ── Global Gas Oracle ──────────────────────────────────────────────
    let init_gas_price = ws_provider
        .get_gas_price()
        .await
        .unwrap_or(20_000_000_000); // 20 gwei default

    let shared_gas_price = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(init_gas_price as u64));

    // ── Spawn: arb searcher ────────────────────────────────────────────
    {
        let cache      = pool_cache.clone();
        let opp_sender = opp_tx.clone();
        let cfg        = config.clone();
        let pool_rx    = pool_updated_tx.subscribe();
        
        let searcher_gas_price = shared_gas_price.clone();
        
        let ws_provider_clone = ws_provider.clone();
        let updater_gas_price = shared_gas_price.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                if let Ok(price) = ws_provider_clone.get_gas_price().await {
                    updater_gas_price.store(price as u64, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });

        /*
        std::thread::spawn(move || {
            if let Some(core_ids) = core_affinity::get_core_ids() {
                if core_ids.len() >= 2 {
                    core_affinity::set_for_current(core_ids[0]);
                }
            }

            #[cfg(target_os = "linux")]
            unsafe {
                // We do not set RLIMIT_RTTIME watchdog because heavy search iterations
                // across 500+ pools on Ethereum Mainnet can take continuous CPU cycles,
                // triggering SIGKILL if it runs without a context switch.

                let param = libc::sched_param { sched_priority: 15 };
                if libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) != 0 {
                    tracing::warn!("Failed to set SCHED_FIFO (requires CAP_SYS_NICE). Running with default priority.");
                } else {
                    tracing::info!("Successfully elevated Searcher thread to SCHED_FIFO (priority 15)!");
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                tracing::info!("Skipping SCHED_FIFO and RLIMIT_RTTIME (not on Linux).");
            }

            let searcher_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to build searcher runtime");
            
            searcher_rt.block_on(async move {
                arb_searcher::run(cache, pool_rx, opp_sender, cfg, searcher_gas_price).await;
            });
        });
        */
    }

    // ── Spawn: metrics reporter ────────────────────────────────────────
    metrics::spawn_reporter(bot_metrics.clone(), config.aws_region.clone());

    // ── Spawn: API Server ──────────────────────────────────────────────
    let sandwich_mode_str = if !config.sandwich_contract.is_empty() { "LIVE".to_string() } else { "SHADOW".to_string() };
    let solver_mode_str = if config.solver_shadow { "SHADOW".to_string() } else { "LIVE".to_string() };
    tokio::spawn(api::start_api_server(bot_metrics.clone(), sandwich_mode_str, solver_mode_str));

    // ── Spawn: Automated Profit Sweeper ────────────────────────────────
    tokio::spawn(sweeper::run_sweeper_loop());

    // ── Start Mempool Scanner (Sandwich MEV) ───────────────────────────
    // Connects to a local Erigon/Geth IPC socket OR a WebSocket to receive
    // pending transactions before they are broadcast to the public mempool.
    let ws_url = config.rpc_ws_url.clone();
    {
        /*
        let target_routers = vec![
            "0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D".parse().unwrap(), // Uniswap V2 Router
            "0xE592427A0AEce92De3Edee1F18E0157C05861564".parse().unwrap(), // Uniswap V3 SwapRouter
            "0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45".parse().unwrap(), // Uniswap V3 SwapRouter02
            "0x3fC91A3afd20b605dd4910e53a2908fFfC04C5A8".parse().unwrap(), // Uniswap Universal Router
            "0xef1c6e67703c7bd7107eed8303fbe6ec2554bf6b".parse().unwrap(), // Uniswap Universal Router 2
            "0x1111111254fb6c44bac0bed2854e76f90643097d".parse().unwrap(), // 1inch v5
            "0xDef1C0ded9bec7F1a1670819833240f027b25EfF".parse().unwrap(), // 0x Exchange Proxy
        ];

        let _ = mempool_scanner::start_scanner(&ws_url, target_routers, sandwich_tx).await;
        */

        let sandwich_cache      = pool_cache.clone();
            let classifier          = token_classifier.clone();
            let oracle              = bribe_oracle.clone();
            let sw_provider         = ws_provider.clone();
            let sw_config           = config.clone();
            let sw_submitter        = submitter.clone();
            let sw_metrics          = bot_metrics.clone();

            tokio::spawn(async move {
                tracing::info!(
                    mode = if sandwich_active { "LIVE" } else { "SHADOW" },
                    "🥪 Sandwich MEV loop started"
                );

                while let Some(pending_tx) = sandwich_rx.recv().await {
                    let Some(swap) = tx_decoder::decode_tx_data(&pending_tx.data) else {
                        continue;
                    };

                    // ── Pillar 1: Toxic Token Firewall ───────────────────────
                    // Check cache first (zero overhead for known tokens).
                    let token_class = match classifier.get(swap.token_out) {
                        Some(c) => c,
                        None => {
                            // Slow path: background classification (won't block this iteration).
                            let c2        = classifier.clone();
                            let prov2     = sw_provider.clone();
                            let token_out = swap.token_out;
                            let token_in  = swap.token_in;
                            let pair_addr = find_pool_address(&sandwich_cache, token_in, token_out);

                            if let Some(pair) = pair_addr {
                                tokio::spawn(async move {
                                    c2.classify_and_cache(token_out, token_in, pair, prov2).await;
                                });
                            }
                            TokenClass::Clean // optimistic on first sight
                        }
                    };

                    // Reject confirmed honeypots.
                    if token_class == TokenClass::Honeypot {
                        tracing::debug!(%swap.token_out, "Skipping honeypot token");
                        continue;
                    }

                    // ── Find matching pool ───────────────────────────────────
                    let Some(pool) = find_pool_for_pair(&sandwich_cache, swap.token_in, swap.token_out)
                        else { continue };

                    // ── Pillar 2 / 3: Route to V3 JIT or V2 Standard sandwich ─
                    match &pool {
                        types::PoolState::V3(v3) => {
                            // Only attempt JIT if victim trade is large enough.
                            if swap.amount_in >= alloy::primitives::U256::from(sw_config.jit_min_size_wei) {
                                let weth_price_in_gwei = 3000; // hardcoded placeholder or fetch from oracle
                                let gas_wei = sw_provider.get_gas_price().await.unwrap_or(20_000_000_000);
                                
                                // Tick spacing varies by fee tier (e.g. 500 => 10, 3000 => 60)
                                let tick_spacing = match v3.fee {
                                    500 => 10,
                                    3000 => 60,
                                    10000 => 200,
                                    _ => 60,
                                };

                                let victim_zero_for_one = swap.token_in == v3.token0;

                                if let Some(jit_params) = jit_math::calc_jit_params(
                                    v3.sqrt_price_x96,
                                    swap.amount_in,
                                    victim_zero_for_one,
                                    v3.fee,
                                    tick_spacing,
                                    v3.tick,
                                    weth_price_in_gwei,
                                ) {
                                    // BribeOracle: get adaptive bribe
                                    let bribe_wei = oracle.bribe_wei(jit_params.gross_fee);

                                    if let Some(net_profit) = jit_math::calc_jit_net_profit(
                                        jit_params.gross_fee, gas_wei as u128, oracle.optimal_bribe_percent(jit_params.gross_fee)
                                    ) {
                                        if net_profit > sw_config.min_profit_wei {
                                            tracing::info!(
                                                tx     = %pending_tx.hash,
                                                pool   = %v3.pool,
                                                fee    = v3.fee,
                                                gross  = jit_params.gross_fee,
                                                net    = net_profit,
                                                bribe  = bribe_wei,
                                                bribe_pct = oracle.optimal_bribe_percent(jit_params.gross_fee),
                                                "🎯 JIT V3 Sandwich opportunity"
                                            );
                                            
                                            sw_metrics.inc_sand_opportunities();
                                            sw_metrics.inc_sand_simulations();
                                            
                                            if sw_config.sandwich_contract.is_empty() {
                                                sw_metrics.inc_sand_bundles();
                                                sw_metrics.add_sand_profit(net_profit as i64);
                                            } else {
                                                // Encode and submit
                                                let fr_calldata = bundle_submitter::sandwich_calldata::encode_jit_front_run(
                                                    v3.pool,
                                                    jit_params.tick_lower,
                                                    jit_params.tick_upper,
                                                    jit_params.liquidity,
                                                    u128::MAX,
                                                    u128::MAX,
                                                );
                                                let br_calldata = bundle_submitter::sandwich_calldata::encode_jit_back_run(
                                                    v3.pool,
                                                    jit_params.tick_lower,
                                                    jit_params.tick_upper,
                                                    jit_params.liquidity,
                                                    bribe_wei,
                                                );
                                                
                                                match sw_submitter.submit_sandwich_bundle(
                                                    sw_provider.clone(),
                                                    fr_calldata,
                                                    br_calldata,
                                                    pending_tx.hash.to_string(),
                                                    gas_wei as u128,
                                                    bundle_submitter::sandwich_calldata::GAS_LIMIT_JIT_FRONT,
                                                    bundle_submitter::sandwich_calldata::GAS_LIMIT_JIT_BACK,
                                                    jit_params.gross_fee,
                                                ).await {
                                                    Ok((_fr_hash, br_hash)) => {
                                                        sw_metrics.inc_sand_bundles();
                                                        
                                                        let provider_clone = sw_provider.clone();
                                                        let metrics_clone = sw_metrics.clone();
                                                        let expected_profit = net_profit as i64;
                                                        
                                                        tokio::spawn(async move {
                                                            let mut attempts = 0;
                                                            let max_attempts = 15; // Sandwich bundles expire within 2 blocks
                                                            let sleep_duration = std::time::Duration::from_secs(4);
                                                            
                                                            while attempts < max_attempts {
                                                                tokio::time::sleep(sleep_duration).await;
                                                                attempts += 1;
                                                                
                                                                match provider_clone.get_transaction_receipt(br_hash).await {
                                                                    Ok(Some(receipt)) => {
                                                                        if receipt.status() {
                                                                            tracing::info!(hash = %br_hash, profit = expected_profit, "🎉 Sandwich V3 bundle successfully included! Updating metrics.");
                                                                            metrics_clone.inc_sand_included();
                                                                            metrics_clone.add_sand_profit(expected_profit);
                                                                        } else {
                                                                            tracing::warn!(hash = %br_hash, "❌ Sandwich V3 transaction reverted on-chain.");
                                                                        }
                                                                        return;
                                                                    }
                                                                    Ok(None) => {}
                                                                    Err(e) => {
                                                                        tracing::warn!(hash = %br_hash, error = %e, "Error checking receipt for sandwich transaction");
                                                                    }
                                                                }
                                                            }
                                                            tracing::debug!(hash = %br_hash, "Sandwich bundle inclusion window expired");
                                                        });
                                                    }
                                                    Err(e) => {
                                                        tracing::error!(error = %e, "Sandwich bundle submission error");
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        types::PoolState::V2(v2) => {
                            let sell_fee_bps = match &token_class {
                                TokenClass::TaxToken(bps) => *bps,
                                _ => 0,
                            };

                            // Skip if tax makes backrun unprofitable.
                            if sell_fee_bps > sw_config.tax_threshold_bps * 2 {
                                tracing::debug!(%swap.token_out, sell_fee_bps, "Token tax too high — skipping");
                                continue;
                            }

                            let (reserve_in, reserve_out) = if swap.token_in == v2.token0 {
                                (alloy::primitives::U256::from(v2.reserve0),
                                 alloy::primitives::U256::from(v2.reserve1))
                            } else {
                                (alloy::primitives::U256::from(v2.reserve1),
                                 alloy::primitives::U256::from(v2.reserve0))
                            };

                            let Some(x_fr) = sandwich_math::calc_optimal_frontrun_v2(
                                reserve_in, reserve_out,
                                swap.amount_in, swap.amount_out_min,
                                v2.fee_num as u64, v2.fee_denom as u64,
                            ) else { continue };

                            if x_fr.is_zero() { continue; }

                            // Adjust gross profit for known sell tax.
                            let raw_gross = sandwich_math::calc_gross_profit_v2(
                                reserve_in, reserve_out, x_fr, swap.amount_in,
                                v2.fee_num as u64, v2.fee_denom as u64,
                            );
                            let adj_gross = token_classifier::apply_sell_tax(
                                raw_gross.saturating_to::<u128>(),
                                sell_fee_bps,
                            );

                            // BribeOracle: adaptive bribe
                            let bribe_wei   = oracle.bribe_wei(adj_gross);
                            let gas_wei     = sw_provider.get_gas_price().await.unwrap_or(20_000_000_000);
                            let gas_cost    = 300_000u128 * gas_wei; // V2 sandwich gas estimate
                            let net_profit  = adj_gross.saturating_sub(gas_cost).saturating_sub(bribe_wei);

                             if net_profit > sw_config.min_profit_wei {
                                 tracing::info!(
                                     tx        = %pending_tx.hash,
                                     pool      = %v2.pool,
                                     x_fr      = %x_fr,
                                     gross     = adj_gross,
                                     net       = net_profit,
                                     bribe     = bribe_wei,
                                     bribe_pct = oracle.optimal_bribe_percent(adj_gross),
                                     tax_bps   = sell_fee_bps,
                                     "🥪 V2 Sandwich opportunity"
                                 );
                                 
                                 sw_metrics.inc_sand_opportunities();
                                 sw_metrics.inc_sand_simulations();
                                 
                                 if sw_config.sandwich_contract.is_empty() {
                                     sw_metrics.inc_sand_bundles();
                                     sw_metrics.add_sand_profit(net_profit as i64);
                                 } else {
                                     let zero_for_one = swap.token_in == v2.token0;
                                     let fr_calldata = bundle_submitter::sandwich_calldata::encode_front_run_v2(
                                         v2.pool,
                                         zero_for_one,
                                         x_fr.to::<u128>(),
                                         0, // outMin
                                     );
                                     let br_calldata = bundle_submitter::sandwich_calldata::encode_back_run_v2(
                                         v2.pool,
                                         zero_for_one, // wait, backrun sells what was bought, so it's !zero_for_one. Actually the contract takes the *frontrun* zeroForOne to flip it internally. The signature in Solidity: `bool zeroForOne` which indicates the victim/frontrun direction. We'll pass the frontrun's zero_for_one.
                                         0, // amountIn 0 implies "sell all held"
                                         0, // outMin 0
                                         bribe_wei,
                                     );
                                     
                                     match sw_submitter.submit_sandwich_bundle(
                                         sw_provider.clone(),
                                         fr_calldata,
                                         br_calldata,
                                         pending_tx.hash.to_string(),
                                         gas_wei as u128,
                                         bundle_submitter::sandwich_calldata::GAS_LIMIT_V2_FRONT_RUN,
                                         bundle_submitter::sandwich_calldata::GAS_LIMIT_V2_BACK_RUN,
                                         adj_gross,
                                     ).await {
                                         Ok((_fr_hash, br_hash)) => {
                                             sw_metrics.inc_sand_bundles();
                                             
                                             let provider_clone = sw_provider.clone();
                                             let metrics_clone = sw_metrics.clone();
                                             let expected_profit = net_profit as i64;
                                             
                                             tokio::spawn(async move {
                                                 let mut attempts = 0;
                                                 let max_attempts = 15; // Sandwich bundles expire within 2 blocks
                                                 let sleep_duration = std::time::Duration::from_secs(4);
                                                 
                                                 while attempts < max_attempts {
                                                     tokio::time::sleep(sleep_duration).await;
                                                     attempts += 1;
                                                     
                                                     match provider_clone.get_transaction_receipt(br_hash).await {
                                                         Ok(Some(receipt)) => {
                                                             if receipt.status() {
                                                                 tracing::info!(hash = %br_hash, profit = expected_profit, "🎉 Sandwich V2 bundle successfully included! Updating metrics.");
                                                                 metrics_clone.inc_sand_included();
                                                                 metrics_clone.add_sand_profit(expected_profit);
                                                             } else {
                                                                 tracing::warn!(hash = %br_hash, "❌ Sandwich V2 transaction reverted on-chain.");
                                                             }
                                                             return;
                                                         }
                                                         Ok(None) => {}
                                                         Err(e) => {
                                                             tracing::warn!(hash = %br_hash, error = %e, "Error checking receipt for sandwich transaction");
                                                         }
                                                     }
                                                 }
                                                 tracing::debug!(hash = %br_hash, "Sandwich bundle inclusion window expired");
                                             });
                                         }
                                         Err(e) => {
                                             tracing::error!(error = %e, "Sandwich bundle submission error");
                                         }
                                     }
                                 }
                             }
                        }
                    }
                }
            });
        }

    // ── ENGINE III: Intent Solver ───────────────────────────────────
    // Completely isolated: shares only Arc<PoolCache> + Arc<BundleSubmitter>.
    // A panic here does NOT affect Engine I (arb) or Engine II (sandwich).
    if config.solver_enabled {
        let solver_cache    = pool_cache.clone();
        let solver_config   = config.clone();
        let solver_submit   = submitter.clone();
        let solver_provider = ws_provider.clone();
        let solver_metrics  = bot_metrics.clone();
        let solver_gas_price = shared_gas_price.clone();
        let solver_intent_tracker = intent_tracker.clone();

        // Spawn: routes + executes profitable fills
        tokio::spawn(async move {
            if let Err(e) = solver::run(
                solver_intent_tracker,
                solver_cache,
                solver_provider,
                solver_submit,
                solver_config,
                solver_metrics,
                solver_gas_price,
            ).await {
                tracing::error!(error = %e, "Engine III (Solver) crashed");
            }
        });

        tracing::info!(
            shadow = config.solver_shadow,
            poll_ms = config.solver_poll_interval_ms,
            "🔮 Engine III: Intent Solver started"
        );
    }

    let arb_contract: Address = if config.arb_contract.is_empty() {
        tracing::warn!("ARB_CONTRACT not set — running in DRY-RUN mode (no submissions)");
        Address::ZERO
    } else {
        config.arb_contract.trim().parse()
            .map_err(|e| anyhow::anyhow!("Failed to parse ARB_CONTRACT '{}': {}", config.arb_contract, e))?
    };

    // ── Main executor loop ─────────────────────────────────────────────
    tracing::info!("🚀 Bot running — watching for UniswapX solver opportunities");
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    }
}

/// Helper: find a pool (returning state) by token pair.
fn find_pool_for_pair(cache: &PoolCache, token_a: alloy::primitives::Address, token_b: alloy::primitives::Address) -> Option<types::PoolState> {
    for entry in cache.iter() {
        let state = entry.value();
        let (t0, t1) = match state {
            types::PoolState::V2(s) => (s.token0, s.token1),
            types::PoolState::V3(s) => (s.token0, s.token1),
        };
        if (t0 == token_a && t1 == token_b) || (t0 == token_b && t1 == token_a) {
            return Some(state.clone());
        }
    }
    None
}

/// Helper: find only the pool address (used for token classification).
fn find_pool_address(
    cache:   &PoolCache,
    token_a: alloy::primitives::Address,
    token_b: alloy::primitives::Address,
) -> Option<alloy::primitives::Address> {
    for entry in cache.iter() {
        let state = entry.value();
        let (t0, t1, addr) = match state {
            types::PoolState::V2(s) => (s.token0, s.token1, s.pool),
            types::PoolState::V3(s) => (s.token0, s.token1, s.pool),
        };
        if (t0 == token_a && t1 == token_b) || (t0 == token_b && t1 == token_a) {
            return Some(addr);
        }
    }
    None
}
