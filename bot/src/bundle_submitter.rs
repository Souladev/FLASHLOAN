//! Bundle submitter — broadcasts signed MEV bundles to multiple builders in parallel.
//!
//! Builders targeted simultaneously:
//!   • Flashbots relay    (https://relay.flashbots.net)
//!   • Titan Builder      (https://rpc.titanbuilder.xyz)
//!   • BeaverBuild        (https://rpc.beaverbuild.org)
//!   • rsync-builder      (https://rsync-builder.xyz)
//!   • BuildAI            (https://buildai.net)
//!   • Builder0x69        (https://builder0x69.io)
//!   • Blocknative        (https://api.blocknative.com/v1/auction)
//!
//! Authentication:
//!   X-Flashbots-Signature: <address>:<eth_sign(keccak256(body))>
//!   The signing key is a throwaway auth key — NOT the trading wallet.
//!
//! Bundle expiry:
//!   maxBlockNumber = current_block + 5  (5-block window ≈ 60s for reliable inclusion)

use crate::{config::Config, simulator::SimResult, types::ArbOpportunity};
use alloy::{
    eips::eip2718::Encodable2718,
    network::{EthereumWallet, NetworkWallet, TransactionBuilder},
    primitives::{keccak256, Address},
    providers::Provider,
    pubsub::PubSubFrontend,
    rpc::types::TransactionRequest,
    signers::{local::PrivateKeySigner, SignerSync},
};

use anyhow::{Context, Result};
use serde_json::json;
use std::sync::Arc;
use std::collections::VecDeque;
use std::sync::Mutex;

// ════════════════════════════════════════════════════════════════════════
//  Builder endpoints
// ════════════════════════════════════════════════════════════════════════

const BUILDERS: &[(&str, &str)] = &[
    ("Flashbots",   "https://relay.flashbots.net"),
    ("Titan",       "https://rpc.titanbuilder.xyz"),
    ("BeaverBuild", "https://rpc.beaverbuild.org"),
    ("rsync",       "https://rsync-builder.xyz"),
    ("BuildAI",     "https://buildai.net"),
    ("Builder0x69", "https://builder0x69.io"),
    ("Blocknative", "https://api.blocknative.com/v1/auction"),
];

// ════════════════════════════════════════════════════════════════════════
//  Submitter
// ════════════════════════════════════════════════════════════════════════

pub struct BundleSubmitter {
    http:              reqwest::Client,
    auth_signer:       PrivateKeySigner, // throwaway key — Flashbots auth only
    bot_wallet:        EthereumWallet,   // hot wallet that signs the actual txs
    arb_contract:      Address,          // ArbitrageExecutor (flashloan arb)
    sandwich_contract: Address,          // SandwichExecutor  (sandwich MEV)
    rpc_http_url:      String,           // Alchemy/Infura HTTP RPC for fetching raw victim txs
}

impl BundleSubmitter {
    pub fn new(config: &Config) -> Result<Self> {
        let auth_signer: PrivateKeySigner = config
            .flashbots_auth_key
            .trim()
            .parse()
            .map_err(|e| {
                tracing::warn!("Failed to parse FLASHBOTS_AUTH_KEY: {}", e);
                e
            })
            .unwrap_or_else(|_| PrivateKeySigner::random());

        let bot_signer: PrivateKeySigner = config
            .private_key
            .trim()
            .parse()
            .map_err(|e| anyhow::anyhow!("Failed to parse PRIVATE_KEY in BundleSubmitter: '{}', Error: {}", config.private_key, e))?;

        let bot_wallet = EthereumWallet::from(bot_signer);

        let arb_contract: Address = if config.arb_contract.is_empty() {
            Address::ZERO
        } else {
            config.arb_contract.trim().parse()
                .map_err(|e| anyhow::anyhow!("Failed to parse ARB_CONTRACT in BundleSubmitter: '{}', Error: {}", config.arb_contract, e))?
        };

        let sandwich_contract: Address = if config.sandwich_contract.is_empty() {
            Address::ZERO
        } else {
            config.sandwich_contract.trim().parse()
                .map_err(|e| anyhow::anyhow!("Failed to parse SANDWICH_CONTRACT in BundleSubmitter: '{}', Error: {}", config.sandwich_contract, e))?
        };

        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()?;

        let rpc_http_url = config.rpc_http_url.clone();

        Ok(Self { http, auth_signer, bot_wallet, arb_contract, sandwich_contract, rpc_http_url })
    }

