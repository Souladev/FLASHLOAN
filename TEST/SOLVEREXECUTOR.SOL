// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

// ── Interfaces ────────────────────────────────────────────────────────────────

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

interface IAavePool {
    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16 referralCode
    ) external;
}

struct SignedOrder   { bytes order; bytes signature; }
struct Input         { address token; uint256 amount; uint256 maxAmount; }
struct Output        { address token; uint256 amount; address recipient; }
struct ResolvedOrder { Input[] inputs; Output[] outputs; address swapper; uint256 hash; }

interface IReactor {
    function executeWithCallback(SignedOrder calldata order, bytes calldata callbackData) external;
}

interface IUniV3Factory {
    function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address);
}

// ── Contract ──────────────────────────────────────────────────────────────────

contract SolverExecutor {

    // ── Immutables ────────────────────────────────────────────────────────────

    address          private immutable owner;
    IAavePool        private immutable aavePool;
    IWETH            private immutable weth;
    address          private immutable trustedReactor;
    IUniV3Factory    private immutable univ3Factory;

    // ── Transient-storage slot for the V3 pool guard (EIP-1153) ──────────────
    //
    // Value: uint256(keccak256("SolverExecutor.expectedV3Pool")) - 1
    // Using -1 prevents the slot from colliding with a normal mapping entry.
    //
    // tstore/tload are available on networks with EIP-1153 (Ethereum post-
    // Cancun). Auto-cleared at end of every transaction, so the guard cannot
    // be left open across calls. Saves ~20k gas vs cold SSTORE.
    //
    // Computed via:  cast keccak "SolverExecutor.expectedV3Pool"  →  subtract 1
    uint256 private constant POOL_GUARD_SLOT =
        0x6bc61169b5837dae2e764aef3d88d3995435f3b3622a29171d8bcfdd326e20a9;

    // ── DEX type constants ────────────────────────────────────────────────────

    uint8 private constant DEX_UNIV2 = 0;
    uint8 private constant DEX_UNIV3 = 1;
    uint8 private constant DEX_SUSHI = 2;

    // ── Data structures ───────────────────────────────────────────────────────

    struct SolSwapStep {
        address pool;
        address tokenIn;
        address tokenOut;
        uint8   dexType;
        uint24  fee;
        uint256 amountIn; // 0 = use full contract balance of tokenIn
    }

    struct CallbackData {
        SolSwapStep[] route;
    }

    // ── Engine III: pure circular flashloan arbitrage ─────────────────────────
    // Layout matches the Rust simulator.rs sol! bindings exactly.
    // (ABI encodes as tuples, so struct name differences don't affect the selector.)

    struct ArbStep {
        address pool;
        address tokenIn;
        address tokenOut;
        uint8   dexType;
        uint24  fee;
        // No amountIn — first step uses flashloan amount, rest use full balance.
    }

    struct ArbParams {
        ArbStep[] steps;
        uint256   amountIn;      // flashloan amount
        uint256   minNetProfit;  // informational — not enforced on-chain
        uint256   bribePercent;  // 0–100: % of realised WETH profit paid to builder
        uint8     provider;      // 0 = Aave V3 (only value currently used)
    }

    // ── Constructor ───────────────────────────────────────────────────────────

    constructor(
        address _aavePool,
        address _weth,
        address _trustedReactor,
        address _univ3Factory
    ) {
        owner          = msg.sender;
        aavePool       = IAavePool(_aavePool);
        weth           = IWETH(_weth);
        trustedReactor = _trustedReactor;
        univ3Factory   = IUniV3Factory(_univ3Factory);
    }

    // ── Modifiers ─────────────────────────────────────────────────────────────

    modifier onlyOwner()    { require(msg.sender == owner,             "Not owner");     _; }
    modifier onlyAavePool() { require(msg.sender == address(aavePool), "Not Aave Pool"); _; }

    // ── Transient guard helpers ───────────────────────────────────────────────

    function _setPoolGuard(address pool) private {
        assembly { tstore(POOL_GUARD_SLOT, pool) }
    }

    function _getPoolGuard() private view returns (address pool) {
        assembly { pool := tload(POOL_GUARD_SLOT) }
    }

    // ── External entrypoints (direct, no flashloan) ───────────────────────────

    /// @notice Execute a UniswapX fill without a flashloan.
    function fill(
        address reactor,
        bytes calldata encodedOrder,
        bytes calldata signature,
        SolSwapStep[] calldata route
    ) external onlyOwner {
        require(reactor == trustedReactor, "Untrusted reactor");
        SignedOrder memory order = SignedOrder({ order: encodedOrder, signature: signature });
        IReactor(reactor).executeWithCallback(order, abi.encode(CallbackData({ route: route })));
    }

    /// @notice Execute a UniswapX fill, then pay a builder bribe from realised WETH profit.
    function fillAndBribe(
        address reactor,
        bytes calldata encodedOrder,
        bytes calldata signature,
        SolSwapStep[] calldata route,
        uint256 bribeAmount,
        SolSwapStep[] calldata bribeRoute
    ) external onlyOwner {
        require(reactor == trustedReactor, "Untrusted reactor");

        // Snapshot BEFORE the fill so profit is measured correctly.
        uint256 wethBefore = weth.balanceOf(address(this));

        SignedOrder memory order = SignedOrder({ order: encodedOrder, signature: signature });
        IReactor(reactor).executeWithCallback(order, abi.encode(CallbackData({ route: route })));

        // Optional secondary swap to convert profit token -> WETH.
        if (bribeRoute.length > 0) {
            uint256 amt = IERC20(bribeRoute[0].tokenIn).balanceOf(address(this));
            for (uint256 i; i < bribeRoute.length; ++i) {
                amt = _executeSwap(bribeRoute[i], amt);
            }
        }

        _payBribeFromProfit(wethBefore, bribeAmount);
    }

    // ── Engine III: pure arb entrypoint ──────────────────────────────────────

    /// @notice Execute a circular flashloan arbitrage.
    ///         Borrows params.amountIn of steps[0].tokenIn from Aave V3,
    ///         runs the swap route back to the same token, repays, and pays
    ///         a percentage of realised WETH profit as a builder bribe.
    function executeArb(ArbParams calldata params) external onlyOwner {
        require(params.steps.length > 0, "No arb steps");
        require(
            params.steps[params.steps.length - 1].tokenOut == params.steps[0].tokenIn,
            "Arb: route not circular"
        );
        bytes memory flashParams = abi.encodePacked(
            this.executeArb.selector,
            abi.encode(params)
        );
        aavePool.flashLoanSimple(
            address(this),
            params.steps[0].tokenIn,
            params.amountIn,
            flashParams,
            0
        );
    }

    // ── Aave flashloan callback ───────────────────────────────────────────────

    /// @notice Called by the Aave pool immediately after funds are lent.
    ///         params must be abi.encodePacked(selector, abi.encode(...args...))
    ///         where selector is fill.selector or fillAndBribe.selector.
    function executeOperation(
        address asset,
        uint256 amount,
        uint256 premium,
        address initiator,
        bytes calldata params
    ) external onlyAavePool returns (bool) {
        require(initiator == owner || initiator == address(this), "Untrusted initiator");
        require(params.length >= 4, "Bad params");

        // assetBefore already includes the just-lent `amount`.
        uint256 assetBefore = IERC20(asset).balanceOf(address(this));

        // wethBefore is used as bribe baseline. If asset == WETH, the premium is
        // part of what we must return so raise the baseline to prevent bribing it away.
        uint256 wethBefore = weth.balanceOf(address(this));
        if (asset == address(weth)) {
            wethBefore += premium;
        }

        uint256 repayAmount;
        unchecked { repayAmount = amount + premium; }

        bytes4 selector = bytes4(params[:4]);

        if (selector == this.fill.selector) {
            (
                address reactor,
                bytes memory encodedOrder,
                bytes memory signature,
                SolSwapStep[] memory route
            ) = abi.decode(params[4:], (address, bytes, bytes, SolSwapStep[]));
            require(reactor == trustedReactor, "Untrusted reactor");

            IReactor(reactor).executeWithCallback(
                SignedOrder({ order: encodedOrder, signature: signature }),
                abi.encode(CallbackData({ route: route }))
            );

        } else if (selector == this.fillAndBribe.selector) {
            (
                address reactor,
                bytes memory encodedOrder,
                bytes memory signature,
                SolSwapStep[] memory route,
                uint256 bribeAmount,
                SolSwapStep[] memory bribeRoute
            ) = abi.decode(params[4:], (address, bytes, bytes, SolSwapStep[], uint256, SolSwapStep[]));
            require(reactor == trustedReactor, "Untrusted reactor");

            IReactor(reactor).executeWithCallback(
                SignedOrder({ order: encodedOrder, signature: signature }),
                abi.encode(CallbackData({ route: route }))
            );

            if (bribeRoute.length > 0) {
                uint256 amt = IERC20(bribeRoute[0].tokenIn).balanceOf(address(this));
                for (uint256 i; i < bribeRoute.length; ++i) {
                    amt = _executeSwap(bribeRoute[i], amt);
                }
            }

            // Check repayment is covered BEFORE paying bribe.
            require(
                IERC20(asset).balanceOf(address(this)) >= repayAmount,
                "Cannot repay before bribe"
            );
            _payBribeFromProfit(wethBefore, bribeAmount);

        } else if (selector == this.executeArb.selector) {
            ArbParams memory arbP = abi.decode(params[4:], (ArbParams));
            require(arbP.steps.length > 0, "No arb steps");

            // Execute the circular route. First step receives the full flashloan amount;
            // subsequent steps receive the full output of the prior step (amountIn = 0).
            uint256 stepAmt = arbP.amountIn;
            for (uint256 i; i < arbP.steps.length; ++i) {
                ArbStep memory s = arbP.steps[i];
                SolSwapStep memory step = SolSwapStep({
                    pool:     s.pool,
                    tokenIn:  s.tokenIn,
                    tokenOut: s.tokenOut,
                    dexType:  s.dexType,
                    fee:      s.fee,
                    amountIn: stepAmt
                });
                stepAmt = _executeSwap(step, stepAmt);
            }

            // Verify repayment and minimum profit before paying bribe.
            uint256 finalBal = IERC20(asset).balanceOf(address(this));
            require(
                finalBal >= repayAmount,
                "Arb: cannot repay flashloan"
            );
            require(
                finalBal >= repayAmount + arbP.minNetProfit,
                "Arb: below min profit"
            );

            // Pay builder bribe dynamically from realised WETH profit.
            if (arbP.bribePercent > 0) {
                uint256 wethNow = weth.balanceOf(address(this));
                if (wethNow > wethBefore) {
                    uint256 bribeAmt = ((wethNow - wethBefore) * arbP.bribePercent) / 100;
                    if (bribeAmt > 0) _payBribeFromProfit(wethBefore, bribeAmt);
                }
            }

        } else {
            revert("Invalid selector");
        }

        // ── FIX (Bug #3): Correct profit invariant ────────────────────────────
        // assetBefore already includes `amount`. After the trade we must hold
        // at least assetBefore + premium (loan covered AND we netted the premium).
        require(
            IERC20(asset).balanceOf(address(this)) >= assetBefore + premium,
            "Flashloan unprofitable"
        );
        // Belt-and-suspenders: repayment itself must be covered.
        require(
            IERC20(asset).balanceOf(address(this)) >= repayAmount,
            "Cannot repay flashloan"
        );

        _forceApprove(asset, address(aavePool), repayAmount);
        return true;
    }

    // ── UniswapX reactor callback ─────────────────────────────────────────────

    /// @notice Called by the trusted reactor with the resolved orders.
    ///         We swap to acquire the required outputs, then approve the reactor
    ///         to pull them.
    function reactorCallback(
        ResolvedOrder[] calldata resolvedOrders,
        bytes calldata callbackData
    ) external {
        // CRITICAL: only the trusted reactor may invoke this.
        require(msg.sender == trustedReactor, "Unauthorized reactor callback");

        CallbackData memory decoded = abi.decode(callbackData, (CallbackData));

        for (uint256 i; i < decoded.route.length; ++i) {
            SolSwapStep memory step = decoded.route[i];
            uint256 amt = step.amountIn == 0
                ? IERC20(step.tokenIn).balanceOf(address(this))
                : step.amountIn;
            _executeSwap(step, amt);
        }

        // FIX (Bug #4): Approve every output of EVERY resolved order, not just [0].
        for (uint256 j; j < resolvedOrders.length; ++j) {
            ResolvedOrder calldata rOrder = resolvedOrders[j];
            for (uint256 i; i < rOrder.outputs.length; ++i) {
                address tokenOut    = rOrder.outputs[i].token;
                uint256 requiredOut = rOrder.outputs[i].amount;
                require(
                    IERC20(tokenOut).balanceOf(address(this)) >= requiredOut,
                    "Insufficient output after swap"
                );
                _forceApprove(tokenOut, msg.sender, requiredOut);
            }
        }
    }

    // ── Swap dispatch ─────────────────────────────────────────────────────────

    function _executeSwap(SolSwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        if (step.dexType == DEX_UNIV2 || step.dexType == DEX_SUSHI) {
            amountOut = _swapV2(step, amountIn);
        } else {
            amountOut = _swapV3(step, amountIn);
        }
    }

    // ── V2 swap (assembly for gas) ────────────────────────────────────────────

    function _swapV2(SolSwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        address pool    = step.pool;
        address tokenIn = step.tokenIn;
        uint256 out0;
        uint256 out1;

        assembly {
            let ptr := mload(0x40)

            // getReserves()
            mstore(ptr, 0x0902f1ac00000000000000000000000000000000000000000000000000000000)
            let ok := staticcall(gas(), pool, ptr, 0x04, ptr, 0x60)
            if iszero(ok) { revert(0, 0) }
            let r0 := mload(ptr)
            let r1 := mload(add(ptr, 0x20))

            // token0()
            mstore(ptr, 0x0dfe168100000000000000000000000000000000000000000000000000000000)
            ok := staticcall(gas(), pool, ptr, 0x04, ptr, 0x20)
            if iszero(ok) { revert(0, 0) }
            let t0 := mload(ptr)

            let zeroForOne := eq(tokenIn, t0)
            let rIn  := r1
            let rOut := r0
            if zeroForOne { rIn := r0  rOut := r1 }

            // fee: SolSwapStep.fee is at memory offset 0x80.
            // Struct layout: pool(0x00) tokenIn(0x20) tokenOut(0x40) dexType(0x60) fee(0x80) amountIn(0xa0)
            let fee := mload(add(step, 0x80))
            if iszero(fee) { fee := 3000 }

            let feeMultiplier  := sub(1000000, fee)
            let amtInWithFee   := mul(amountIn, feeMultiplier)
            let numerator      := mul(amtInWithFee, rOut)
            let denominator    := add(mul(rIn, 1000000), amtInWithFee)
            amountOut          := div(numerator, denominator)

            if       zeroForOne  { out1 := amountOut }
            if iszero(zeroForOne) { out0 := amountOut }

            // transfer tokenIn -> pool
            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), pool)
            mstore(add(ptr, 0x24), amountIn)
            ok := call(gas(), tokenIn, 0, ptr, 0x44, ptr, 0x20)
            if iszero(ok) { revert(0, 0) }

            // swap(out0, out1, address(this), "")
            mstore(ptr, 0x022c0d9f00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), out0)
            mstore(add(ptr, 0x24), out1)
            mstore(add(ptr, 0x44), address())
            mstore(add(ptr, 0x64), 0x80)
            mstore(add(ptr, 0x84), 0)
            ok := call(gas(), pool, 0, ptr, 0xa4, 0, 0)
            if iszero(ok) { revert(0, 0) }
        }
    }

    // ── V3 swap ───────────────────────────────────────────────────────────────

    function _swapV3(SolSwapStep memory step, uint256 amountIn) internal returns (uint256 amountOut) {
        address pool     = step.pool;
        address tokenIn  = step.tokenIn;
        address tokenOut = step.tokenOut;
        uint24  fee      = step.fee;

        // FIX (Bug #2): Set transient guard (tstore). Cheaper than SSTORE and
        // auto-cleared at tx end — reentrancy-safe across nested V3 swaps.
        _setPoolGuard(pool);

        // FIX (Bug #1): ABI-encode so the callback can abi.decode unambiguously.
        bytes memory cbData = abi.encode(tokenIn, fee);

        bool    zeroForOne = tokenIn < tokenOut;
        uint160 sqrtLimit  = zeroForOne
            ? 4295128740
            : 1461446703485210103287273052203988822378723970341;

        (bool ok, bytes memory ret) = pool.call(
            abi.encodeWithSelector(
                bytes4(0x128acb08), // IUniswapV3Pool.swap selector
                address(this),
                zeroForOne,
                int256(amountIn),
                sqrtLimit,
                cbData
            )
        );
        require(ok, "V3 swap failed");

        (int256 delta0, int256 delta1) = abi.decode(ret, (int256, int256));
        amountOut = zeroForOne ? uint256(-delta1) : uint256(-delta0);

        // Clear guard so it cannot be replayed outside this swap.
        _setPoolGuard(address(0));
    }

    // ── V3 / Algebra swap callbacks ───────────────────────────────────────────

    function uniswapV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) public {
        // CRITICAL: only the exact pool we are mid-swap with may call this.
        address guard = _getPoolGuard();
        require(guard != address(0) && msg.sender == guard, "Unauthorized V3 callback");

        // FIX (Bug #1): abi.decode is unambiguous. Raw calldataload(data.offset)
        // would read the ABI offset word, not the address value.
        (address tokenIn, ) = abi.decode(data, (address, uint24));

        uint256 amountToPay = amount0Delta > 0
            ? uint256(amount0Delta)
            : uint256(amount1Delta);

        _transfer(tokenIn, msg.sender, amountToPay);
    }

    /// @notice Algebra V3 pools use a different callback name but identical ABI.
    function algebraSwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) external {
        uniswapV3SwapCallback(amount0Delta, amount1Delta, data);
    }

    // ── Bribe payment ─────────────────────────────────────────────────────────

    function _payBribeFromProfit(uint256 wethBefore, uint256 bribeAmount) internal {
        if (bribeAmount == 0) return;

        uint256 wethAfter      = weth.balanceOf(address(this));
        uint256 realizedProfit = wethAfter > wethBefore ? wethAfter - wethBefore : 0;
        require(realizedProfit >= bribeAmount, "Unprofitable after bribe");

        weth.withdraw(bribeAmount);
        (bool ok, ) = block.coinbase.call{value: bribeAmount}("");
        require(ok, "Coinbase bribe failed");
    }

    // ── Token utilities ───────────────────────────────────────────────────────

    /// @dev FIX (Bug #5): Transfer with return-value validation. Handles both
    ///      bool-returning and USDT-style no-return tokens.
    function _transfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(
            abi.encodeWithSelector(IERC20.transfer.selector, to, amount)
        );
        require(ok && (ret.length == 0 || abi.decode(ret, (bool))), "transfer failed");
    }

    /// @dev Reset-then-set approve. Handles USDT and tokens that revert when
    ///      approving from a non-zero allowance. Validates return value.
    function _forceApprove(address token, address spender, uint256 amount) internal {
        _rawApprove(token, spender, 0);
        _rawApprove(token, spender, amount);
    }

    /// @dev FIX (Bug #5): Return-value validated approve.
    function _rawApprove(address token, address spender, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(
            abi.encodeWithSelector(IERC20.approve.selector, spender, amount)
        );
        require(ok && (ret.length == 0 || abi.decode(ret, (bool))), "approve failed");
    }

    // ── Owner rescue ──────────────────────────────────────────────────────────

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
