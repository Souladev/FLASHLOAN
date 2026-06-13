use alloy::primitives::{Address, U256};
use super::models::{MarginalPrice, PoolModel};

#[derive(Debug, Clone)]
pub enum RoutingError {
    InsufficientLiquidity { max_fillable: U256 },
}

/// Solves the optimal trade split across multiple parallel pools for a single pair.
pub struct WaterFillingSolver {
    pub pools: Vec<(Address, PoolModel)>,
}

impl WaterFillingSolver {
    pub fn new(pools: Vec<(Address, PoolModel)>) -> Self {
        Self { pools }
    }

    /// Finds the optimal split of `total_amount_in` across `pools` to maximize output.
    pub fn solve(&self, total_amount_in: U256, token_in: Address, token_out: Address) -> Result<Vec<(Address, U256)>, RoutingError> {
        if self.pools.is_empty() {
            return Err(RoutingError::InsufficientLiquidity { max_fillable: U256::ZERO });
        }

        // 1. Find max_lambda across all pools
        let mut max_lambda = U256::ZERO;
        for (_, pool) in &self.pools {
            let spot = pool.spot_price(token_in, token_out);
            if spot > max_lambda {
                max_lambda = spot;
            }
        }

        if max_lambda.is_zero() {
            return Err(RoutingError::InsufficientLiquidity { max_fillable: U256::ZERO });
        }

        // 2. Binary search over Q128 lambda bounds.
        // lambda goes from 0 to max_lambda (actually spot prices are higher numbers for better prices,
        // we want marginal price to decrease as we trade).
        let mut lambda_hi = max_lambda;
        let mut lambda_lo = U256::ZERO;
        
        let mut _best_allocations = vec![U256::ZERO; self.pools.len()];
        let mut _total_absorbed_at_lo = U256::ZERO;
        
        // Binary search loop
        for _ in 0..64 {
            let mid = (lambda_lo + lambda_hi) / U256::from(2);
            
            let mut total_absorbed = U256::ZERO;
            let mut current_allocations = Vec::with_capacity(self.pools.len());
            
            for (_, pool) in &self.pools {
                let absorbed = pool.amount_in_for_lambda(mid, token_in, token_out);
                total_absorbed += absorbed;
                current_allocations.push(absorbed);
            }
            
            // As lambda decreases, total_absorbed increases (worse marginal price allows more input).
            if total_absorbed >= total_amount_in {
                lambda_lo = mid; // We can absorb it at this or a higher lambda
                _best_allocations = current_allocations;
                _total_absorbed_at_lo = total_absorbed;
            } else {
                lambda_hi = mid;
            }
        }

        // Check if even the worst lambda (0) can't absorb it
        let mut max_capacity = U256::ZERO;
        for (_, pool) in &self.pools {
            max_capacity += pool.amount_in_for_lambda(U256::ZERO, token_in, token_out);
        }
        if max_capacity < total_amount_in {
            return Err(RoutingError::InsufficientLiquidity { max_fillable: max_capacity });
        }

        // We use lambda_hi allocations to ensure we don't over-allocate, since lambda_lo
        // overshot `total_amount_in` or exactly hit it. Wait, if total_absorbed >= total_amount_in,
        // lambda_lo is the lower price (more absorbed). We should allocate according to lambda_hi 
        // to strictly under-allocate, then dump residual.
        
        let mut final_allocations = vec![U256::ZERO; self.pools.len()];
        let mut sum_allocated = U256::ZERO;
        let mut largest_idx = 0;
        let mut largest_alloc = U256::ZERO;

        for (i, (_, pool)) in self.pools.iter().enumerate() {
            let alloc = pool.amount_in_for_lambda(lambda_hi, token_in, token_out);
            final_allocations[i] = alloc;
            sum_allocated += alloc;
            if alloc > largest_alloc {
                largest_alloc = alloc;
                largest_idx = i;
            }
        }

        // Dump residual
        let residual = total_amount_in.saturating_sub(sum_allocated);
        final_allocations[largest_idx] += residual;

        let result = self.pools.iter()
            .zip(final_allocations.into_iter())
            .map(|((addr, _), alloc)| (*addr, alloc))
            .collect();

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, U256};
    use crate::types::{V2State, DexType};

    #[test]
    fn test_water_filling_solver_basic() {
        let token_a: Address = "0x0000000000000000000000000000000000000001".parse().unwrap();
        let token_b: Address = "0x0000000000000000000000000000000000000002".parse().unwrap();

        let pool1 = V2State {
            pool: Address::ZERO,
            token0: token_a,
            token1: token_b,
            reserve0: 10_000_000,
            reserve1: 20_000_000,
            fee_num: 997,
            fee_denom: 1000,
            dex_type: DexType::UniswapV2,
        };

        let pool2 = V2State {
            pool: "0x0000000000000000000000000000000000000003".parse().unwrap(),
            token0: token_a,
            token1: token_b,
            reserve0: 100_000_000,
            reserve1: 150_000_000,
            fee_num: 997,
            fee_denom: 1000,
            dex_type: DexType::SushiSwap,
        };

        let solver = WaterFillingSolver::new(vec![
            (pool1.pool, PoolModel::UniswapV2(pool1)),
            (pool2.pool, PoolModel::UniswapV2(pool2)),
        ]);

        let amount_in = U256::from(5_000_000u128);
        let result = solver.solve(amount_in, token_a, token_b).unwrap();
        
        let sum_in: U256 = result.iter().map(|(_, a)| *a).sum();
        assert_eq!(sum_in, amount_in, "Total allocated amount must match input exactly");
        assert!(result[0].1 > U256::ZERO, "Pool 1 should get some allocation");
        assert!(result[1].1 > U256::ZERO, "Pool 2 should get some allocation");
    }
}
