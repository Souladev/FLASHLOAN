//! Solver Executor — submits winning fills on-chain.
//!
//! Execution flow for a UniswapX fill:
//!
//!   1. Build calldata for our SolverExecutor.sol contract.
//!   2. If bid.needs_flashloan: wrap in an Aave V3 flashLoan call.
//!   3. Submit the transaction directly (not as a Flashbots bundle —
//!      UniswapX fills are not MEV-sensitive; the Reactor validates
//!      the signature on-chain, so front-running is impossible).
//!   4. Return the transaction hash for metrics tracking.
//!
//! Note on Flashbots:
//!   Unlike arb/sandwich, solver fills do NOT need Flashbots bundles.
//!   The UniswapX signed order contains an on-chain cryptographic proof
//!   that only the rightful filler can execute it (EIP-712 signature).
//!   A front-runner cannot replicate our call without the fill calldata.
//!   Therefore, we submit directly to the public mempool for speed.

use std::sync::Arc;

use alloy::{
    primitives::{Address, Bytes, TxHash, U256},
    providers::Provider,
    pubsub::PubSubFrontend,
};
use anyhow::Result;

use crate::{
    bundle_submitter::BundleSubmitter,
    config::Config,
};
use super::{
    solver_router::SolverBid,
};

use alloy::sol;
use alloy::sol_types::SolCall;

sol! {
    struct SolSwapStep {
        address pool;
        address tokenIn;
        address tokenOut;
        uint8   dexType;
        uint24  fee;
    }

    interface ISolverExecutor {
        function fill(
            address reactor,
            bytes calldata encodedOrder,
            bytes calldata signature,
            SolSwapStep[] calldata route
        ) external;

        function fillAndBribe(
            address reactor,
            bytes calldata encodedOrder,
            bytes calldata signature,
            SolSwapStep[] calldata route,
            uint256 bribeAmount,
            SolSwapStep[] calldata bribeRoute
        ) external;
    }

    interface IAaveV3Pool {
        function flashLoanSimple(
            address receiverAddress,
            address asset,
            uint256 amount,
            bytes calldata params,
            uint16 referralCode
        ) external;
    }
}

// ── Executor ───────────────────────────────────────────────────────────────

pub struct SolverExecutor<P> {
    provider:   Arc<P>,
    submitter:  Arc<BundleSubmitter>,
    config:     Config,
}

impl<P> Clone for SolverExecutor<P> {
    fn clone(&self) -> Self {
        Self {
            provider:   self.provider.clone(),
            submitter:  self.submitter.clone(),
            config:     self.config.clone(),
        }
    }
}

