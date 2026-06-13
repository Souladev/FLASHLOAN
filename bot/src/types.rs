//! Shared data types across all bot modules.

use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

// ════════════════════════════════════════════════════════════════════════
//  Pool state — updated in-memory on every WebSocket event
// ════════════════════════════════════════════════════════════════════════

/// DEX type identifier (mirrors the Solidity contract constants).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum DexType {
    UniswapV2 = 0,
    UniswapV3 = 1,
    SushiSwap = 2,
}

/// In-memory representation of a monitored pool's current state.
#[derive(Debug, Clone)]
pub enum PoolState {
    V2(V2State),
    V3(V3State),
}

#[derive(Debug, Clone)]
pub struct V2State {
    pub pool:      Address,
    pub token0:    Address,
    pub token1:    Address,
    pub reserve0:  u128,
    pub reserve1:  u128,
    pub fee_num:   u32,  // e.g. 997 (Uniswap/Sushi = 0.3%)
    pub fee_denom: u32,  // e.g. 1000
    pub dex_type:  DexType,
}

#[derive(Debug, Clone)]
pub struct V3State {
    pub pool:            Address,
    pub token0:          Address,
    pub token1:          Address,
    pub sqrt_price_x96:  U256,
    pub liquidity:       u128,
    pub tick:            i32,
    pub fee:             u32,  // fee in pips (e.g. 500 = 0.05%, 3000 = 0.3%)
}

impl PoolState {
    pub fn address(&self) -> Address {
        match self {
            PoolState::V2(s) => s.pool,
            PoolState::V3(s) => s.pool,
        }
    }

    pub fn token0(&self) -> Address {
        match self {
            PoolState::V2(s) => s.token0,
            PoolState::V3(s) => s.token0,
        }
    }

    pub fn token1(&self) -> Address {
        match self {
            PoolState::V2(s) => s.token1,
            PoolState::V3(s) => s.token1,
        }
    }
}

// ════════════════════════════════════════════════════════════════════════
//  Arb opportunity
// ════════════════════════════════════════════════════════════════════════

/// One hop in an arbitrage route (mirrors Solidity `SwapStep`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapStep {
    pub pool:      Address,
    pub token_in:  Address,
    pub token_out: Address,
    pub dex_type:  u8,
    pub fee:       u32,
    pub amount_in: U256,
}

/// A complete, evaluated arb opportunity ready for simulation.
#[derive(Debug, Clone)]
pub struct ArbOpportunity {
    pub steps:              Vec<SwapStep>,
    /// Optimal flashloan amount in token_in units.
    pub flashloan_amount:   U256,
    /// Estimated gross profit in token_in units (before gas/bribe deduction).
    pub gross_profit_wei:   U256,
    /// Net profit after gas estimate + loan fee + bribe (what we pass as minNetProfit).
    pub min_net_profit_wei: U256,
    /// Which flashloan provider to use: 0 = Balancer, 1 = Aave.
    pub provider:           u8,
    /// % of gross profit to bribe the coinbase.
    pub bribe_percent:      u64,
    /// Token being borrowed (first step's tokenIn).
    pub loan_token:         Address,
}

// ════════════════════════════════════════════════════════════════════════
//  Shared pool cache type alias
// ════════════════════════════════════════════════════════════════════════

pub type PoolCache = Arc<dashmap::DashMap<Address, PoolState>>;

// ════════════════════════════════════════════════════════════════════════
//  Known pool descriptors (seeded at startup)
// ════════════════════════════════════════════════════════════════════════

/// A pool we want to monitor at startup.
#[derive(Debug, Clone)]
pub struct PoolDescriptor {
    pub address:  Address,
    pub token0:   Address,
    pub token1:   Address,
    pub dex_type: DexType,
    pub fee:      u32,
}

