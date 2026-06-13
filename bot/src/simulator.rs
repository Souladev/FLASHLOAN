//! Transaction simulation via eth_call.
//!
//! Before submitting any bundle we dry-run the `executeArb` call
//! against a pending block state.  If the simulation reverts we
//! discard the opportunity — zero gas spent.

use crate::types::ArbOpportunity;
use alloy::{
    primitives::{Address, Bytes, Uint, U256},
    providers::Provider,
    pubsub::PubSubFrontend,
    rpc::types::{BlockId, BlockNumberOrTag, TransactionRequest},
    sol,
    sol_types::SolCall,
};



use anyhow::{Context, Result};
use std::sync::Arc;
use crate::revm_db::RpcDb;
use revm::{
    primitives::{ExecutionResult, TransactTo, TxEnv},
    Evm,
};


// ════════════════════════════════════════════════════════════════════════
//  Solidity bindings — mirrors ArbitrageExecutor.sol structs
// ════════════════════════════════════════════════════════════════════════

sol! {
    struct SwapStep {
        address pool;
        address tokenIn;
        address tokenOut;
        uint8   dexType;
        uint24  fee;
    }

    struct ArbParams {
        SwapStep[] steps;
        uint256    amountIn;
        uint256    minNetProfit;
        uint256    bribePercent;
        uint8      provider;
    }

    function executeArb(ArbParams calldata params) external;
}

// ════════════════════════════════════════════════════════════════════════
//  Result type
// ════════════════════════════════════════════════════════════════════════

pub struct SimResult {
    pub gas_used:      u64,
    pub calldata:      Bytes,
}

// ════════════════════════════════════════════════════════════════════════
//  Simulation
// ════════════════════════════════════════════════════════════════════════

/// Encode the `executeArb` calldata for a given opportunity.
pub fn encode_calldata(opp: &ArbOpportunity) -> Bytes {
    let steps: Vec<SwapStep> = opp
        .steps
        .iter()
        .map(|s| SwapStep {
            pool:     s.pool,
            tokenIn:  s.token_in,
            tokenOut: s.token_out,
            dexType:  s.dex_type,
            fee:      Uint::<24, 1>::from(s.fee),
        })

        .collect();

    let params = ArbParams {
        steps:        steps,
        amountIn:     opp.flashloan_amount,
        minNetProfit: opp.min_net_profit_wei,
        bribePercent: U256::from(opp.bribe_percent),
        provider:     opp.provider,
    };

    let call = executeArbCall { params };
    Bytes::from(call.abi_encode())
}

/// Simulate the arb call via `eth_call` against `pending` block.
///
/// Returns Ok(SimResult) if the call does not revert, or an error
/// describing the revert reason.
pub async fn simulate<'a, P>(
    provider:     Arc<P>,
    opp:          &'a ArbOpportunity,
    arb_contract: Address,
    bot_wallet:   Address,
) -> Result<SimResult>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    let calldata = encode_calldata(opp);

    // V3 Local Simulation via revm
    let db = RpcDb::new(provider.clone());
    let mut evm = Evm::builder()
        .with_db(db)
        .modify_tx_env(|tx| {
            tx.caller = bot_wallet.into();
            tx.transact_to = TransactTo::Call(arb_contract.into());
            tx.data = calldata.clone().into();
        })
        .build();

    let result = tokio::task::block_in_place(|| {
        evm.transact().map_err(|e| anyhow::anyhow!("Revm error: {:?}", e))
    })?.result;

    let gas_used = match result {
        ExecutionResult::Success { gas_used, .. } => gas_used,
        ExecutionResult::Revert { output, .. } => {
            anyhow::bail!("Simulation reverted: {:?}", output);
        }
        ExecutionResult::Halt { reason, .. } => {
            anyhow::bail!("Simulation halted: {:?}", reason);
        }
    };

    tracing::debug!(
        gas_estimate = gas_used,
        calldata_len = calldata.len(),
        "Local Revm Simulation passed"
    );

    Ok(SimResult {
        gas_used,
        calldata,
    })
}