impl<P> SolverExecutor<P>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    pub fn new(
        provider:  Arc<P>,
        submitter: Arc<BundleSubmitter>,
        config:    Config,
    ) -> Self {
        Self { provider, submitter, config }
    }

    /// Execute the fill on-chain.
    pub async fn execute_fill(&self, bid: &SolverBid) -> Result<TxHash> {
        let solver_contract = self.config.solver_contract.parse::<Address>()
            .map_err(|_| anyhow::anyhow!("SOLVER_CONTRACT not set or invalid"))?;

        // ── Bribe calculation (Bug #5 fix) ────────────────────────────────────
        //
        // `bid.expected_profit` is already in WETH WEI — the router converts
        // all token amounts to WETH-equivalent wei via `token_out_to_wei()`.
        //
        // We pay 90% of profit as a bribe to the block builder (via block.coinbase).
        // This is the primary incentive for builders to include our bundle over
        // competing transactions.
        //
        // Minimum bribe: 0.00005 ETH. Below this, builders ignore the bundle.
        let min_bribe_wei: u128 = 50_000_000_000_000; // 0.00005 ETH
        let bribe_pct    = 99u128;
        let gross_bribe  = (bid.expected_profit * bribe_pct) / 100;
        let bribe_amount = gross_bribe.max(min_bribe_wei);

        // Skip if the total profit can't even cover the minimum bribe.
        // Submitting an underfunded bundle wastes a builder slot and burns nonce.
        if bid.expected_profit < min_bribe_wei {
            return Err(anyhow::anyhow!(
                "Profit {} wei is below minimum bribe threshold {} wei — skipping fill",
                bid.expected_profit, min_bribe_wei
            ));
        }


        // ── Select execution path ──────────────────────────────────────────
        if bid.needs_flashloan {
            // Encode the inner call to fillAndBribe()
            let inner_calldata = self.encode_fill_calldata(bid, U256::from(bribe_amount));
            self.execute_with_flashloan(bid, inner_calldata, solver_contract, bribe_amount).await
        } else {
            self.execute_direct(bid, solver_contract, bribe_amount).await
        }
    }

    /// Direct fill: no flashloan. We receive token_in from Reactor callback
    /// and swap it in-place.
    ///
    /// Submission path: 0-gas transaction via Flashbots eth_sendBundle.
    ///
    /// Why NOT Flashbots Protect / public mempool:
    ///   - Those paths require the wallet to have ETH to pay gas.
    ///   - We want ZERO upfront capital: the bribe comes from WETH profit
    ///     generated inside the same transaction.
    ///
    /// Why 0-gas bundles are accepted by Flashbots:
    ///   - Flashbots relays accept 0-maxFeePerGas bundles IF the transaction
    ///     pays the builder via `block.coinbase.transfer(bribeAmount)` internally.
    ///   - The payload must include `maxBlockNumber` and `revertingTxHashes: []`.
    ///
    /// Front-running protection:
    ///   - The UniswapX fill order has an EIP-712 signature binding it to our
    ///     SolverExecutor contract. A front-runner cannot replicate the fill.
    async fn execute_direct(
        &self,
        bid:             &SolverBid,
        solver_contract:  Address,
        bribe_amount:    u128,
    ) -> Result<TxHash> {
        let gas_limit = 200_000u64;
        
        // Priority fee is minimal because the bribe is paid on-chain in the contract via block.coinbase
        let max_priority_fee_per_gas = 1_000_000_000u128; // 1 Gwei

        // Encode fillAndBribe calldata (passing the bribe amount to the contract)
        let calldata = self.encode_fill_calldata(bid, U256::from(bribe_amount));

        tracing::debug!(
            contract     = %solver_contract,
            profit       = bid.expected_profit,
            bribe        = bribe_amount,
            priority     = max_priority_fee_per_gas,
            "🎯 Executing direct fill via on-chain coinbase bribe"
        );

        // Submit via eth_sendBundle (paying builder via max_priority_fee_per_gas).
        let tx_hash = self.submitter
            .submit_solver_bundle(
                self.provider.clone(),
                solver_contract,
                calldata,
                gas_limit,
                bid.expected_profit,
                max_priority_fee_per_gas,
            )
            .await?;

        Ok(tx_hash)
    }

    /// Flashloan-amplified fill: borrow intermediate WETH from Aave V3,
    /// execute multi-hop swap, repay loan + 0.05% fee.
    ///
    /// Calls:  AavePool.flashLoan(
    ///             receiverAddress = solver_contract,
    ///             assets          = [weth],
    ///             amounts         = [weth_mid],
    ///             interestRateModes = [0],   // 0 = no debt mode (repay in same tx)
    ///             onBehalfOf      = solver_contract,
    ///             params          = fill_calldata,
    ///             referralCode    = 0
    ///         )
    async fn execute_with_flashloan(
        &self,
        bid:             &SolverBid,
        fill_calldata:   Bytes,
        solver_contract: Address,
        bribe_amount:    u128,
    ) -> Result<TxHash> {
        let aave_pool = if self.config.rpc_ws_url.contains("base") {
            alloy::primitives::address!("A238Dd80C259a72e81d7e4664a9801593F98d1c5")
        } else {
            alloy::primitives::address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2")
        };

        let calldata = encode_aave_flashloan(
            solver_contract,
            bid.flashloan_token,
            bid.flashloan_amount,
            &fill_calldata,
        );

        let gas_price = self.provider
            .get_gas_price()
            .await
            .unwrap_or(1_000_000_000);

        let gas_limit = 350_000u64; // higher for flashloan

        // Capped to 1 Gwei tip because bribe is paid internally on-chain to coinbase
        let max_priority_fee_per_gas = 1_000_000_000u128; // 1 Gwei

        tracing::debug!(
            aave_pool     = %aave_pool,
            flash_token   = %bid.flashloan_token,
            flash_amount  = %bid.flashloan_amount,
            gas_price     = gas_price,
            profit        = bid.expected_profit,
            bribe         = bribe_amount,
            priority      = max_priority_fee_per_gas,
            "Executing flashloan fill with dynamic on-chain bribe and 1 Gwei EIP-1559 tip"
        );

        let tx_hash = self.submitter
            .send_raw_tx(
                self.provider.clone(),
                aave_pool,
                calldata,
                gas_price,
                gas_limit,
                U256::ZERO,
                max_priority_fee_per_gas,
            )
            .await?;

        Ok(tx_hash)
    }

    fn encode_fill_calldata(&self, bid: &SolverBid, bribe_amount: U256) -> Bytes {
        let route = bid.fill_route.iter().map(|s| SolSwapStep {
            pool:     s.pool,
            tokenIn:  s.token_in,
            tokenOut: s.token_out,
            dexType:  s.dex_type as u8,
            fee:      alloy::primitives::Uint::<24, 1>::from(s.fee),
        }).collect::<Vec<_>>();

        let bribe_route = bid.bribe_route.iter().map(|s| SolSwapStep {
            pool:     s.pool,
            tokenIn:  s.token_in,
            tokenOut: s.token_out,
            dexType:  s.dex_type as u8,
            fee:      alloy::primitives::Uint::<24, 1>::from(s.fee),
        }).collect::<Vec<_>>();

        if bribe_amount > U256::ZERO {
            let call = ISolverExecutor::fillAndBribeCall {
                reactor:      bid.intent.reactor,
                encodedOrder: bid.intent.encoded_order.clone(),
                signature:    bid.intent.signature.clone(),
                route,
                bribeAmount:  bribe_amount,
                bribeRoute:   bribe_route,
            };
            Bytes::from(call.abi_encode())
        } else {
            let call = ISolverExecutor::fillCall {
                reactor:      bid.intent.reactor,
                encodedOrder: bid.intent.encoded_order.clone(),
                signature:    bid.intent.signature.clone(),
                route,
            };
            Bytes::from(call.abi_encode())
        }
    }
}