    /// Build, sign, and broadcast the bundle to all builders in parallel.
    pub async fn submit<P>(
        &self,
        provider:      Arc<P>,
        opp:           &ArbOpportunity,
        sim:           &SimResult,
        gas_price_wei: u128,
    ) -> Result<alloy::primitives::TxHash>
    where
        P: Provider<PubSubFrontend> + Send + Sync,
    {
        let current_block = provider.get_block_number().await?;
        let target_block  = current_block + 1;
        let max_block     = current_block + 5; // 5-block window for reliable inclusion

        // ── Build the signed raw transaction ─────────────────────────────
        let raw_tx = self
            .build_signed_tx(provider.clone(), sim, gas_price_wei)
            .await?;

        let tx_hash = keccak256(&raw_tx);
        let raw_hex = format!("0x{}", hex::encode(&raw_tx));

        // ── Construct the bundle payload ──────────────────────────────────
        let bundle_body = json!({
            "jsonrpc": "2.0",
            "id":      1,
            "method":  "eth_sendBundle",
            "params": [{
                "txs":              [raw_hex],
                "blockNumber":      format!("0x{target_block:x}"),
                "maxBlockNumber":   format!("0x{max_block:x}"),
                "revertingTxHashes": []
            }]
        });

        let body_str = bundle_body.to_string();

        // ── Broadcast to all builders in parallel ─────────────────────────
        let tasks: Vec<_> = BUILDERS
            .iter()
            .map(|(name, url)| {
                let client   = self.http.clone();
                let auth_sig = self.flashbots_signature(&body_str);
                let url      = url.to_string();
                let name     = name.to_string();
                let body     = body_str.clone();

                tokio::spawn(async move {
                    let result = client
                        .post(&url)
                        .header("Content-Type", "application/json")
                        .header("X-Flashbots-Signature", auth_sig)
                        .body(body)
                        .send()
                        .await;

                    match result {
                        Ok(resp) => {
                            let status = resp.status();
                            let text   = resp.text().await.unwrap_or_default();
                            if status.is_success() {
                                tracing::info!(builder = %name, "Bundle accepted ✓");
                            } else {
                                tracing::warn!(builder = %name, %status, %text, "Bundle rejected");
                            }
                        }
                        Err(e) => {
                            tracing::warn!(builder = %name, error = %e, "HTTP error sending bundle");
                        }
                    }
                })
            })
            .collect();

        // Wait for all broadcasts (hard timeout — never block the main loop)
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            futures::future::join_all(tasks),
        )
        .await;

        tracing::info!(
            target_block,
            loan_amount = %opp.flashloan_amount,
            net_profit  = %opp.min_net_profit_wei,
            builders    = BUILDERS.len(),
            "Bundle broadcast"
        );

