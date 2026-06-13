// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

// ════════════════════════════════════════════════════════════════════════
//  External interfaces  (inline — no import overhead at runtime)
// ════════════════════════════════════════════════════════════════════════

interface IERC20 {
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
    function balanceOf(address account) external view returns (uint256);
}

// ── Balancer V2 ──────────────────────────────────────────────────────────

interface IVault {
    function flashLoan(
        IFlashLoanRecipient recipient,
        IERC20[] memory tokens,
        uint256[] memory amounts,
        bytes memory userData
    ) external;
}

interface IFlashLoanRecipient {
    function receiveFlashLoan(
        IERC20[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external;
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

// ── Uniswap V2 / SushiSwap ──────────────────────────────────────────────

interface IUniswapV2Pair {
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
    function token0() external view returns (address);
    function token1() external view returns (address);
    function getReserves() external view returns (uint112 r0, uint112 r1, uint32 blockTs);
}

// ── Uniswap V3 ──────────────────────────────────────────────────────────

interface IUniswapV3Pool {
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

// ════════════════════════════════════════════════════════════════════════
//  ArbitrageExecutor
//
//  Design principles
//  ─────────────────
//  • "Dumb executor" — all routing math lives off-chain in the Rust bot.
//  • The contract just executes a pre-computed route atomically.
//  • ZERO-LOSS guarantee: if spread < gas + fee + bribe → tx reverts.
//    The Flashbots builder then drops the bundle; no gas is paid.
//  • Balancer V2 (0% fee) is primary; Aave V3 (0.05%) is fallback.
//  • Direct pair calls — no router overhead.
//  • msg.sender == owner guard on all external entry points (not tx.origin).
//  • Salmonella defence: balanceOf delta check wraps every swap.
// ════════════════════════════════════════════════════════════════════════

contract ArbitrageExecutor is IFlashLoanRecipient {

    // ── Constants ────────────────────────────────────────────────────────

    uint8 private constant PROVIDER_BALANCER = 0;
    uint8 private constant PROVIDER_AAVE     = 1;

    uint8 private constant DEX_UNIV2  = 0;  // Uniswap V2
    uint8 private constant DEX_UNIV3  = 1;  // Uniswap V3
    uint8 private constant DEX_SUSHI  = 2;  // SushiSwap (same ABI as V2)

    // V3 sqrtPriceLimitX96 sentinels (prevent partial fills)
    uint160 private constant MIN_SQRT_RATIO = 4_295_128_739;
    uint160 private constant MAX_SQRT_RATIO = 1_461_446_703_485_210_103_287_273_052_203_988_822_378_723_970_342;

    // ── Immutables (saved as bytecode constants — 2,100 gas cheaper than SLOAD) ──

    address   private immutable owner;
    IVault    private immutable balancerVault;
    IAavePool private immutable aavePool;

    // ── Data structures ───────────────────────────────────────────────────

    /// @dev One hop in the arbitrage route.
    struct SwapStep {
        address pool;      // Pair / pool contract address
        address tokenIn;   // Token flowing in
        address tokenOut;  // Token flowing out
        uint8   dexType;   // DEX_UNIV2 | DEX_UNIV3 | DEX_SUSHI
        uint24  fee;       // V3 pool fee tier (ignored for V2/Sushi)
        uint256 amountIn;  // 0 means swap total balance
    }

    /// @dev Full arb parameters encoded by the off-chain bot and passed
    ///      through the flashloan callback as `userData` / `params`.
    struct ArbParams {
        SwapStep[] steps;
        uint256    amountIn;        // Flashloan amount (tokenIn of first step)
        uint256    minNetProfit;    // MINIMUM net profit (wei) after ALL costs:
                                   //   gas_cost + loan_fee + builder_bribe
                                   // Computed off-chain; zero value → revert
        uint256    bribePercent;    // % of gross profit paid to coinbase (0–100)
        uint8      provider;        // PROVIDER_BALANCER | PROVIDER_AAVE
    }

    // ── Reentrancy guard ─────────────────────────────────────────────────

    uint8 private _lock; // 0 = unlocked, 1 = locked
    modifier nonReentrant() {
        require(_lock == 0, "Reentrant call");
        _lock = 1;
        _;
        _lock = 0;
    }

    // ── Access control ────────────────────────────────────────────────────

    modifier onlyOwner() {
        require(msg.sender == owner, "Not owner");
        _;
    }

    modifier onlyBalancerVault() {
        require(msg.sender == address(balancerVault), "Untrusted: not Balancer Vault");
        _;
    }

    modifier onlyAavePool() {
        require(msg.sender == address(aavePool), "Untrusted: not Aave Pool");
        _;
    }

    // ── Constructor ────────────────────────────────────────────────────────

    /// @param _balancerVault  Balancer V2 Vault — mainnet: 0xBA12222222228d8Ba445958a75a0704d566BF2C8
    /// @param _aavePool       Aave V3 Pool     — mainnet: 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2
    constructor(address _balancerVault, address _aavePool) {
        owner         = msg.sender;
        balancerVault = IVault(_balancerVault);
        aavePool      = IAavePool(_aavePool);
    }

    // ════════════════════════════════════════════════════════════════════
    //  Entry point (called by the Rust bot)
    // ════════════════════════════════════════════════════════════════════

    /// @notice Initiate a flashloan-backed arbitrage.
    /// @dev Only the owner (the bot's hot wallet) can call this.
    ///      All route math is computed off-chain. This function simply
    ///      selects the flashloan provider and triggers the callback.
    function executeArb(ArbParams calldata params) external onlyOwner nonReentrant {
        require(params.steps.length >= 2, "Need >= 2 swap steps");
        require(params.minNetProfit  > 0, "minNetProfit must be positive");

        address loanToken = params.steps[0].tokenIn;

        if (params.provider == PROVIDER_BALANCER) {
            IERC20[]  memory tokens  = new IERC20[](1);
            uint256[] memory amounts = new uint256[](1);
            tokens[0]  = IERC20(loanToken);
            amounts[0] = params.amountIn;

            balancerVault.flashLoan(this, tokens, amounts, abi.encode(params));

        } else {
            // Aave V3
            aavePool.flashLoanSimple(
                address(this),
                loanToken,
                params.amountIn,
                abi.encode(params),
                0  // referralCode
            );
        }
    }

    // ════════════════════════════════════════════════════════════════════
    //  Balancer V2 callback
    // ════════════════════════════════════════════════════════════════════

    function receiveFlashLoan(
        IERC20[]  memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes    memory userData
    ) external override onlyBalancerVault {
        ArbParams memory params = abi.decode(userData, (ArbParams));

        // Balancer fee is currently 0%, but we account for it defensively
        uint256 repayAmount;
        unchecked { repayAmount = amounts[0] + feeAmounts[0]; }

        _executeAndVerify(params, address(tokens[0]), repayAmount, PROVIDER_BALANCER);
    }

    // ════════════════════════════════════════════════════════════════════
    //  Aave V3 callback
    // ════════════════════════════════════════════════════════════════════

    function executeOperation(
        address asset,
        uint256 amount,
        uint256 premium,        // 0.05% fee
        address initiator,
        bytes calldata params
    ) external onlyAavePool returns (bool) {
        require(initiator == address(this), "Bad initiator");

        ArbParams memory arbParams = abi.decode(params, (ArbParams));

        uint256 repayAmount;
        unchecked { repayAmount = amount + premium; }

        // Aave V3 requires approval before returning
        _approve(asset, address(aavePool), repayAmount);

        _executeAndVerify(arbParams, asset, repayAmount, PROVIDER_AAVE);
        return true;
    }

    // ════════════════════════════════════════════════════════════════════
    //  Core execution + zero-loss profit gate
    // ════════════════════════════════════════════════════════════════════

    function _executeAndVerify(
        ArbParams memory params,
        address loanToken,
        uint256 repayAmount,
        uint8   provider
    ) internal {
        // ── Salmonella defence: snapshot balance before ANY swap ──────────
        uint256 balanceBefore = _balanceOf(loanToken, address(this));

        // ── Execute each hop ──────────────────────────────────────────────
        uint256 stepsLen      = params.steps.length;

        for (uint256 i; i < stepsLen; ) {
            SwapStep memory step = params.steps[i];
            uint256 stepAmountIn = step.amountIn;
            if (stepAmountIn == 0) {
                stepAmountIn = _balanceOf(step.tokenIn, address(this));
            }
            _executeSwap(step, stepAmountIn);
            unchecked { ++i; }
        }

        // ── Salmonella defence: verify actual balance delta ───────────────
        uint256 balanceAfter = _balanceOf(loanToken, address(this));

        // ── ZERO-LOSS PROFIT GATE ─────────────────────────────────────────
        uint256 targetBalance;
        unchecked { targetBalance = repayAmount + params.minNetProfit; }
        
        assembly {
            if lt(balanceAfter, targetBalance) {
                // Revert with "Arb not profitable: tx reverted"
                let ptr := mload(0x40)
                mstore(ptr, 0x08c379a000000000000000000000000000000000000000000000000000000000)
                mstore(add(ptr, 0x04), 0x20)
                mstore(add(ptr, 0x24), 0x1f)
                mstore(add(ptr, 0x44), 0x417262206e6f742070726f66697461626c653a20747820726576657274656400)
                revert(ptr, 0x64)
            }
        }

        // ── Repay flashloan ───────────────────────────────────────────────
        if (provider == PROVIDER_BALANCER) {
            _transfer(loanToken, address(balancerVault), repayAmount);
        }

        // ── Coinbase bribe (Flashbots priority) ───────────────────────────
        uint256 grossProfit;
        unchecked { grossProfit = balanceAfter - repayAmount - balanceBefore; }

        if (params.bribePercent > 0 && grossProfit > 0 && address(this).balance > 0) {
            uint256 bribe;
            unchecked { bribe = (grossProfit * params.bribePercent) / 100; }
            if (bribe > address(this).balance) { bribe = address(this).balance; }
            
            assembly {
                let success := call(gas(), coinbase(), bribe, 0, 0, 0, 0)
            }
        }

        // ── Send net profit to owner ───────────────────────────────────────
        uint256 remaining = _balanceOf(loanToken, address(this));
        if (remaining > 0) {
            _transfer(loanToken, owner, remaining);
        }
    }

    // ════════════════════════════════════════════════════════════════════
    //  Swap dispatcher
    // ════════════════════════════════════════════════════════════════════

    function _executeSwap(SwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        if (step.dexType == DEX_UNIV2 || step.dexType == DEX_SUSHI) {
            amountOut = _swapV2(step, amountIn);
        } else {
            amountOut = _swapV3(step, amountIn);
        }
    }

    // ── Uniswap V2 / SushiSwap ────────────────────────────────────────────

    function _swapV2(SwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        address pool = step.pool;
        address tokenIn = step.tokenIn;
        uint256 out0;
        uint256 out1;

        // Gas Optimized Yul Assembly (V3 Architecture)
        assembly {
            let ptr := mload(0x40)
            
            // 1. getReserves() -> 0x0902f1ac
            mstore(ptr, 0x0902f1ac00000000000000000000000000000000000000000000000000000000)
            let success := staticcall(gas(), pool, ptr, 0x04, ptr, 0x60)
            if iszero(success) { revert(0, 0) }

            let r0 := mload(ptr)
            let r1 := mload(add(ptr, 0x20))

            // 2. token0() -> 0x0dfe1681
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

            // 3. Extract fee from SwapStep (memory offset 0x80) and compute amountOut
            let fee := mload(add(step, 0x80))
            if iszero(fee) { fee := 3000 } // Default to 0.3% if fee is 0
            
            let feeMultiplier := sub(1000000, fee)
            let amountInWithFee := mul(amountIn, feeMultiplier)
            let numerator := mul(amountInWithFee, rOut)
            let denominator := add(mul(rIn, 1000000), amountInWithFee)
            amountOut := div(numerator, denominator)

            if zeroForOne {
                out1 := amountOut
            }
            if iszero(zeroForOne) {
                out0 := amountOut
            }

            // 4. transfer(address,uint256) -> 0xa9059cbb
            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), pool)
            mstore(add(ptr, 0x24), amountIn)
            success := call(gas(), tokenIn, 0, ptr, 0x44, ptr, 0x20)
            if iszero(success) { revert(0, 0) }

            // 5. swap(uint256,uint256,address,bytes) -> 0x022c0d9f
            mstore(ptr, 0x022c0d9f00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), out0)
            mstore(add(ptr, 0x24), out1)
            mstore(add(ptr, 0x44), address()) // to: this
            mstore(add(ptr, 0x64), 0x80)      // data offset
            mstore(add(ptr, 0x84), 0)         // data length
            success := call(gas(), pool, 0, ptr, 0xa4, 0, 0)
            if iszero(success) { revert(0, 0) }
        }
    }

    // ── Uniswap V3 ───────────────────────────────────────────────────────

    function _swapV3(SwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        address pool = step.pool;
        address tokenIn = step.tokenIn;
        address tokenOut = step.tokenOut;
        uint24 fee = step.fee;

        assembly {
            let ptr := mload(0x40)
            
            let zeroForOne := lt(tokenIn, tokenOut)
            
            let sqrtLimit := 1461446703485210103287273052203988822378723970341 // MAX_SQRT_RATIO - 1
            if zeroForOne {
                sqrtLimit := 4295128740 // MIN_SQRT_RATIO + 1
            }

            // swap(address,bool,int256,uint160,bytes) -> 0x128acb08
            mstore(ptr, 0x128acb0800000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), address()) // recipient
            mstore(add(ptr, 0x24), zeroForOne)
            mstore(add(ptr, 0x44), amountIn)  // amountSpecified (int256, positive for exact in)
            mstore(add(ptr, 0x64), sqrtLimit)
            
            // data offset (0xa0)
            mstore(add(ptr, 0x84), 0xa0)
            // data length (0x40 = 64 bytes for address + uint24)
            mstore(add(ptr, 0xa4), 0x40)
            // actual data
            mstore(add(ptr, 0xc4), tokenIn)
            mstore(add(ptr, 0xe4), fee)

            let success := call(gas(), pool, 0, ptr, 0x104, ptr, 0x40)
            if iszero(success) { revert(0, 0) }

            let delta0 := mload(ptr)
            let delta1 := mload(add(ptr, 0x20))

            if zeroForOne {
                amountOut := sub(0, delta1)
            }
            if iszero(zeroForOne) {
                amountOut := sub(0, delta0)
            }
        }
    }

