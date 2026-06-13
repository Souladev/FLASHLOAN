use alloy::primitives::{Address, address};
use crate::types::{PoolDescriptor, DexType};

/// Holds the list of targeted established niche/meme coins for arbitrage
pub struct TargetToken {
    pub symbol: &'static str,
    pub address: Address,
}

pub fn get_ethereum_targets() -> Vec<TargetToken> {
    vec![
        TargetToken { symbol: "WETH", address: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2") },
        TargetToken { symbol: "USDC", address: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48") },
        TargetToken { symbol: "PEPE", address: address!("6982508145454Ce325dDbE47a25d4ec3d2311933") },
        TargetToken { symbol: "SHIB", address: address!("95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE") },
        TargetToken { symbol: "FLOKI", address: address!("cf0C122c6b73ff809C693CE761E35AE6a877546C") },
        TargetToken { symbol: "MOG", address: address!("aaeE1A9723aaDB7afA2810263653A34bA2C21C7a") },
    ]
}

pub fn get_base_targets() -> Vec<TargetToken> {
    vec![
        TargetToken { symbol: "WETH", address: address!("4200000000000000000000000000000000000006") },
        TargetToken { symbol: "USDbC", address: address!("d9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA") },
        TargetToken { symbol: "BRETT", address: address!("532f27101965dd16442E59d40670FaF5eBB142E4") },
        TargetToken { symbol: "DEGEN", address: address!("4ed4E862860beD51a9570b96d89aF5E1B0Efefed") },
        TargetToken { symbol: "TOSHI", address: address!("AC1Bd2486aAf3B5C0fc3Fd868558b082a531B2B4") },
    ]
}

pub fn get_arbitrum_targets() -> Vec<TargetToken> {
    vec![
        TargetToken { symbol: "WETH", address: address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1") },
        TargetToken { symbol: "USDC", address: address!("af88d065e77c8cC2239327C5EDb3A432268e5831") },
        TargetToken { symbol: "MAGIC", address: address!("539bdE0d7Dbd336b79148AA742883198BBF60342") },
        TargetToken { symbol: "GMX", address: address!("fc5A1A6EB076a2C7aD06eD22C90d7E710E35ad0a") },
        TargetToken { symbol: "ADOGE", address: address!("339C9aBB98f4e24D73bc068E13180eb743c683b5") },
    ]
}

/// Helper function to dynamically map targets into pools. 
/// In a fully optimized bot, this would use the Uniswap V2/V3 Factory to resolve all permutations
/// of pool addresses for the target list automatically instead of hardcoding them.
/// For now, we will return an empty list and assume the crawler populates it.
pub fn load_target_pools() -> Vec<PoolDescriptor> {
    let network_val = std::env::var("TARGET_NETWORK").unwrap_or_else(|_| "NOT_SET".to_string());
    tracing::info!("load_target_pools: TARGET_NETWORK={}", network_val);
    
    if let Ok(network) = std::env::var("TARGET_NETWORK") {
        if network.to_lowercase() == "ethereum" {
            return crate::types::mainnet_pools();
        } else if network.to_lowercase() == "arbitrum" {
            return crate::types::arbitrum_pools();
        }
    }
    // Default to Base if not specified
    crate::types::base_pools()
}