        Ok(tx_hash)
    }

    /// Wrap a raw transaction as a 1-tx eth_sendBundle and broadcast to all builders.
    ///
    /// Used by Engine III (Solver) for flashloan-amplified fills.
    /// By using eth_sendBundle instead of eth_sendRawTransaction:
    ///   • The hot wallet does NOT need ETH for gas — bribe is paid from profit
    ///     inside the contract via `block.coinbase.transfer(bribeAmount)`.
    ///   • Front-running is impossible — UniswapX orders are EIP-712 signed to
    ///     our SolverExecutor, so no one else can replicate the fill.
    ///   • Bundle is broadcast to ALL builders simultaneously (Bug #1 fix).
    pub async fn send_raw_tx<P>(
        &self,
        provider:      Arc<P>,
        to:            alloy::primitives::Address,
        calldata:      alloy::primitives::Bytes,
        gas_price_wei: u128,
        gas_limit:     u64,
        value:         alloy::primitives::U256,
        max_priority_fee_per_gas: u128,
    ) -> anyhow::Result<alloy::primitives::TxHash>
    where
        P: Provider<PubSubFrontend> + Send + Sync,
    {
        let bot_address = self.bot_wallet.default_signer().address();
        let nonce    = provider.get_transaction_count(bot_address).await?;
        let chain_id = provider.get_chain_id().await?;

        // max_fee = base_fee + priority_fee
        // NOTE: The wallet does not need to hold ETH to cover this — the Flashbots
        // relay accepts 0-gas bundles when the bribe is paid via block.coinbase inside
        // the contract. The max_fee is set to prevent mempool rejection on non-bundle paths.
        let max_fee: u128 = gas_price_wei.saturating_add(max_priority_fee_per_gas);

        let tx = TransactionRequest::default()
            .to(to)
            .input(calldata.into())
            .nonce(nonce)
            .gas_limit(gas_limit)
            .max_fee_per_gas(max_fee)
            .max_priority_fee_per_gas(max_priority_fee_per_gas)
            .with_chain_id(chain_id)
            .value(value);

        let unsigned = tx.build_unsigned()
            .context("Failed to build unsigned solver tx")?;

        let signed = <EthereumWallet as NetworkWallet<alloy::network::Ethereum>>::sign_transaction(
            &self.bot_wallet, unsigned
        ).await?;

        let mut buf = Vec::new();
        signed.encode_2718(&mut buf);

        let tx_hash = *signed.tx_hash();
        let raw_hex = format!("0x{}", hex::encode(&buf));

        // ── Submit as eth_sendBundle to ALL builders ───────────────────────
        // This is the same path as submit_solver_bundle() above, ensuring
        // the wallet does NOT need ETH for gas — bribe comes from on-chain profit.
        let current_block = provider.get_block_number().await?;
        let target_block  = current_block + 1;
        let max_block     = current_block + 5; // 5-block window

        let bundle_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id":      1,
            "method":  "eth_sendBundle",
            "params": [{
                "txs":              [raw_hex],
                "blockNumber":      format!("0x{target_block:x}"),
                "maxBlockNumber":   format!("0x{max_block:x}"),
                "revertingTxHashes": []
            }]
        });

        let body_str  = serde_json::to_string(&bundle_body)?;
        let signature = self.flashbots_signature(&body_str);

        tracing::debug!(
            hash         = %tx_hash,
            to           = %to,
            target_block,
            builders     = BUILDERS.len(),
            "🎯 Solver flashloan tx: broadcasting bundle to {} builders", BUILDERS.len()
        );

        let tasks: Vec<_> = BUILDERS
            .iter()
            .map(|&(name, url)| {
                let http = self.http.clone();
                let body = body_str.clone();
                let sig  = signature.clone();
                let name = name.to_string();
                tokio::spawn(async move {
                    let result = http
                        .post(url)
                        .header("Content-Type", "application/json")
                        .header("X-Flashbots-Signature", sig)
                        .body(body)
                        .send()
                        .await;
                    match result {
                        Ok(resp) => {
                            let status    = resp.status();
                            let body_text = resp.text().await.unwrap_or_default();
                            if !status.is_success() {
                                tracing::warn!(builder=%name, %status, response=%body_text,
                                    "⚠️ Flashloan bundle REJECTED by builder (HTTP error)");
                            } else if let Ok(jv) = serde_json::from_str::<serde_json::Value>(&body_text) {
                                if let Some(err_obj) = jv.get("error") {
                                    let msg = err_obj.get("message").and_then(|m| m.as_str()).unwrap_or("unknown");
                                    tracing::warn!(builder=%name, error=%msg,
                                        "⚠️ Flashloan bundle REJECTED by builder (JSON-RPC error)");
                                } else {
                                    tracing::info!(builder=%name, response=%body_text,
                                        "🎯 Flashloan bundle accepted by builder ✓");
                                }
                            } else {
                                tracing::info!(builder=%name, response=%body_text,
                                    "🎯 Flashloan bundle response (non-JSON)");
                            }
                        }
                        Err(e) => tracing::warn!(builder=%name, error=%e,
                            "Flashloan bundle send failed (network error)"),
                    }
                })
            })
            .collect();

        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            futures::future::join_all(tasks),
        ).await;

        Ok(tx_hash)
    }

    // ────────────────────────────────────────────────────────────────────────
    // Sandwich MEV bundle submission
    // ────────────────────────────────────────────────────────────────────────

    /// Build and broadcast a Sandwich bundle:
    ///   [our frontRun TX, victim TX (by hash), our backRun TX]
    ///
    /// Uses `self.sandwich_contract` (SandwichExecutor) as the target,
    /// NOT `arb_contract`. The two are completely isolated.
    ///
    /// Gas limits:
    ///   V2 standard sandwich: 300_000 gas (frontRun 150k + backRun 150k)
    ///   JIT V3 sandwich:      260_000 gas (mint + burn, as per jit_math::JIT_GAS_ESTIMATE)
    pub async fn submit_sandwich_bundle<P>(
        &self,
        provider:          Arc<P>,
        frontrun_calldata: Vec<u8>,
        backrun_calldata:  Vec<u8>,
        victim_tx_hash:    String,   // format: "0x..."
        gas_price_wei:     u128,
        gas_limit_fr:      u64,      // gas limit for frontRun tx
        gas_limit_br:      u64,      // gas limit for backRun tx (includes coinbase bribe)
        gross_profit_wei:  u128,     // for logging
    ) -> Result<(alloy::primitives::TxHash, alloy::primitives::TxHash)>
    where
        P: Provider<PubSubFrontend> + Send + Sync,
    {
        if self.sandwich_contract.is_zero() {
            // Shadow mode: log and skip.
            tracing::info!(gross_profit_wei, victim = %victim_tx_hash, "🥪 SHADOW MODE — skipping bundle submission");
            return Ok((alloy::primitives::TxHash::ZERO, alloy::primitives::TxHash::ZERO));
        }

        // ── 0. Fetch the victim's raw signed transaction ────────────────────
        // Flashbots eth_sendBundle requires ALL entries in "txs" to be raw
        // RLP-encoded signed transaction hex strings. We cannot use {"hash":...}.
        let victim_raw_hex = {
            let payload = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_getRawTransactionByHash",
                "params": [victim_tx_hash.clone()]
            });
            let resp = self.http
                .post(&self.rpc_http_url)
                .header("Content-Type", "application/json")
                .json(&payload)
                .send()
                .await
                .context("Failed to fetch raw victim tx")?;
            let body: serde_json::Value = resp.json().await
                .context("Failed to parse raw victim tx response")?;
            match body.get("result").and_then(|r| r.as_str()) {
                Some(raw) if raw.len() > 2 => raw.to_string(),
                _ => {
                    tracing::warn!(
                        victim = %victim_tx_hash,
                        "🥪 Victim tx no longer in mempool — skipping bundle"
                    );
                    return Err(anyhow::anyhow!("Victim tx not found in mempool"));
                }
            }
        };

        let current_block = provider.get_block_number().await?;
        let target_block  = current_block + 1;
        let max_block     = current_block + 2; // allow 2-block window

        let bot_address = self.bot_wallet.default_signer().address();
        let nonce       = provider.get_transaction_count(bot_address).await?;
        let chain_id    = provider.get_chain_id().await?;

        // EIP-1559 fees: no priority fee needed (bribe goes to coinbase via contract)
        let max_priority_fee_per_gas: u128 = 1_000_000_000; // 1 gwei
        let max_fee_per_gas: u128 = gas_price_wei + max_priority_fee_per_gas;

        // ── 1. FrontRun TX ──────────────────────────────────────────────────
        let fr_req = TransactionRequest::default()
            .to(self.sandwich_contract)          // ← SandwichExecutor, NOT arb_contract
            .input(frontrun_calldata.into())
            .nonce(nonce)
            .gas_limit(gas_limit_fr)
            .max_fee_per_gas(max_fee_per_gas)
            .max_priority_fee_per_gas(max_priority_fee_per_gas)
            .with_chain_id(chain_id);

        let fr_unsigned = fr_req.build_unsigned()?;
        let fr_envelope = <EthereumWallet as NetworkWallet<alloy::network::Ethereum>>::sign_transaction(
            &self.bot_wallet, fr_unsigned
        ).await?;
        let mut fr_raw = vec![];
        fr_envelope.encode_2718(&mut fr_raw);
        let fr_hex = format!("0x{}", hex::encode(&fr_raw));

        // ── 2. BackRun TX ──────────────────────────────────────────────────
        let br_req = TransactionRequest::default()
            .to(self.sandwich_contract)          // ← SandwichExecutor, NOT arb_contract
            .input(backrun_calldata.into())
            .nonce(nonce + 1)                    // sequential nonce
            .gas_limit(gas_limit_br)
            .max_fee_per_gas(max_fee_per_gas)
            .max_priority_fee_per_gas(max_priority_fee_per_gas)
            .with_chain_id(chain_id);

        let br_unsigned = br_req.build_unsigned()?;
        let br_envelope = <EthereumWallet as NetworkWallet<alloy::network::Ethereum>>::sign_transaction(
            &self.bot_wallet, br_unsigned
        ).await?;
        let mut br_raw = vec![];
        br_envelope.encode_2718(&mut br_raw);
        let br_hex = format!("0x{}", hex::encode(&br_raw));

        // ── 3. Assemble bundle: [frontRun, victim(raw tx), backRun] ──────
        // Per Flashbots spec:
        //   - ALL entries in "txs" MUST be raw RLP-encoded hex strings.
        //   - The victim's raw signed tx is fetched from the mempool above.
        //   - "revertingTxHashes" allows the victim to revert without
        //     invalidating the whole bundle.
        let bundle_body = json!({
            "jsonrpc": "2.0",
            "id":      1,
            "method":  "eth_sendBundle",
            "params": [{
                "txs": [
                    fr_hex,
                    victim_raw_hex,
                    br_hex
                ],
                "blockNumber":     format!("0x{target_block:x}"),
                // Allow the victim to revert (they may be sniped by others);
                // our front/back-run txs must always succeed.
                "revertingTxHashes": [victim_tx_hash.clone()]
            }]
        });

        let body_str = bundle_body.to_string();
        tracing::info!(
            target_block,
            gross_profit_wei,
            victim = %victim_tx_hash,
            sandwich_contract = %self.sandwich_contract,
            "🥪 Submitting sandwich bundle to {} builders",
            BUILDERS.len()
        );

        // ── 4. Broadcast to all builders in parallel ───────────────────────
        let tasks: Vec<_> = BUILDERS
            .iter()
            .map(|(name, url)| {
                let client   = self.http.clone();
                let auth_sig = self.flashbots_signature(&body_str);
                let url      = url.to_string();
                let name     = name.to_string();
                let body     = body_str.clone();

                tokio::spawn(async move {
                    let result = client
                        .post(&url)
                        .header("Content-Type", "application/json")
                        .header("X-Flashbots-Signature", auth_sig)
                        .body(body)
                        .send()
                        .await;
                    match result {
                        Ok(resp) => {
                            let status = resp.status();
                            let body_text = resp.text().await.unwrap_or_default();
                            if !status.is_success() {
                                tracing::warn!(builder=%name, status=%status, response=%body_text, "⚠️ Sandwich bundle REJECTED by builder (HTTP error)");
                            } else if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(&body_text) {
                                if let Some(err_obj) = json_val.get("error") {
                                    let msg = err_obj.get("message").and_then(|m| m.as_str()).unwrap_or("unknown");
                                    tracing::warn!(builder=%name, error=%msg, "⚠️ Sandwich bundle REJECTED by builder (JSON-RPC error)");
                                } else {
                                    tracing::info!(builder=%name, response=%body_text, "🥪 Sandwich bundle accepted by builder");
                                }
                            } else {
                                tracing::info!(builder=%name, response=%body_text, "🥪 Sandwich bundle response (non-JSON)");
                            }
                        }
                        Err(e) => tracing::warn!(builder=%name, error=%e, "Sandwich bundle send failed (network error)"),
                    }
                })
            })
            .collect();

        // Wait up to 3 seconds for builder responses before returning hashes.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            futures::future::join_all(tasks),
        ).await;

        let fr_hash = *fr_envelope.tx_hash();
        let br_hash = *br_envelope.tx_hash();
        Ok((fr_hash, br_hash))
    }

    /// Build and broadcast a Solver bundle:
    ///   [our solver TX]
    ///
    /// This uses the Flashbots relay (builder network) to submit our tx.
    /// Because the solver contract now pays the coinbase bribe from profits,
    /// we can use `gas_price_wei = 0`, meaning the wallet needs 0 ETH.
    pub async fn submit_solver_bundle<P>(
        &self,
        provider:          Arc<P>,
        solver_contract:   alloy::primitives::Address,
        solver_calldata:   alloy::primitives::Bytes,
        gas_limit:         u64,
        gross_profit_wei:  u128,
        max_priority_fee_per_gas: u128,
    ) -> anyhow::Result<alloy::primitives::TxHash>
    where
        P: Provider<PubSubFrontend> + Send + Sync,
    {
        let current_block = provider.get_block_number().await?;
        let target_block  = current_block + 1;
        let max_block     = current_block + 5; // Bug #7 fix: 5-block window for reliable inclusion

        let bot_address = self.bot_wallet.default_signer().address();
        let nonce       = provider.get_transaction_count(bot_address).await?;
        let chain_id    = provider.get_chain_id().await?;

        // ── 1. Build & Sign Solver TX (maxFee = baseFee + priorityFee) ───────────────
        let base_fee = provider.get_gas_price().await.unwrap_or(20_000_000_000);
        let max_fee = base_fee.saturating_add(max_priority_fee_per_gas);
        let solver_req = TransactionRequest::default()
            .to(solver_contract)
            .input(solver_calldata.into())
            .nonce(nonce)
            .gas_limit(gas_limit)
            .max_fee_per_gas(max_fee) // Must be >= baseFee to pass EIP-1559 validity
            .max_priority_fee_per_gas(max_priority_fee_per_gas) // Bribe is paid via priority fee tip
            .with_chain_id(chain_id);

        let solver_unsigned = solver_req.build_unsigned()
            .context("Failed to build unsigned solver tx")?;
        
        let solver_signed = <EthereumWallet as NetworkWallet<alloy::network::Ethereum>>::sign_transaction(
            &self.bot_wallet, solver_unsigned
        ).await?;

        let tx_hash = *solver_signed.tx_hash();
        let mut raw = Vec::new();
        solver_signed.encode_2718(&mut raw);
        let tx_hex = format!("0x{}", hex::encode(&raw));

        // ── 3. Assemble 1-tx Bundle for eth_sendBundle ─────────────────────
        //
        // Required fields per Flashbots API spec:
        //   txs              — array of raw signed tx hex strings
        //   blockNumber      — target block (hex)
        //   maxBlockNumber   — auto-expire after 2 blocks
        //   revertingTxHashes — must be present (empty = no reverts allowed)
        let bundle_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id":      1,
            "method":  "eth_sendBundle",
            "params": [{
                "txs":              [tx_hex],
                "blockNumber":      format!("0x{target_block:x}"),
                "maxBlockNumber":   format!("0x{max_block:x}"),
                "revertingTxHashes": []
            }]
        });

        let body_str  = serde_json::to_string(&bundle_body)?;
        let signature = self.flashbots_signature(&body_str);

        // ── 4. Broadcast to Builders ────────────────────────────────────────
        tracing::debug!(
            target_block,
            hash   = %tx_hash,
            profit = gross_profit_wei,
            "🎯 Solver: broadcasting 0-gas bundle to {} builder(s)", BUILDERS.len()
        );

        let tasks: Vec<_> = BUILDERS
            .iter()
            .map(|&(name, url)| {
                let http = self.http.clone();
                let body = body_str.clone();
                let sig  = signature.clone();
                let name = name.to_string();
                tokio::spawn(async move {
                    let result = http
                        .post(url)
                        .header("Content-Type", "application/json")
                        .header("X-Flashbots-Signature", sig)
                        .body(body)
                        .send()
                        .await;

                    match result {
                        Ok(resp) => {
                            let status    = resp.status();
                            let body_text = resp.text().await.unwrap_or_default();
                            if !status.is_success() {
                                tracing::warn!(builder=%name, %status, response=%body_text,
                                    "⚠️ Solver bundle REJECTED by builder (HTTP error)");
                            } else if let Ok(jv) = serde_json::from_str::<serde_json::Value>(&body_text) {
                                if let Some(err_obj) = jv.get("error") {
                                    let msg = err_obj.get("message").and_then(|m| m.as_str()).unwrap_or("unknown");
                                    tracing::warn!(builder=%name, error=%msg,
                                        "⚠️ Solver bundle REJECTED by builder (JSON-RPC error)");
                                } else {
                                    tracing::info!(builder=%name, response=%body_text,
                                        "🎯 Solver bundle accepted by builder ✓");
                                }
                            } else {
                                tracing::info!(builder=%name, response=%body_text,
                                    "🎯 Solver bundle response (non-JSON)");
                            }
                        }
                        Err(e) => tracing::warn!(builder=%name, error=%e,
                            "Solver bundle send failed (network error)"),
                    }
                })
            })
            .collect();

        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            futures::future::join_all(tasks),
        )
        .await;

        Ok(tx_hash)
    }


    // ── Build and sign the EIP-1559 transaction ───────────────────────────

    async fn build_signed_tx<P>(
        &self,
        provider:      Arc<P>,
        sim:           &SimResult,
        gas_price_wei: u128,
    ) -> Result<Vec<u8>>
    where
        P: Provider<PubSubFrontend> + Send + Sync,
    {
        let bot_address = self.bot_wallet.default_signer().address();

        let nonce = provider
            .get_transaction_count(bot_address)
            .await
            .context("Failed to fetch nonce")?;

        let chain_id = provider
            .get_chain_id()
            .await
            .context("Failed to fetch chain ID")?;

        // Keep tip minimal — bribe is paid inside the contract via coinbase.call
        let max_priority_fee_per_gas: u128 = 1_000_000_000; // 1 gwei
        let max_fee_per_gas: u128 = gas_price_wei + max_priority_fee_per_gas;

        // Add 20% buffer to simulated gas
        let gas_limit: u64 = (sim.gas_used * 120) / 100;

        let tx_req = TransactionRequest::default()
            .to(self.arb_contract)
            .input(sim.calldata.clone().into())
            .nonce(nonce)
            .gas_limit(gas_limit)
            .max_fee_per_gas(max_fee_per_gas)
            .max_priority_fee_per_gas(max_priority_fee_per_gas)
            .with_chain_id(chain_id);

        // Build an unsigned typed transaction, then sign with the hot wallet.
        // NetworkWallet::sign_transaction is the correct alloy 0.8 API.
        let unsigned = tx_req
            .build_unsigned()
            .context("Failed to build unsigned tx")?;

        let tx_envelope = <EthereumWallet as NetworkWallet<alloy::network::Ethereum>>::sign_transaction(
            &self.bot_wallet,
            unsigned,
        )
        .await
        .context("Failed to sign tx")?;

        // RLP-encode (EIP-2718 typed envelope)
        let mut raw = vec![];
        tx_envelope.encode_2718(&mut raw);
        Ok(raw)
    }

    // ── Flashbots authentication header ───────────────────────────────────

    /// Compute the `X-Flashbots-Signature` header.
    ///
    /// Spec: eth_sign of keccak256(body) with the auth key.
    /// Format: `<address>:0x<hex_signature>`
    fn flashbots_signature(&self, body: &str) -> String {
        // Flashbots API quirk: It expects the EIP-191 signature over the 
        // 66-character ASCII hex string representation of the keccak256 hash of the JSON body.
        // This is because the original standard was built around ethers.js `wallet.signMessage(id(body))`.
        let payload_hash = alloy::primitives::keccak256(body.as_bytes());
        let hash_hex = format!("0x{}", hex::encode(payload_hash.as_slice()));

        // sign_message_sync will automatically prepend "\x19Ethereum Signed Message:\n66"
        let sig = self.auth_signer
            .sign_message_sync(hash_hex.as_bytes())
            .expect("Flashbots auth signing failed");

        // Flashbots requires standard EIP-191 v values (27 or 28), though it may accept 0/1. 
        // We add 27 just to be perfectly compliant with standard Ethereum message signatures.
        let mut sig_bytes = sig.as_bytes().to_vec();
        if sig_bytes[64] < 27 {
            sig_bytes[64] += 27;
        }

        format!(
            "{}:0x{}",
            self.auth_signer.address(),
            hex::encode(&sig_bytes)
        )
    }
}