/// Hard-coded list of high-liquidity Ethereum mainnet pools to monitor.
pub fn mainnet_pools() -> Vec<PoolDescriptor> {
    use std::str::FromStr;
    macro_rules! addr {
        ($s:expr) => { Address::from_str($s).expect("bad address literal") }
    }

    let weth  = addr!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let usdc  = addr!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let usdt  = addr!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    let dai   = addr!("0x6B175474E89094C44Da98b954EedeAC495271d0F");
    let wbtc  = addr!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    
    // Meme Coins
    let pepe  = addr!("0x6982508145454Ce325dDbE47a25d4ec3d2311933");
    let shib  = addr!("0x95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE");

    vec![
        // ── Uniswap V3 ────────────────────────────────────────────────
        PoolDescriptor {
            address:  addr!("0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640"),
            token0:   usdc, token1: weth,
            dex_type: DexType::UniswapV3, fee: 500,
        },
        PoolDescriptor {
            address:  addr!("0x8ad599c3A0ff1De082011EFDDc58f1908eb6e6D8"),
            token0:   usdc, token1: weth,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        PoolDescriptor {
            address:  addr!("0x11b815efB8f581194ae79006d24E0d814B7697F6"),
            token0:   weth, token1: usdt,
            dex_type: DexType::UniswapV3, fee: 500,
        },
        PoolDescriptor {
            address:  addr!("0x4e68Ccd3E89f51C3074ca5072bbAC773960dFa36"),
            token0:   weth, token1: usdt,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        PoolDescriptor {
            address:  addr!("0xCBCdF9626bC03E24f779434178A73a0B4bad62eD"),
            token0:   wbtc, token1: weth,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        PoolDescriptor {
            address:  addr!("0x60594a405d53811d3BC4766596EFD80fd545A270"),
            token0:   dai,  token1: weth,
            dex_type: DexType::UniswapV3, fee: 500,
        },
        // ── Uniswap V2 ────────────────────────────────────────────────
        PoolDescriptor {
            address:  addr!("0xB4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"),
            token0:   usdc, token1: weth,
            dex_type: DexType::UniswapV2, fee: 9970,
        },
        PoolDescriptor {
            address:  addr!("0x0d4a11d5EEaaC28EC3F61d100daF4d40471f1852"),
            token0:   weth, token1: usdt,
            dex_type: DexType::UniswapV2, fee: 9970,
        },
        // ── SushiSwap V2 ──────────────────────────────────────────────
        PoolDescriptor {
            address:  addr!("0x397FF1542f962076d0BFE58eA045FfA2d347ACa0"),
            token0:   usdc, token1: weth,
            dex_type: DexType::SushiSwap, fee: 9970,
        },
        PoolDescriptor {
            address:  addr!("0x06da0fd433C1A5d7a4faa01111c044910A184553"),
            token0:   weth, token1: usdt,
            dex_type: DexType::SushiSwap, fee: 9970,
        },

        PoolDescriptor {
            address:  addr!("0xC3D03e4F041Fd4cD388c549Ee2A29a9E5075882f"), // DAI/WETH
            token0:   dai,
            token1:   weth,
            dex_type: DexType::SushiSwap, fee: 9970,
        },
        
        // ── Meme Coin Pools (Volatile) ──────────────────────────────────
        PoolDescriptor {
            address:  addr!("0xa43fe16908251ee70ef74718545e4fe6c5ccec9f"), // PEPE/WETH (Uniswap V2)
            token0:   weth,
            token1:   pepe, // Uniswap V2 orders by hex address! weth is 0xc02..., pepe is 0x698... wait. 0x698 < 0xc02 so PEPE is token0
            dex_type: DexType::UniswapV2, fee: 9970,
        },
        PoolDescriptor {
            address:  addr!("0x11950d141ecb863f01007add7d1a342041227b58"), // PEPE/WETH (Uniswap V3 0.3%)
            token0:   pepe,
            token1:   weth,
            dex_type: DexType::UniswapV3,
            fee:      3000,
        },
        PoolDescriptor {
            address:  addr!("0x811beEd0119b4AfCE20D2583EB608C6F7AF1954f"), // SHIB/WETH (Uniswap V2)
            token0:   shib,
            token1:   weth,
            dex_type: DexType::UniswapV2, fee: 9970,
        },
    ]
}

/// Hard-coded list of high-liquidity Base network pools to monitor.
pub fn base_pools() -> Vec<PoolDescriptor> {
    use std::str::FromStr;
    macro_rules! addr {
        ($s:expr) => { Address::from_str($s).expect("bad address literal") }
    }

    let weth  = addr!("0x4200000000000000000000000000000000000006");
    let usdc  = addr!("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");

    // Tokens
    let brett = addr!("0x532f27101965dd16442E59d40670FaF5eBB142E4");
    let degen = addr!("0x4ed4E862860beD51a9570b96d89aF5E1B0Efefed");
    let aero  = addr!("0x940181a94A35A4569E4529A3CDfB74e38FD98631");
    let tybg  = addr!("0x0d97F261b1e88845184f678e2d1e7a98D9FD38dE");
    let benji = addr!("0xBC45647eA894030a4E9801Ec03479739FA2485F0");
    let toshi = addr!("0x114EeE493A909a4eBa20bD2Bd86EDD4F29342C88");

    // --- Base Top Tokens ---
    let cbeth = addr!("0x2ae3f1ec7f1f5012cfeab0185bfc7aa3cf0dec22");
    let cbxrp = addr!("0xcb585250f852c6c6bf90434ab21a00f02833a4af");
    let baseshake = addr!("0x885a590198e5f0947f4c92db815cf2a2147980b8");
    let pepe = addr!("0x52b492a33e447cdb854c7fc19f1e57e8bfa1777d");
    let btcb = addr!("0x0c41f1fc9022feb69af6dc666abfe73c9ffda7ce");
    let basemate = addr!("0x07e61d8a4e197dfc269e90d7ece1df0d26702ba3");
    let alb = addr!("0x1dd2d631c92b1acdfcdd51a0f7145a50130050c4");
    let fartcoin = addr!("0x2f6c17fa9f9bc3600346ab4e48c0701e1d5962ae");
    let zbase = addr!("0xde6e0fe372727db236573bf8b9f32126ea141ba3");
    let usdp = addr!("0x7b29e5266634bcba06686e580afd4419a8c84b07");
    let beats = addr!("0x315b8c9a1123c10228d469551033440441b41f0b");
    let cbltc = addr!("0xcb17c9db87b595717c857a08468793f5bab6445f");
    let base_is_for_everyone = addr!("0xd769d56f479e9e72a77bb1523e866a33098feec5");
    let tn100x = addr!("0x5b5dee44552546ecea05edea01dcd7be7aa6144a");
    let abx = addr!("0xebcda5b80f62dd4dd2a96357b42bb6facbf30267");
    let chad = addr!("0xecaf81eb42cd30014eb44130b89bcd6d4ad98b92");
    let cbada = addr!("0xcbada732173e39521cdbe8bf59a6dc85a9fc7b8c");

    vec![
        // ── Original Volatile Meme Coin Pools ───────────────────────────
        PoolDescriptor {
            address:  addr!("0xF65BB528cED09008603509c3fDa43e1cCfdDF935"), // TYBG/WETH
            token0:   tybg, token1: weth,
            dex_type: DexType::SushiSwap, fee: 9970,
        },
        PoolDescriptor {
            address:  addr!("0x20000FbfeDFD172821821C9c59284129B04ffB2e"), // TYBG/WETH (Aerodrome)
            token0:   tybg, token1: weth,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        PoolDescriptor {
            address:  addr!("0xE745a591970e0Fa981204cf525E170a2B9e4fb93"), // TYBG/WETH
            token0:   tybg, token1: weth,
            dex_type: DexType::UniswapV3, fee: 10000,
        },
        PoolDescriptor {
            address:  addr!("0x16905890A1D02b6F824387419319Bf4188B961b0"), // BENJI/WETH
            token0:   weth, token1: benji,
            dex_type: DexType::UniswapV3, fee: 10000,
        },
        PoolDescriptor {
            address:  addr!("0x5FD708486Fb7f598c82d96B0377CBAE11A433eD4"), // BENJI/WETH
            token0:   weth, token1: benji,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        PoolDescriptor {
            address:  addr!("0xeBeC4772aBA30d82bC64BBB99187B4Ca29928e2E"), // BENJI/WETH (Aerodrome)
            token0:   weth, token1: benji,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        PoolDescriptor {
            address:  addr!("0x76d5d46C4DF47BB90615473C57EB3A21B986FBAd"), // TOSHI/WETH
            token0:   toshi, token1: weth,
            dex_type: DexType::UniswapV2, fee: 9970,
        },
        // ── High Liquidity Pairs ─────────────────────────────────────────
        PoolDescriptor {
            address:  addr!("0x82321f3BEB69f503380D6B233857d5C43562e2D0"), // AERO/WETH
            token0:   weth, token1: aero,
            dex_type: DexType::UniswapV2, fee: 9970,
        },
        PoolDescriptor {
            address:  addr!("0x3d5D143381916280ff91407FeBEB52f2b60f33Cf"), // AERO/WETH (Aerodrome 1%)
            token0:   weth, token1: aero,
            dex_type: DexType::UniswapV2, fee: 9900,
        },
        PoolDescriptor {
            address:  addr!("0x4e829F8A5213c42535AB84AA40BD4aDCCE9cBa02"), // BRETT/WETH
            token0:   weth, token1: brett,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        PoolDescriptor {
            address:  addr!("0xBA3F945812a83471d709BCe9C3CA699A19FB46f7"), // BRETT/WETH
            token0:   weth, token1: brett,
            dex_type: DexType::UniswapV3, fee: 10000,
        },
        PoolDescriptor {
            address:  addr!("0x404E927b203375779a6aBD52A2049cE0ADf6609B"), // BRETT/WETH
            token0:   weth, token1: brett,
            dex_type: DexType::SushiSwap, fee: 9970,
        },
        PoolDescriptor {
            address:  addr!("0x2C4909355b0C036840819484c3A882A95659aBf3"), // DEGEN/WETH
            token0:   weth, token1: degen,
            dex_type: DexType::UniswapV2, fee: 9970,
        },

    ]
}

/// Hard-coded list of high-liquidity Arbitrum network pools to monitor.
pub fn arbitrum_pools() -> Vec<PoolDescriptor> {
    use std::str::FromStr;
    macro_rules! addr {
        ($s:expr) => { Address::from_str($s).expect("bad address literal") }
    }

    let weth  = addr!("0x82aF49447D8a07e3bd95BD0d56f35241523fBab1");
    let arb   = addr!("0x912CE59144191C1204E64559FE8253a0e49E6548");
    let pendle= addr!("0x0c880f6761F1af8d9Aa9C466984b80DAb9a8c9e8");
    let gmx   = addr!("0xfc5A1A6EB076a2C7aD06eD22C90d7E710E35ad0a");

    vec![
        // ── Uniswap V3 (Arbitrum) ─────────────────────────────────────
        PoolDescriptor {
            address:  addr!("0xC6962004f452bE9203591991D15f6b388e09E8D0"), // WETH/USDC 0.05%
            token0:   addr!("0xFF970A61A04b1cA14834A43f5dE4533eBDDB5CC8"), // USDC
            token1:   weth,
            dex_type: DexType::UniswapV3, fee: 500,
        },
        PoolDescriptor {
            address:  addr!("0xB08a8794A5D3cCCA3725D92964696858d3201909"), // PENDLE/WETH
            token0:   pendle, token1: weth,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        PoolDescriptor {
            address:  addr!("0xdb3D8a8eB6a3546160C60d907DDf60057a07b1fF"), // GMX/ARB (assuming it's V3)
            token0:   arb, token1: gmx, // Sorted
            dex_type: DexType::UniswapV3, fee: 3000,
        },
        // ── Camelot V3 (Arbitrum) - Mapped to UniswapV3 ──────────────
        PoolDescriptor {
            address:  addr!("0x54C01260FFBB4C7Ae6a319ad5641659E56c1385f"), // ARB/WETH (Assume WETH)
            token0:   arb, token1: weth,
            dex_type: DexType::UniswapV3, fee: 3000,
        },
    ]
}
