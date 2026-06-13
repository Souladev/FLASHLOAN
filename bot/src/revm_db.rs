//! revm database backends.
//!
//! Two implementations are provided:
//!
//! ## `RpcDb`
//! A minimal read-only database that fetches missing state from an Alloy RPC
//! provider. Used as a fallback when the in-memory cache has a miss.
//!
//! ## `CachedRevmDb`
//! A **high-performance, pre-warmed** database backed by two `DashMap`s:
//! - `accounts` — pre-loaded at startup by `pool_monitor` with all known pool
//!   and token contract bytecode + account info.
//! - `storage`  — kept in sync with every `pool_updated` event so that
//!   `reserve0 / reserve1 / sqrtPriceX96` are always fresh in memory.
//!
//! Simulation latency with `RpcDb`  : ~50–200 ms (live RPC round-trip)
//! Simulation latency with `CachedRevmDb`: ~100 µs  (in-memory DashMap lookup)
//!
//! `CachedRevmDb` implements `DatabaseCommit` so that sequential simulations
//! (e.g. buy-then-sell probes in `token_classifier`) apply state changes
//! to the same in-memory database without going back to the network.

use alloy::{
    primitives::{Address, B256, U256},
    providers::Provider,
    pubsub::PubSubFrontend,
};
use dashmap::DashMap;
use revm::{
    primitives::{AccountInfo, Bytecode},
    Database, DatabaseCommit,
};
use std::sync::Arc;

// ════════════════════════════════════════════════════════════════════════════
//  RpcDb — legacy RPC-backed database (used as fallback)
// ════════════════════════════════════════════════════════════════════════════

/// A simple revm `Database` that fetches missing state from the Alloy RPC provider.
pub struct RpcDb<P> {
    pub provider: Arc<P>,
}

impl<P> RpcDb<P> {
    pub fn new(provider: Arc<P>) -> Self {
        Self { provider }
    }
}

impl<P> Database for RpcDb<P>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    type Error = anyhow::Error;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        let provider = self.provider.clone();
        let (nonce, balance, code) = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                let n = provider.get_transaction_count(address).await.unwrap_or(0);
                let b = provider.get_balance(address).await.unwrap_or(U256::ZERO);
                let c = provider.get_code_at(address).await.unwrap_or_default();
                (n, b, c)
            })
        });

        Ok(Some(AccountInfo {
            balance,
            nonce,
            code_hash: revm::primitives::KECCAK_EMPTY,
            code: Some(Bytecode::new_raw(code.into())),
        }))
    }

    fn code_by_hash(&mut self, _code_hash: B256) -> Result<Bytecode, Self::Error> {
        Ok(Bytecode::new())
    }

    fn storage(&mut self, address: Address, index: U256) -> Result<U256, Self::Error> {
        let provider = self.provider.clone();
        let val = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                provider.get_storage_at(address, index).await.unwrap_or_default()
            })
        });
        Ok(val)
    }

    fn block_hash(&mut self, _number: u64) -> Result<B256, Self::Error> {
        Ok(B256::ZERO)
    }
}

// ════════════════════════════════════════════════════════════════════════════
//  CachedRevmDb — pre-warmed in-memory database
// ════════════════════════════════════════════════════════════════════════════

/// An in-memory revm database with RPC fallback for cache misses.
///
/// This is the primary database for all hot-path simulations. It is shared
/// across the main thread and background classification tasks via `Arc<DashMap>`.
///
/// `clone_for_read()` returns a snapshot handle that shares the same underlying
/// maps — zero-copy, just an `Arc` clone.
///
/// `clone_for_commit()` returns a handle that, when `DatabaseCommit::commit()`
/// is called, writes state changes back into the shared maps. This enables
/// sequential simulations (e.g. buy → hold → sell) to see each other's effects.
pub struct CachedRevmDb<P> {
    /// Account info + bytecode, keyed by address.
    pub accounts: Arc<DashMap<Address, AccountInfo>>,
    /// Storage slots, keyed by (address, slot_index).
    pub storage:  Arc<DashMap<(Address, U256), U256>>,
    /// RPC fallback for addresses not in the cache.
    pub provider: Arc<P>,
}