// ── ABI encoding helpers ───────────────────────────────────────────────────

fn encode_fill_direct(
    _encoded_order: &Bytes,
    _signature:     &Bytes,
    _reactor:       &Address,
    _route:         &[crate::types::SwapStep],
) -> Bytes {
    unreachable!("Handled by encode_fill_calldata")
}

fn encode_aave_flashloan(
    receiver:     Address,
    asset:        Address,
    amount:       U256,
    params:       &Bytes,
) -> Bytes {
    let call = IAaveV3Pool::flashLoanSimpleCall {
        receiverAddress: receiver,
        asset,
        amount,
        params: params.clone(),
        referralCode: 0,
    };
    Bytes::from(call.abi_encode())
}

use crate::solver::engine::Executor;
use crate::solver::SolverAction;
use async_trait::async_trait;

#[async_trait]
impl<P> Executor<SolverAction> for SolverExecutor<P>
where
    P: Provider<PubSubFrontend> + Send + Sync + 'static,
{
    async fn execute(&self, action: SolverAction) -> Result<()> {
        match action {
            SolverAction::SubmitFill(bid) => {
                match self.execute_fill(&bid).await {
                    Ok(tx_hash) => {
                        let raw = format!("Solver: fill submitted order_id={} tx_hash={} profit={}",
                            bid.intent.order_id, tx_hash, bid.expected_profit);
                        tracing::info!(
                            tx_hash  = %tx_hash,
                            order_id = %bid.intent.order_id,
                            profit   = bid.expected_profit,
                            "✅ Solver: fill submitted"
                        );
                        crate::metrics::append_transaction(crate::metrics::TransactionRecord::new_intent_live(
                            &bid.intent.order_id,
                            &tx_hash.to_string(),
                            &format!("{}", bid.intent.token_in),
                            &format!("{}", bid.intent.token_out),
                            bid.expected_profit as i64,
                            bid.fill_route.len() as u32,
                            &raw,
                        ));
                        // In a real metrics implementation we would also spawn the receipt watcher here
                    }
                    Err(e) => {
                        tracing::warn!(
                            error    = %e,
                            order_id = %bid.intent.order_id,
                            "Solver fill failed"
                        );
                    }
                }
            }
            SolverAction::ExecuteArbitrage(opp) => {
                let current_gas = self.provider.get_gas_price().await.unwrap_or(20_000_000_000);
                let calldata = crate::simulator::encode_calldata(&opp);
                let gas_limit = 350_000 + (opp.steps.len() as u64 * 100_000);
                let sim = crate::simulator::SimResult {
                    gas_used: gas_limit,
                    calldata,
                };

                match self.submitter.submit(self.provider.clone(), &opp, &sim, current_gas).await {
                    Ok(tx_hash) => {
                        tracing::info!(
                            tx_hash = %tx_hash,
                            profit  = %opp.min_net_profit_wei,
                            "🎉 Engine III pure arbitrage bundle submitted!"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "❌ Engine III pure arbitrage submission failed");
                    }
                }
            }
        }
        Ok(())
    }
}