// ════════════════════════════════════════════════════════════════════════
//  BribeOracle — adaptive builder bribe engine
// ════════════════════════════════════════════════════════════════════════

/// Sliding-window feedback controller for builder bribe percentages.
///
/// # Algorithm
/// - Tracks the last `WINDOW` bundles and whether each was included in a block.
/// - After each block:
///   - Included: reduce bribe by DECREASE_STEP (minimum = min_percent)
///   - Rejected:  raise bribe by INCREASE_STEP  (maximum = max_percent)
/// - High-profit trades (> 10× min_profit_wei) always bid at max_percent.
///
/// This converges to the minimum bribe needed to reliably win blocks,
/// adapting to real-time builder competition without manual tuning.
pub struct BribeOracle {
    history:      Mutex<VecDeque<BribeRecord>>,
    current_pct:  Mutex<u64>,
    min_percent:  u64,
    max_percent:  u64,
    min_profit_wei: u128,
}

struct BribeRecord {
    block:    u64,
    included: bool,
}

const WINDOW: usize = 20;        // rolling window of recent bundles
const INCREASE_STEP: u64 = 5;   // raise bribe by 5% on rejection
const DECREASE_STEP: u64 = 2;   // lower bribe by 2% on inclusion

impl BribeOracle {
    pub fn new(config: &Config) -> Arc<Self> {
        Arc::new(Self {
            history:        Mutex::new(VecDeque::with_capacity(WINDOW)),
            current_pct:    Mutex::new(config.bribe_percent),
            min_percent:    config.min_bribe_percent,
            max_percent:    config.max_bribe_percent,
            min_profit_wei: config.min_profit_wei,
        })
    }

