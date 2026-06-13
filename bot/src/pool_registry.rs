//! Pool Registry — Engine 0 / Pool Intelligence Layer
//!
//! Provides persistent, disk-backed storage of discovered pool descriptors
//! so the bot survives restarts with full pool coverage without waiting for
//! a fresh crawl. On startup the registry is loaded in milliseconds; the
//! crawler then updates it in the background.
//!
//! # Storage format
//!   JSON file at POOL_REGISTRY_PATH (default: /etc/arb-bot/pool_registry.json)
//!   Written atomically via rename (write to .tmp → rename).
//!
//! # Schema
//!   { "version": 2, "pools": [ { descriptor fields }, ... ] }

use crate::types::{DexType, PoolDescriptor};
use alloy::primitives::Address;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::RwLock;

const REGISTRY_VERSION: u32 = 2;

// ════════════════════════════════════════════════════════════════════════
//  Serialisable pool record
// ════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolRecord {
    pub address:       String, // "0x..." checksummed hex
    pub token0:        String,
    pub token1:        String,
    pub dex_type:      u8,     // 0=V2, 1=V3, 2=Sushi
    pub fee:           u32,
    pub score:         f64,    // quality score from token scorer
    pub first_seen:    u64,    // Unix timestamp
    pub last_seen:     u64,
    pub liquidity_usd: f64,
    pub volume_24h:    f64,
}

#[derive(Debug, Serialize, Deserialize)]
struct RegistryFile {
    version: u32,
    pools:   Vec<PoolRecord>,
}

// ════════════════════════════════════════════════════════════════════════
//  Pool Registry
// ════════════════════════════════════════════════════════════════════════

#[derive(Clone)]
pub struct PoolRegistry {
    path:    PathBuf,
    /// In-memory store: pool_address → record
    store:   Arc<RwLock<HashMap<Address, PoolRecord>>>,
}

impl PoolRegistry {
    /// Create a new registry backed by `path`. Loads existing records if
    /// the file exists; starts empty otherwise.
    pub async fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let store = Arc::new(RwLock::new(HashMap::new()));

        let registry = Self { path, store };
        if let Err(e) = registry.load().await {
            tracing::warn!("PoolRegistry: failed to load from disk ({e}) — starting empty");
        }
        registry
    }

    /// Load records from disk into the in-memory store.
    async fn load(&self) -> Result<()> {
        if !self.path.exists() {
            tracing::info!("PoolRegistry: no existing registry at {:?}", self.path);
            return Ok(());
        }

        let raw = tokio::fs::read_to_string(&self.path).await
            .context("read registry file")?;
        let file: RegistryFile = serde_json::from_str(&raw)
            .context("parse registry JSON")?;

        if file.version != REGISTRY_VERSION {
            tracing::warn!(
                file_version = file.version,
                expected = REGISTRY_VERSION,
                "PoolRegistry: version mismatch — discarding old registry"
            );
            return Ok(());
        }

        let mut store = self.store.write().await;
        for record in file.pools {
            if let Ok(addr) = Address::from_str(&record.address) {
                store.insert(addr, record);
            }
        }

        tracing::info!(count = store.len(), "PoolRegistry: loaded from disk");
        Ok(())
    }

    /// Persist the current in-memory store to disk atomically.
    pub async fn save(&self) -> Result<()> {
        let store = self.store.read().await;
        let pools: Vec<PoolRecord> = store.values().cloned().collect();
        drop(store);

        let file = RegistryFile { version: REGISTRY_VERSION, pools };
        let json = serde_json::to_string_pretty(&file)
            .context("serialize registry")?;

        // Atomic write: write to .tmp → rename
        let tmp = self.path.with_extension("json.tmp");
        tokio::fs::write(&tmp, &json).await
            .context("write registry tmp")?;
        tokio::fs::rename(&tmp, &self.path).await
            .context("rename registry")?;

        tracing::debug!(path = ?self.path, count = file.pools.len(), "PoolRegistry: saved");
        Ok(())
    }

    /// Upsert a batch of discovered pools. Existing records are updated;
    /// new pools are inserted. Returns the count of newly-added pools.
    pub async fn upsert_pools(
        &self,
        descriptors: &[PoolDescriptor],
        score:        f64,
        liquidity:    f64,
        volume:       f64,
    ) -> usize {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let mut store = self.store.write().await;
        let mut new_count = 0usize;

        for desc in descriptors {
            let entry = store.entry(desc.address).or_insert_with(|| {
                new_count += 1;
                PoolRecord {
                    address:       format!("{:?}", desc.address),
                    token0:        format!("{:?}", desc.token0),
                    token1:        format!("{:?}", desc.token1),
                    dex_type:      desc.dex_type as u8,
                    fee:           desc.fee,
                    score,
                    first_seen:    now,
                    last_seen:     now,
                    liquidity_usd: liquidity,
                    volume_24h:    volume,
                }
            });
            // Update mutable fields
            entry.last_seen    = now;
            entry.score        = score.max(entry.score);
            entry.liquidity_usd = liquidity;
            entry.volume_24h   = volume;
        }

        new_count
    }

    /// Convert all stored records into PoolDescriptors for seeding the PoolCache.
    pub async fn to_descriptors(&self) -> Vec<PoolDescriptor> {
        let store = self.store.read().await;
        store.values()
            .filter_map(|r| {
                let address = Address::from_str(&r.address).ok()?;
                let token0  = Address::from_str(&r.token0).ok()?;
                let token1  = Address::from_str(&r.token1).ok()?;
                let dex_type = match r.dex_type {
                    0 => DexType::UniswapV2,
                    1 => DexType::UniswapV3,
                    2 => DexType::SushiSwap,
                    _ => return None,
                };
                Some(PoolDescriptor { address, token0, token1, dex_type, fee: r.fee })
            })
            .collect()
    }

    /// Total number of records in the registry.
    pub async fn count(&self) -> usize {
        self.store.read().await.len()
    }

    /// Remove records that haven't been seen in more than `max_age_secs`.
    /// Call periodically to prune dead/migrated pools.
    pub async fn prune_stale(&self, max_age_secs: u64) -> usize {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let mut store = self.store.write().await;
        let before = store.len();
        store.retain(|_, r| now.saturating_sub(r.last_seen) < max_age_secs);
        let pruned = before - store.len();

        if pruned > 0 {
            tracing::info!(pruned, "PoolRegistry: pruned stale pools");
        }
        pruned
    }
}