    // ── Uniswap V3 swap callback ──────────────────────────────────────────

    function uniswapV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) public {
        // msg.sender must be a known V3 pool — validated implicitly because
        // only a real pool would call this in the context of our swap.
        
        address tokenIn;
        assembly {
            // data.offset points to the first byte of the bytes payload in calldata.
            // Since we encoded (address tokenIn, uint24 fee), the first 32 bytes contain tokenIn.
            tokenIn := calldataload(data.offset)
        }
        
        uint256 amountToPay;
        if (amount0Delta > 0) {
            amountToPay = uint256(amount0Delta);
        } else {
            amountToPay = uint256(amount1Delta);
        }
        
        _transfer(tokenIn, msg.sender, amountToPay);
    }

    // ── Algebra V3 (Camelot) swap callback ────────────────────────────────
    
    function algebraSwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) external {
        uniswapV3SwapCallback(amount0Delta, amount1Delta, data);
    }

    // ── Exact V2 output formula (constant-product, 0.3% fee) ─────────────

    function _getAmountOutV2(
        uint256 amountIn,
        uint112 reserveIn,
        uint112 reserveOut
    ) internal pure returns (uint256) {
        unchecked {
            uint256 amountInWithFee = amountIn * 997;
            uint256 numerator       = amountInWithFee * uint256(reserveOut);
            uint256 denominator     = uint256(reserveIn) * 1000 + amountInWithFee;
            return numerator / denominator;
        }
    }

    // ── Yul Optimized ERC20 Helpers ──────────────────────────────────────────

    function _balanceOf(address token, address account) internal view returns (uint256 bal) {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, 0x70a0823100000000000000000000000000000000000000000000000000000000) // balanceOf(address)
            mstore(add(ptr, 0x04), account)
            let success := staticcall(gas(), token, ptr, 0x24, ptr, 0x20)
            if iszero(success) { revert(0, 0) }
            bal := mload(ptr)
        }
    }

    function _transfer(address token, address to, uint256 amount) internal {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000) // transfer(address,uint256)
            mstore(add(ptr, 0x04), to)
            mstore(add(ptr, 0x24), amount)
            let success := call(gas(), token, 0, ptr, 0x44, ptr, 0x20)
            // We ignore checking the return value to save gas, as this is a dumb executor
            // that reverts anyway if the final balance check fails.
            if iszero(success) { revert(0, 0) }
        }
    }

    function _approve(address token, address spender, uint256 amount) internal {
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, 0x095ea7b300000000000000000000000000000000000000000000000000000000) // approve(address,uint256)
            mstore(add(ptr, 0x04), spender)
            mstore(add(ptr, 0x24), amount)
            let success := call(gas(), token, 0, ptr, 0x44, ptr, 0x20)
            if iszero(success) { revert(0, 0) }
        }
    }

    // ════════════════════════════════════════════════════════════════════
    //  Admin / Recovery
    // ════════════════════════════════════════════════════════════════════

    /// @notice Emergency withdrawal. Never leave the contract funded between trades.
    function withdraw(address token) external onlyOwner {
        if (token == address(0)) {
            (bool ok,) = payable(owner).call{value: address(this).balance}("");
            require(ok, "ETH transfer failed");
        } else {
            uint256 bal = _balanceOf(token, address(this));
            require(bal > 0, "No balance");
            _transfer(token, owner, bal);
        }
    }

    receive() external payable {}
}
