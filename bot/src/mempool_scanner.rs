//! Mempool Scanner for identifying sandwichable transactions.
//! Connects via IPC to a local node (Geth/Erigon/Reth) to stream pending transactions.

use alloy::{
    primitives::Address,
    providers::{Provider, ProviderBuilder},
    transports::ipc::IpcConnect,
    network::TransactionResponse,
    consensus::Transaction,
};
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::sync::mpsc;
use futures_util::StreamExt;

/// Represents a detected sandwichable transaction
#[derive(Debug, Clone)]
pub struct PendingSwapTx {
    pub hash: alloy::primitives::B256,
    pub router: Address,
    pub data: Vec<u8>,
    pub gas_price: u128,
}

pub async fn start_scanner(
    url: &str,
    target_routers: Vec<Address>,
    opp_tx: mpsc::Sender<PendingSwapTx>,
) -> Result<()> {
    tracing::info!("Starting mempool scanner on {}...", url);
    
    if url.ends_with(".ipc") {
        let ipc = alloy::transports::ipc::IpcConnect::new(url.to_string());
        let provider = ProviderBuilder::new()
            .on_ipc(ipc)
            .await
            .context("Failed to connect IPC provider")?;
            
        let provider = Arc::new(provider);
        let sub = provider.subscribe_full_pending_transactions().await?;
        let mut stream = sub.into_stream();
        
        tracing::info!("IPC Mempool scanner started. Listening for full pending TXs...");
        
        tokio::spawn(async move {
            while let Some(tx) = stream.next().await {
                if let Some(to) = tx.to() {
                    if target_routers.contains(&to) {
                        let swap_tx = PendingSwapTx {
                            hash: tx.tx_hash(),
                            router: to,
                            data: tx.input().to_vec(),
                            gas_price: TransactionResponse::max_fee_per_gas(&tx)
                                .unwrap_or(TransactionResponse::gas_price(&tx).unwrap_or_default()),
                        };
                        let _ = opp_tx.send(swap_tx).await;
                    }
                }
            }
        });
    } else if url.starts_with("ws") {
        let ws = alloy::transports::ws::WsConnect::new(url.to_string());
        let provider = ProviderBuilder::new()
            .on_ws(ws)
            .await
            .context("Failed to connect WS provider")?;
            
        let provider = Arc::new(provider);
        let sub = provider.subscribe_pending_transactions().await?;
        let mut stream = sub.into_stream();
        
        tracing::info!("WS Mempool scanner started. Listening for pending hashes...");
        
        tokio::spawn(async move {
            while let Some(hash) = stream.next().await {
                if let Ok(Some(tx)) = provider.get_transaction_by_hash(hash).await {
                    if let Some(to) = tx.to() {
                        if target_routers.contains(&to) {
                            let swap_tx = PendingSwapTx {
                                hash: tx.tx_hash(),
                                router: to,
                                data: tx.input().to_vec(),
                                gas_price: TransactionResponse::max_fee_per_gas(&tx)
                                    .unwrap_or(TransactionResponse::gas_price(&tx).unwrap_or_default()),
                            };
                            let _ = opp_tx.send(swap_tx).await;
                        }
                    }
                }
            }
        });
    } else {
        anyhow::bail!("Unsupported mempool URL format (must be .ipc or wss://)");
    }
    
    Ok(())
}