    /// Record whether our last bundle was included in the target block.
    /// Call this once per attempted sandwich after verifying inclusion.
    pub fn record_outcome(&self, block: u64, included: bool) {
        let mut history = self.history.lock().unwrap();
        let mut pct     = self.current_pct.lock().unwrap();

        if history.len() >= WINDOW {
            history.pop_front();
        }
        history.push_back(BribeRecord { block, included });

        if included {
            *pct = pct.saturating_sub(DECREASE_STEP).max(self.min_percent);
            tracing::debug!(bribe_pct = *pct, "Bundle included ✓ — lowering bribe");
        } else {
            *pct = (*pct + INCREASE_STEP).min(self.max_percent);
            tracing::debug!(bribe_pct = *pct, "Bundle rejected ✗ — raising bribe");
        }
    }

    /// Returns the current optimal bribe percentage for this opportunity.
    ///
    /// High-value trades always get `max_percent` to guarantee inclusion.
    pub fn optimal_bribe_percent(&self, gross_profit_wei: u128) -> u64 {
        // High-profit trades: always bid at ceiling — never optimize, win.
        if gross_profit_wei >= self.min_profit_wei.saturating_mul(10) {
            return self.max_percent;
        }
        *self.current_pct.lock().unwrap()
    }

    /// Compute bribe amount in wei from gross profit and current oracle state.
    pub fn bribe_wei(&self, gross_profit_wei: u128) -> u128 {
        let pct = self.optimal_bribe_percent(gross_profit_wei) as u128;
        gross_profit_wei.saturating_mul(pct) / 100
    }
}