// Manual Clone impl — avoids the implicit `P: Clone` bound that `#[derive(Clone)]` injects.
// All fields are `Arc<...>`, so cloning is a cheap reference count bump.
impl<P> Clone for CachedRevmDb<P> {
    fn clone(&self) -> Self {
        Self {
            accounts: Arc::clone(&self.accounts),
            storage:  Arc::clone(&self.storage),
            provider: Arc::clone(&self.provider),
        }
    }
}

impl<P> CachedRevmDb<P>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    pub fn new(provider: Arc<P>) -> Self {
        Self {
            accounts: Arc::new(DashMap::new()),
            storage:  Arc::new(DashMap::new()),
            provider,
        }
    }

    /// Cheap clone that shares the same in-memory maps (read-only perspective).
    pub fn clone_for_read(&self) -> Self {
        self.clone()
    }

    /// Cheap clone that shares the same in-memory maps (will write on commit).
    pub fn clone_for_commit(&self) -> Self {
        self.clone()
    }

    /// Pre-warm the account cache for a given address by fetching its info
    /// from the RPC provider. Called by `pool_monitor` at startup for all
    /// known pool and token contracts.
    pub async fn prefetch_account(&self, address: Address) {
        if self.accounts.contains_key(&address) {
            return;
        }
        let provider = self.provider.clone();
        let result = async {
            let nonce   = provider.get_transaction_count(address).await.unwrap_or(0);
            let balance = provider.get_balance(address).await.unwrap_or(U256::ZERO);
            let code    = provider.get_code_at(address).await.unwrap_or_default();
            AccountInfo {
                balance,
                nonce,
                code_hash: revm::primitives::KECCAK_EMPTY,
                code: Some(Bytecode::new_raw(code.into())),
            }
        }
        .await;
        self.accounts.insert(address, result);
    }

    /// Update a specific storage slot (called on every `pool_updated` event
    /// to keep reserve / sqrtPrice slots fresh without a full refetch).
    pub fn update_storage(&self, address: Address, slot: U256, value: U256) {
        self.storage.insert((address, slot), value);
    }
}

// ── Database trait impl ──────────────────────────────────────────────────────

impl<P> Database for CachedRevmDb<P>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    type Error = anyhow::Error;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        // Fast path: cache hit
        if let Some(info) = self.accounts.get(&address) {
            return Ok(Some(info.clone()));
        }
        // Slow path: RPC fetch + populate cache
        let provider = self.provider.clone();
        let info = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                let nonce   = provider.get_transaction_count(address).await.unwrap_or(0);
                let balance = provider.get_balance(address).await.unwrap_or(U256::ZERO);
                let code    = provider.get_code_at(address).await.unwrap_or_default();
                AccountInfo {
                    balance,
                    nonce,
                    code_hash: revm::primitives::KECCAK_EMPTY,
                    code: Some(Bytecode::new_raw(code.into())),
                }
            })
        });
        self.accounts.insert(address, info.clone());
        Ok(Some(info))
    }

    fn code_by_hash(&mut self, _code_hash: B256) -> Result<Bytecode, Self::Error> {
        Ok(Bytecode::new())
    }

    fn storage(&mut self, address: Address, index: U256) -> Result<U256, Self::Error> {
        // Fast path: cache hit
        if let Some(v) = self.storage.get(&(address, index)) {
            return Ok(*v);
        }
        // Slow path: RPC fetch + populate cache
        let provider = self.provider.clone();
        let val = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                provider.get_storage_at(address, index).await.unwrap_or_default()
            })
        });
        self.storage.insert((address, index), val);
        Ok(val)
    }

    fn block_hash(&mut self, _number: u64) -> Result<B256, Self::Error> {
        Ok(B256::ZERO)
    }
}

// ── DatabaseCommit impl ──────────────────────────────────────────────────────

impl<P> DatabaseCommit for CachedRevmDb<P>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    fn commit(&mut self, changes: revm::primitives::EvmState) {
        for (addr, account) in changes {
            // Update account info
            self.accounts.insert(
                addr,
                AccountInfo {
                    balance:   account.info.balance,
                    nonce:     account.info.nonce,
                    code_hash: account.info.code_hash,
                    code:      account.info.code.clone(),
                },
            );
            // Update dirty storage slots
            for (slot, sv) in &account.storage {
                self.storage.insert((addr, *slot), sv.present_value());
            }
        }
    }
}
