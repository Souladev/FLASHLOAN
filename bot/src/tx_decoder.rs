//! Transaction decoder for identifying victim swap params from mempool calldata.

use alloy::primitives::{Address, U256};
use crate::types::DexType;
use alloy::sol_types::SolInterface;

alloy::sol! {
    #[sol(abi)]
    interface IUniswapV2Router {
        function swapExactTokensForTokens(
            uint256 amountIn,
            uint256 amountOutMin,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external returns (uint256[] memory amounts);

        function swapTokensForExactTokens(
            uint256 amountOut,
            uint256 amountInMax,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external returns (uint256[] memory amounts);

        function swapExactETHForTokens(
            uint256 amountOutMin,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external payable returns (uint256[] memory amounts);

        function swapTokensForExactETH(
            uint256 amountOut,
            uint256 amountInMax,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external returns (uint256[] memory amounts);

        function swapExactTokensForETH(
            uint256 amountIn,
            uint256 amountOutMin,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external returns (uint256[] memory amounts);

        function swapETHForExactTokens(
            uint256 amountOut,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external payable returns (uint256[] memory amounts);
    }

    #[sol(abi)]
    interface IUniswapV3Router {
        struct ExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint24 fee;
            address recipient;
            uint256 deadline;
            uint256 amountIn;
            uint256 amountOutMin;
            uint160 sqrtPriceLimitX96;
        }

        struct ExactInputParams {
            bytes path;
            address recipient;
            uint256 deadline;
            uint256 amountIn;
            uint256 amountOutMin;
        }

        struct ExactOutputSingleParams {
            address tokenIn;
            address tokenOut;
            uint24 fee;
            address recipient;
            uint256 deadline;
            uint256 amountOut;
            uint256 amountInMax;
            uint160 sqrtPriceLimitX96;
        }

        struct ExactOutputParams {
            bytes path;
            address recipient;
            uint256 deadline;
            uint256 amountOut;
            uint256 amountInMax;
        }

        function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
        function exactInput(ExactInputParams calldata params) external payable returns (uint256 amountOut);
        function exactOutputSingle(ExactOutputSingleParams calldata params) external payable returns (uint256 amountOut);
        function exactOutput(ExactOutputParams calldata params) external payable returns (uint256 amountOut);
        function multicall(bytes[] calldata data) external payable returns (bytes[] memory results);
        function multicall(uint256 deadline, bytes[] calldata data) external payable returns (bytes[] memory results);
    }

    #[sol(abi)]
    interface IOneInchRouter {
        struct SwapDescription {
            address srcToken;
            address dstToken;
            address payable srcReceiver;
            address payable dstReceiver;
            uint256 amount;
            uint256 minReturnAmount;
            uint256 flags;
        }

        function swap(
            address executor,
            SwapDescription calldata desc,
            bytes calldata permit,
            bytes calldata data
        ) external payable returns (uint256 returnAmount, uint256 spentAmount);

        function unoswap(
            address srcToken,
            uint256 amount,
            uint256 minReturn,
            uint256[] calldata pools
        ) external payable returns (uint256 returnAmount);

        function unoswapTo(
            address payable recipient,
            address srcToken,
            uint256 amount,
            uint256 minReturn,
            uint256[] calldata pools
        ) external payable returns (uint256 returnAmount);

        function uniswapV3Swap(
            uint256 amount,
            uint256 minReturn,
            uint256[] calldata pools
        ) external payable returns (uint256 returnAmount);
    }

    #[sol(abi)]
    interface IZeroXRouter {
        struct Transformation {
            uint32 deploymentNonce;
            bytes data;
        }
        function transformERC20(
            address inputToken,
            address outputToken,
            uint256 inputTokenAmount,
            uint256 minOutputTokenAmount,
            Transformation[] calldata transformations
        ) external payable returns (uint256 outputTokenAmount);
    }
}

#[derive(Debug, Clone)]
pub struct DecodedSwap {
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub amount_out_min: U256,
    pub path: Vec<Address>,
    pub dex_type: DexType,
}

/// Helper to decode Uniswap V3 path encoding
pub fn decode_v3_path(path: &[u8]) -> Option<(Address, Address, Vec<Address>)> {
    if path.len() < 43 {
        return None;
    }
    let mut tokens = Vec::new();
    let mut i = 0;
    while i + 20 <= path.len() {
        let addr = Address::from_slice(&path[i..i+20]);
        tokens.push(addr);
        i += 23; // 20 bytes for address + 3 bytes for fee tier
    }
    if i - 3 + 20 == path.len() {
        let addr = Address::from_slice(&path[i-3..path.len()]);
        if tokens.last() != Some(&addr) {
            tokens.push(addr);
        }
    }
    if tokens.len() >= 2 {
        let token_in = tokens[0];
        let token_out = *tokens.last().unwrap();
        Some((token_in, token_out, tokens))
    } else {
        None
    }
}

pub fn decode_tx_data(data: &[u8]) -> Option<DecodedSwap> {
    if data.len() < 4 {
        return None;
    }

    // Try V2 Router Calls
    if let Ok(call) = IUniswapV2Router::IUniswapV2RouterCalls::abi_decode(data, true) {
        match call {
            IUniswapV2Router::IUniswapV2RouterCalls::swapExactTokensForTokens(c) => {
                if c.path.len() >= 2 {
                    return Some(DecodedSwap {
                        token_in: c.path[0],
                        token_out: *c.path.last().unwrap(),
                        amount_in: c.amountIn,
                        amount_out_min: c.amountOutMin,
                        path: c.path,
                        dex_type: DexType::UniswapV2,
                    });
                }
            }
            IUniswapV2Router::IUniswapV2RouterCalls::swapTokensForExactTokens(c) => {
                if c.path.len() >= 2 {
                    return Some(DecodedSwap {
                        token_in: c.path[0],
                        token_out: *c.path.last().unwrap(),
                        amount_in: c.amountInMax,
                        amount_out_min: c.amountOut,
                        path: c.path,
                        dex_type: DexType::UniswapV2,
                    });
                }
            }
            IUniswapV2Router::IUniswapV2RouterCalls::swapExactETHForTokens(c) => {
                let weth = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
                if c.path.len() >= 2 {
                    return Some(DecodedSwap {
                        token_in: weth,
                        token_out: *c.path.last().unwrap(),
                        amount_in: U256::ZERO,
                        amount_out_min: c.amountOutMin,
                        path: c.path,
                        dex_type: DexType::UniswapV2,
                    });
                }
            }
            IUniswapV2Router::IUniswapV2RouterCalls::swapTokensForExactETH(c) => {
                if c.path.len() >= 2 {
                    return Some(DecodedSwap {
                        token_in: c.path[0],
                        token_out: *c.path.last().unwrap(),
                        amount_in: c.amountInMax,
                        amount_out_min: c.amountOut,
                        path: c.path,
                        dex_type: DexType::UniswapV2,
                    });
                }
            }
            IUniswapV2Router::IUniswapV2RouterCalls::swapExactTokensForETH(c) => {
                if c.path.len() >= 2 {
                    return Some(DecodedSwap {
                        token_in: c.path[0],
                        token_out: *c.path.last().unwrap(),
                        amount_in: c.amountIn,
                        amount_out_min: c.amountOutMin,
                        path: c.path,
                        dex_type: DexType::UniswapV2,
                    });
                }
            }
            IUniswapV2Router::IUniswapV2RouterCalls::swapETHForExactTokens(c) => {
                let weth = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
                if c.path.len() >= 2 {
                    return Some(DecodedSwap {
                        token_in: weth,
                        token_out: *c.path.last().unwrap(),
                        amount_in: U256::ZERO,
                        amount_out_min: c.amountOut,
                        path: c.path,
                        dex_type: DexType::UniswapV2,
                    });
                }
            }
        }
    }

    // Try V3 Router Calls
    if let Ok(call) = IUniswapV3Router::IUniswapV3RouterCalls::abi_decode(data, true) {
        match call {
            IUniswapV3Router::IUniswapV3RouterCalls::exactInputSingle(c) => {
                return Some(DecodedSwap {
                    token_in: c.params.tokenIn,
                    token_out: c.params.tokenOut,
                    amount_in: c.params.amountIn,
                    amount_out_min: c.params.amountOutMin,
                    path: vec![c.params.tokenIn, c.params.tokenOut],
                    dex_type: DexType::UniswapV3,
                });
            }
            IUniswapV3Router::IUniswapV3RouterCalls::exactInput(c) => {
                if let Some((t_in, t_out, path)) = decode_v3_path(&c.params.path) {
                    return Some(DecodedSwap {
                        token_in: t_in,
                        token_out: t_out,
                        amount_in: c.params.amountIn,
                        amount_out_min: c.params.amountOutMin,
                        path,
                        dex_type: DexType::UniswapV3,
                    });
                }
            }
            IUniswapV3Router::IUniswapV3RouterCalls::exactOutputSingle(c) => {
                return Some(DecodedSwap {
                    token_in: c.params.tokenIn,
                    token_out: c.params.tokenOut,
                    amount_in: c.params.amountInMax,
                    amount_out_min: c.params.amountOut,
                    path: vec![c.params.tokenIn, c.params.tokenOut],
                    dex_type: DexType::UniswapV3,
                });
            }
            IUniswapV3Router::IUniswapV3RouterCalls::exactOutput(c) => {
                if let Some((t_out, t_in, mut path)) = decode_v3_path(&c.params.path) {
                    path.reverse();
                    return Some(DecodedSwap {
                        token_in: t_in,
                        token_out: t_out,
                        amount_in: c.params.amountInMax,
                        amount_out_min: c.params.amountOut,
                        path,
                        dex_type: DexType::UniswapV3,
                    });
                }
            }
            IUniswapV3Router::IUniswapV3RouterCalls::multicall_0(c) => {
                for sub_data in &c.data {
                    if let Some(swap) = decode_tx_data(sub_data) {
                        return Some(swap);
                    }
                }
            }
            IUniswapV3Router::IUniswapV3RouterCalls::multicall_1(c) => {
                for sub_data in &c.data {
                    if let Some(swap) = decode_tx_data(sub_data) {
                        return Some(swap);
                    }
                }
            }
        }
    }

    // Try 1inch Router Calls
    if let Ok(call) = IOneInchRouter::IOneInchRouterCalls::abi_decode(data, true) {
        match call {
            IOneInchRouter::IOneInchRouterCalls::swap(c) => {
                return Some(DecodedSwap {
                    token_in: c.desc.srcToken,
                    token_out: c.desc.dstToken,
                    amount_in: c.desc.amount,
                    amount_out_min: c.desc.minReturnAmount,
                    path: vec![c.desc.srcToken, c.desc.dstToken],
                    dex_type: DexType::UniswapV2,
                });
            }
            IOneInchRouter::IOneInchRouterCalls::unoswap(c) => {
                return Some(DecodedSwap {
                    token_in: c.srcToken,
                    token_out: Address::ZERO,
                    amount_in: c.amount,
                    amount_out_min: c.minReturn,
                    path: vec![c.srcToken],
                    dex_type: DexType::UniswapV2,
                });
            }
            IOneInchRouter::IOneInchRouterCalls::unoswapTo(c) => {
                return Some(DecodedSwap {
                    token_in: c.srcToken,
                    token_out: Address::ZERO,
                    amount_in: c.amount,
                    amount_out_min: c.minReturn,
                    path: vec![c.srcToken],
                    dex_type: DexType::UniswapV2,
                });
            }
            IOneInchRouter::IOneInchRouterCalls::uniswapV3Swap(c) => {
                return Some(DecodedSwap {
                    token_in: Address::ZERO,
                    token_out: Address::ZERO,
                    amount_in: c.amount,
                    amount_out_min: c.minReturn,
                    path: vec![],
                    dex_type: DexType::UniswapV3,
                });
            }
        }
    }

    // Try 0x Exchange Proxy Calls
    if let Ok(call) = IZeroXRouter::IZeroXRouterCalls::abi_decode(data, true) {
        match call {
            IZeroXRouter::IZeroXRouterCalls::transformERC20(c) => {
                return Some(DecodedSwap {
                    token_in: c.inputToken,
                    token_out: c.outputToken,
                    amount_in: c.inputTokenAmount,
                    amount_out_min: c.minOutputTokenAmount,
                    path: vec![c.inputToken, c.outputToken],
                    dex_type: DexType::UniswapV2,
                });
            }
        }
    }

    None
}