// ════════════════════════════════════════════════════════════════════════
//  sandwich_calldata — ABI encoding for SandwichExecutor.sol
// ════════════════════════════════════════════════════════════════════════
//
//  Pure Rust ABI encoding (no sol! macro). Produces calldata bytes for:
//    frontRunV2 / backRunV2   (V2 standard sandwich)
//    jitFrontRun / jitBackRun (V3 JIT sandwich)
//
//  Selectors computed via keccak256 of the canonical Solidity signature.

pub mod sandwich_calldata {
    use alloy::primitives::Address;

    fn selector(sig: &str) -> [u8; 4] {
        let hash = alloy::primitives::keccak256(sig.as_bytes());
        [hash[0], hash[1], hash[2], hash[3]]
    }

    fn addr_word(a: Address) -> [u8; 32] {
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(a.as_slice());
        w
    }

    fn u256_word(v: u128) -> [u8; 32] {
        let mut w = [0u8; 32];
        w[16..].copy_from_slice(&v.to_be_bytes());
        w
    }

    fn bool_word(b: bool) -> [u8; 32] {
        let mut w = [0u8; 32];
        w[31] = b as u8;
        w
    }

    /// Sign-extend i32 (using lower 3 bytes) into a 32-byte ABI word.
    fn i24_word(v: i32) -> [u8; 32] {
        let sign_byte: u8 = if v < 0 { 0xFF } else { 0x00 };
        let mut w = [sign_byte; 32];
        let bytes = v.to_be_bytes();
        w[29] = bytes[1];
        w[30] = bytes[2];
        w[31] = bytes[3];
        w
    }

