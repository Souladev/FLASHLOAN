// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

interface IERC20 {
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
    function balanceOf(address account) external view returns (uint256);
}

interface IWETH {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

// ── Aave V3 ─────────────────────────────────────────────────────────────

interface IAavePool {
    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16 referralCode
    ) external;
}

// ── UniswapX ────────────────────────────────────────────────────────────

struct SignedOrder {
    bytes order;
    bytes signature;
}

struct Input {
    address token;
    uint256 amount;
    uint256 maxAmount;
}

struct Output {
    address token;
    uint256 amount;
    address recipient;
}

struct ResolvedOrder {
    Input[] inputs;
    Output[] outputs;
    address swapper;
    uint256 hash;
}

interface IReactor {
    function executeWithCallback(
        SignedOrder calldata order,
        bytes calldata callbackData
    ) external;
}

// ── SolverExecutor ──────────────────────────────────────────────────────

contract SolverExecutor {
    address private immutable owner;
    IAavePool private immutable aavePool;
    IWETH    private immutable weth;

    uint8 private constant DEX_UNIV2  = 0;
    uint8 private constant DEX_UNIV3  = 1;
    uint8 private constant DEX_SUSHI  = 2;

    struct SolSwapStep {
        address pool;
        address tokenIn;
        address tokenOut;
        uint8   dexType;
        uint24  fee;
        uint256 amountIn;
    }

    struct CallbackData {
        SolSwapStep[] route;
    }

    constructor(address _aavePool, address _weth) {
        owner = msg.sender;
        aavePool = IAavePool(_aavePool);
        weth = IWETH(_weth);
    }

    modifier onlyOwner() {
        require(msg.sender == owner, "Not owner");
        _;
    }

    modifier onlyAavePool() {
        require(msg.sender == address(aavePool), "Not Aave Pool");
        _;
    }

    // ── Direct execution entrypoint ────────────────────────────────────────

    function fill(
        address reactor,
        bytes calldata encodedOrder,
        bytes calldata signature,
        SolSwapStep[] calldata route
    ) external onlyOwner {
        SignedOrder memory order = SignedOrder({
            order: encodedOrder,
            signature: signature
        });

        bytes memory callbackData = abi.encode(CallbackData({ route: route }));

        IReactor(reactor).executeWithCallback(order, callbackData);
        
        // After execution, profit stays in the contract
    }

    /// @notice Fill a UniswapX intent and pay the block builder from the profit.
    ///         This enables gasPrice=0 bundle submission — the wallet needs ZERO ETH.
    ///
    ///         Flow:
    ///           1. Execute the fill (Reactor delivers token_in, we swap, profit stays here)
    ///           2. Convert `bribeAmount` of WETH profit to ETH
    ///           3. Transfer ETH to block.coinbase (builder bribe)
    ///
    /// @param reactor      The UniswapX Reactor address
    /// @param encodedOrder ABI-encoded order data
    /// @param signature    Signer's EIP-712 signature
    /// @param route        Swap steps to execute
    /// @param bribeAmount  WETH amount to unwrap and pay to coinbase
    /// @param bribeRoute   Swap steps to convert profit to WETH
    function fillAndBribe(
        address reactor,
        bytes calldata encodedOrder,
        bytes calldata signature,
        SolSwapStep[] calldata route,
        uint256 bribeAmount,
        SolSwapStep[] calldata bribeRoute
    ) external onlyOwner {
        SignedOrder memory order = SignedOrder({
            order: encodedOrder,
            signature: signature
        });

        bytes memory callbackData = abi.encode(CallbackData({ route: route }));

        IReactor(reactor).executeWithCallback(order, callbackData);

        // If profit is not in WETH, we may need to swap it to WETH first
        if (bribeRoute.length > 0) {
            uint256 amountToSwap = IERC20(bribeRoute[0].tokenIn).balanceOf(address(this));
            for (uint256 i = 0; i < bribeRoute.length; i++) {
                amountToSwap = _executeSwap(bribeRoute[i], amountToSwap);
            }
        }

        // Pay builder bribe from WETH profit
        if (bribeAmount > 0) {
            uint256 wethBal = weth.balanceOf(address(this));
            if (bribeAmount > wethBal) bribeAmount = wethBal;
            if (bribeAmount > 0) {
                weth.withdraw(bribeAmount);
                assembly {
                    let ok := call(gas(), coinbase(), bribeAmount, 0, 0, 0, 0)
                    // Don't revert if coinbase bribe fails — still keep the profit
                }
            }
        }
    }

    // ── Flashloan execution entrypoint ──────────────────────────────────────

    function executeOperation(
        address asset,
        uint256 amount,
        uint256 premium,
        address initiator,
        bytes calldata params
    ) external onlyAavePool returns (bool) {
        require(initiator == owner, "Untrusted initiator");

        bytes4 selector = bytes4(params[:4]);
        if (selector == this.fill.selector) {
            (
                address reactor,
                bytes memory encodedOrder,
                bytes memory signature,
                SolSwapStep[] memory route
            ) = abi.decode(params[4:], (address, bytes, bytes, SolSwapStep[]));

            SignedOrder memory order = SignedOrder({
                order: encodedOrder,
                signature: signature
            });

            bytes memory callbackData = abi.encode(CallbackData({ route: route }));

            // Execute the UniswapX order (which will invoke reactorCallback)
            IReactor(reactor).executeWithCallback(order, callbackData);
        } else if (selector == this.fillAndBribe.selector) {
            (
                address reactor,
                bytes memory encodedOrder,
                bytes memory signature,
                SolSwapStep[] memory route,
                uint256 bribeAmount,
                SolSwapStep[] memory bribeRoute
            ) = abi.decode(params[4:], (address, bytes, bytes, SolSwapStep[], uint256, SolSwapStep[]));

            SignedOrder memory order = SignedOrder({
                order: encodedOrder,
                signature: signature
            });

            bytes memory callbackData = abi.encode(CallbackData({ route: route }));

            // Execute the UniswapX order (which will invoke reactorCallback)
            IReactor(reactor).executeWithCallback(order, callbackData);

            // Swap profit to WETH if needed
            if (bribeRoute.length > 0) {
                uint256 amountToSwap = IERC20(bribeRoute[0].tokenIn).balanceOf(address(this));
                for (uint256 i = 0; i < bribeRoute.length; i++) {
                    amountToSwap = _executeSwap(bribeRoute[i], amountToSwap);
                }
            }

            // Pay builder bribe from WETH profit
            if (bribeAmount > 0) {
                uint256 wethBal = weth.balanceOf(address(this));
                if (bribeAmount > wethBal) bribeAmount = wethBal;
                if (bribeAmount > 0) {
                    weth.withdraw(bribeAmount);
                    assembly {
                        let ok := call(gas(), coinbase(), bribeAmount, 0, 0, 0, 0)
                    }
                }
            }
        } else {
            revert("Invalid selector");
        }

        // Repay flashloan
        uint256 repayAmount;
        unchecked { repayAmount = amount + premium; }
        
        _approve(asset, address(aavePool), repayAmount);

        return true;
    }

    // ── UniswapX Reactor callback ──────────────────────────────────────────

    function reactorCallback(
        ResolvedOrder[] calldata resolvedOrders,
        bytes calldata callbackData
    ) external {
        // The reactor has already transferred the input tokens to this contract.
        // We decode our route, swap the tokens, and approve the reactor to pull the outputs.
        CallbackData memory decoded = abi.decode(callbackData, (CallbackData));
        
        ResolvedOrder calldata order = resolvedOrders[0];
        
        // Execute the swap path
        for (uint256 i = 0; i < decoded.route.length; i++) {
            SolSwapStep memory step = decoded.route[i];
            uint256 stepAmountIn = step.amountIn;
            if (stepAmountIn == 0) {
                stepAmountIn = IERC20(step.tokenIn).balanceOf(address(this));
            }
            _executeSwap(step, stepAmountIn);
        }
        
        // Bug #6 fix: Approve the reactor for ALL outputs (not just outputs[0]).
        // UniswapX orders can have multiple output slots (user output + protocol fee).
        // Failing to approve any output causes the Reactor's transferFrom to revert.
        for (uint256 i = 0; i < order.outputs.length; i++) {
            address tokenOut    = order.outputs[i].token;
            uint256 requiredOut = order.outputs[i].amount;
            
            // Bug #6 fix: Verify we actually hold enough tokens before approving.
            // If the swap produced fewer tokens than required (e.g., due to slippage
            // or inaccurate routing simulation), revert with a descriptive message
            // rather than letting the Reactor revert with an opaque ERC20 error.
            uint256 actualBal = IERC20(tokenOut).balanceOf(address(this));
            require(
                actualBal >= requiredOut,
                "SolverExecutor: insufficient output balance after swap"
            );
            
            _approve(tokenOut, msg.sender, requiredOut);
        }
    }


    // ── Swapping Logic (from ArbitrageExecutor) ────────────────────────────

    function _executeSwap(SolSwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        if (step.dexType == DEX_UNIV2 || step.dexType == DEX_SUSHI) {
            amountOut = _swapV2(step, amountIn);
        } else {
            amountOut = _swapV3(step, amountIn);
        }
    }

    function _swapV2(SolSwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        address pool = step.pool;
        address tokenIn = step.tokenIn;
        uint256 out0;
        uint256 out1;

        assembly {
            let ptr := mload(0x40)
            
            mstore(ptr, 0x0902f1ac00000000000000000000000000000000000000000000000000000000)
            let success := staticcall(gas(), pool, ptr, 0x04, ptr, 0x60)
            if iszero(success) { revert(0, 0) }

            let r0 := mload(ptr)
            let r1 := mload(add(ptr, 0x20))

            mstore(ptr, 0x0dfe168100000000000000000000000000000000000000000000000000000000)
            success := staticcall(gas(), pool, ptr, 0x04, ptr, 0x20)
            if iszero(success) { revert(0, 0) }
            let t0 := mload(ptr)

            let zeroForOne := eq(tokenIn, t0)
            
            let rIn := r1
            let rOut := r0
            if zeroForOne {
                rIn := r0
                rOut := r1
            }

            let fee := mload(add(step, 0x80))
            if iszero(fee) { fee := 3000 } 
            
            let feeMultiplier := sub(1000000, fee)
            let amountInWithFee := mul(amountIn, feeMultiplier)
            let numerator := mul(amountInWithFee, rOut)
            let denominator := add(mul(rIn, 1000000), amountInWithFee)
            amountOut := div(numerator, denominator)

            if zeroForOne { out1 := amountOut }
            if iszero(zeroForOne) { out0 := amountOut }

            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), pool)
            mstore(add(ptr, 0x24), amountIn)
            success := call(gas(), tokenIn, 0, ptr, 0x44, ptr, 0x20)
            if iszero(success) { revert(0, 0) }

            mstore(ptr, 0x022c0d9f00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), out0)
            mstore(add(ptr, 0x24), out1)
            mstore(add(ptr, 0x44), address()) 
            mstore(add(ptr, 0x64), 0x80)      
            mstore(add(ptr, 0x84), 0)         
            success := call(gas(), pool, 0, ptr, 0xa4, 0, 0)
            if iszero(success) { revert(0, 0) }
        }
    }

    function _swapV3(SolSwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        address pool = step.pool;
        address tokenIn = step.tokenIn;
        address tokenOut = step.tokenOut;
        uint24 fee = step.fee;

        assembly {
            let ptr := mload(0x40)
            let zeroForOne := lt(tokenIn, tokenOut)
            
            let sqrtLimit := 1461446703485210103287273052203988822378723970341
            if zeroForOne { sqrtLimit := 4295128740 }

            mstore(ptr, 0x128acb0800000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), address()) 
            mstore(add(ptr, 0x24), zeroForOne)
            mstore(add(ptr, 0x44), amountIn)  
            mstore(add(ptr, 0x64), sqrtLimit)
            
            mstore(add(ptr, 0x84), 0xa0)
            mstore(add(ptr, 0xa4), 0x40)
            mstore(add(ptr, 0xc4), tokenIn)
            mstore(add(ptr, 0xe4), fee)

            let success := call(gas(), pool, 0, ptr, 0x104, ptr, 0x40)
            if iszero(success) { revert(0, 0) }

            let delta0 := mload(ptr)
            let delta1 := mload(add(ptr, 0x20))

            if zeroForOne { amountOut := sub(0, delta1) }
            if iszero(zeroForOne) { amountOut := sub(0, delta0) }
        }
    }

    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) public {
        address tokenIn;
        assembly { tokenIn := calldataload(data.offset) }
        uint256 amountToPay = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
        _transfer(tokenIn, msg.sender, amountToPay);
    }
    
    function algebraSwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        uniswapV3SwapCallback(amount0Delta, amount1Delta, data);
    }

    // ── Utilities ──────────────────────────────────────────────────────────

    function _transfer(address token, address to, uint256 amount) internal {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), to)
            mstore(add(ptr, 0x24), amount)
            let success := call(gas(), token, 0, ptr, 0x44, ptr, 0x20)
            if iszero(success) { revert(0, 0) }
        }
    }

    function _approve(address token, address spender, uint256 amount) internal {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, 0x095ea7b300000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), spender)
            mstore(add(ptr, 0x24), amount)
            let success := call(gas(), token, 0, ptr, 0x44, ptr, 0x20)
            if iszero(success) { revert(0, 0) }
        }
    }

    function withdraw(address token) external onlyOwner {
        if (token == address(0)) {
            (bool ok,) = payable(owner).call{value: address(this).balance}("");
            require(ok, "ETH transfer failed");
        } else {
            uint256 bal = IERC20(token).balanceOf(address(this));
            require(bal > 0, "No balance");
            _transfer(token, owner, bal);
        }
    }

    receive() external payable {}
}