    /// frontRunV2(address pair, bool zeroForOne, uint256 amountIn, uint256 amountOut)
    pub fn encode_front_run_v2(
        pair:         Address,
        zero_for_one: bool,
        amount_in:    u128,
        amount_out:   u128,
    ) -> Vec<u8> {
        let mut cd = Vec::with_capacity(4 + 4 * 32);
        cd.extend_from_slice(&selector("frontRunV2(address,bool,uint256,uint256)"));
        cd.extend_from_slice(&addr_word(pair));
        cd.extend_from_slice(&bool_word(zero_for_one));
        cd.extend_from_slice(&u256_word(amount_in));
        cd.extend_from_slice(&u256_word(amount_out));
        cd
    }

    /// backRunV2(address pair, bool zeroForOne, uint256 amountIn, uint256 amountOut, uint256 bribeToCoinbase)
    pub fn encode_back_run_v2(
        pair:              Address,
        zero_for_one:      bool,
        amount_in:         u128,
        amount_out:        u128,
        bribe_to_coinbase: u128,
    ) -> Vec<u8> {
        let mut cd = Vec::with_capacity(4 + 5 * 32);
        cd.extend_from_slice(&selector("backRunV2(address,bool,uint256,uint256,uint256)"));
        cd.extend_from_slice(&addr_word(pair));
        cd.extend_from_slice(&bool_word(zero_for_one));
        cd.extend_from_slice(&u256_word(amount_in));
        cd.extend_from_slice(&u256_word(amount_out));
        cd.extend_from_slice(&u256_word(bribe_to_coinbase));
        cd
    }

    /// jitFrontRun(address v3Pool, int24 tickLower, int24 tickUpper, uint128 liquidity, uint256 amount0Max, uint256 amount1Max)
    pub fn encode_jit_front_run(
        v3_pool:     Address,
        tick_lower:  i32,
        tick_upper:  i32,
        liquidity:   u128,
        amount0_max: u128,
        amount1_max: u128,
    ) -> Vec<u8> {
        let mut cd = Vec::with_capacity(4 + 6 * 32);
        cd.extend_from_slice(&selector("jitFrontRun(address,int24,int24,uint128,uint256,uint256)"));
        cd.extend_from_slice(&addr_word(v3_pool));
        cd.extend_from_slice(&i24_word(tick_lower));
        cd.extend_from_slice(&i24_word(tick_upper));
        cd.extend_from_slice(&u256_word(liquidity));
        cd.extend_from_slice(&u256_word(amount0_max));
        cd.extend_from_slice(&u256_word(amount1_max));
        cd
    }

    /// jitBackRun(address v3Pool, int24 tickLower, int24 tickUpper, uint128 liquidity, uint256 bribeToCoinbase)
    pub fn encode_jit_back_run(
        v3_pool:           Address,
        tick_lower:        i32,
        tick_upper:        i32,
        liquidity:         u128,
        bribe_to_coinbase: u128,
    ) -> Vec<u8> {
        let mut cd = Vec::with_capacity(4 + 5 * 32);
        cd.extend_from_slice(&selector("jitBackRun(address,int24,int24,uint128,uint256)"));
        cd.extend_from_slice(&addr_word(v3_pool));
        cd.extend_from_slice(&i24_word(tick_lower));
        cd.extend_from_slice(&i24_word(tick_upper));
        cd.extend_from_slice(&u256_word(liquidity));
        cd.extend_from_slice(&u256_word(bribe_to_coinbase));
        cd
    }

    // Gas constants (calibrated against SandwichExecutor.sol)
    pub const GAS_LIMIT_V2_FRONT_RUN: u64 = 155_000;
    pub const GAS_LIMIT_V2_BACK_RUN:  u64 = 165_000; // includes coinbase bribe transfer
    pub const GAS_LIMIT_JIT_FRONT:    u64 = 145_000; // V3 mint + uniswapV3MintCallback
    pub const GAS_LIMIT_JIT_BACK:     u64 = 135_000; // V3 burn + collect + coinbase bribe
}