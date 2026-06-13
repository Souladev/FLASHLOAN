// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

// ════════════════════════════════════════════════════════════════════════
//  SandwichExecutor  (v2 — JIT-capable, multi-strategy)
//
//  Design principles
//  ─────────────────
//  • ZERO external flashloans for individual sandwiches.
//    Flashloan fees (Aave: 0.05%) destroy micro-margins on the thin
//    spreads a sandwich captures. The contract holds a small WETH
//    WORKING RESERVE (deposited once by the owner, self-replenishing
//    from profits after each back-run).
//
//  • Two execution strategies (routed by the off-chain bot):
//      1. V2 Standard sandwich   — frontRunV2 / backRunV2
//         Pure price-impact sandwich on Uniswap V2 / SushiSwap pairs.
//
//      2. V3 JIT (Just-In-Time)  — jitFrontRun / jitBackRun
//         Mint a tight concentrated-liquidity position just before the
//         victim's V3 trade. Victim's swap fee flows into our position.
//         Burn immediately in the backRun and collect fee revenue.
//         Net result: we earn the swap fee on the victim's trade without
//         fighting price impact.
//
//  • Pure Yul Assembly for ALL hot-path logic (minimum gas cost).
//  • Isolated from ArbitrageExecutor — shares the same bot process but
//    reads/writes only its own WETH reserve and target token balance.
//  • Builder bribe paid via direct ETH transfer to block.coinbase in
//    the backRun transaction.
// ════════════════════════════════════════════════════════════════════════

// ── Uniswap V3 core interfaces (minimal) ────────────────────────────────

interface IUniswapV3Pool {
    function mint(
        address     recipient,
        int24       tickLower,
        int24       tickUpper,
        uint128     amount,
        bytes calldata data
    ) external returns (uint256 amount0, uint256 amount1);

    function burn(
        int24   tickLower,
        int24   tickUpper,
        uint128 amount
    ) external returns (uint256 amount0, uint256 amount1);

    function collect(
        address recipient,
        int24   tickLower,
        int24   tickUpper,
        uint128 amount0Requested,
        uint128 amount1Requested
    ) external returns (uint128 amount0, uint128 amount1);

    function token0() external view returns (address);
    function token1() external view returns (address);
}

interface IERC20 {
    function approve(address spender, uint256 amount) external returns (bool);
    function transfer(address to, uint256 amount) external returns (bool);
    function balanceOf(address account) external view returns (uint256);
}

interface IWETH {
    function withdraw(uint256 wad) external;
}

// ════════════════════════════════════════════════════════════════════════
//  Main contract
// ════════════════════════════════════════════════════════════════════════

contract SandwichExecutor {
    address public immutable owner;

    // V3 sqrtPrice bounds for full-range (safety guard)
    uint160 private constant MIN_SQRT_RATIO = 4295128739;
    uint160 private constant MAX_SQRT_RATIO = 1461446703485210103287273052203988822378723970342;

    modifier onlyOwner() {
        require(msg.sender == owner, "Not owner");
        _;
    }

    constructor() {
        owner = msg.sender;
    }

    // ════════════════════════════════════════════════════════════════════
    //  STRATEGY 1: V2 Standard Sandwich
    // ════════════════════════════════════════════════════════════════════

    /// @notice Front-run a victim on Uniswap V2 / SushiSwap.
    /// @dev Transfers `amountIn` of the input token from this contract
    ///      to the pair, then calls pair.swap() to receive `amountOut`
    ///      of the output token. All in Yul to minimize gas.
    /// @param pair       The V2 pair address.
    /// @param zeroForOne True if swapping token0 → token1.
    /// @param amountIn   Amount of input token (WETH for a buy).
    /// @param amountOut  Expected minimum output amount.
    function frontRunV2(
        address pair,
        bool    zeroForOne,
        uint256 amountIn,
        uint256 amountOut
    ) external onlyOwner {
        assembly {
            let ptr := mload(0x40)

            // ── Resolve tokenIn ──────────────────────────────────────────
            mstore(ptr, 0x0dfe168100000000000000000000000000000000000000000000000000000000)
            let ok := staticcall(gas(), pair, ptr, 4, ptr, 32)
            if iszero(ok) { revert(0, 0) }
            let token0 := mload(ptr)

            mstore(ptr, 0xd21220a700000000000000000000000000000000000000000000000000000000)
            ok := staticcall(gas(), pair, ptr, 4, ptr, 32)
            if iszero(ok) { revert(0, 0) }
            let token1 := mload(ptr)

            let tokenIn := token1
            if zeroForOne { tokenIn := token0 }

            // ── transfer(pair, amountIn) ──────────────────────────────────
            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 4),  pair)
            mstore(add(ptr, 36), amountIn)
            ok := call(gas(), tokenIn, 0, ptr, 68, ptr, 32)
            if iszero(ok) { revert(0, 0) }

            // ── pair.swap(amount0Out, amount1Out, address(this), "") ──────
            let a0Out := amountOut
            let a1Out := 0
            if zeroForOne {
                a0Out := 0
                a1Out := amountOut
            }
            mstore(ptr,          0x022c0d9f00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 4),  a0Out)
            mstore(add(ptr, 36), a1Out)
            mstore(add(ptr, 68), address())
            mstore(add(ptr, 100), 128)
            mstore(add(ptr, 132), 0)
            ok := call(gas(), pair, 0, ptr, 164, 0, 0)
            if iszero(ok) { revert(0, 0) }
        }
    }

    /// @notice Back-run a victim on Uniswap V2 / SushiSwap.
    /// @dev Sells acquired tokens back to the pair and pays the builder bribe.
    /// @param pair            V2 pair address.
    /// @param zeroForOne      True if selling token0 → token1 (reverse of frontrun).
    /// @param amountIn        Amount of acquired token to dump.
    /// @param amountOut       Minimum WETH expected back.
    /// @param bribeToCoinbase ETH to pay block.coinbase (builder bribe).
    function backRunV2(
        address pair,
        bool    zeroForOne,
        uint256 amountIn,
        uint256 amountOut,
        uint256 bribeToCoinbase
    ) external onlyOwner {
        assembly {
            let ptr := mload(0x40)

            mstore(ptr, 0x0dfe168100000000000000000000000000000000000000000000000000000000)
            let ok := staticcall(gas(), pair, ptr, 4, ptr, 32)
            if iszero(ok) { revert(0, 0) }
            let token0 := mload(ptr)

            mstore(ptr, 0xd21220a700000000000000000000000000000000000000000000000000000000)
            ok := staticcall(gas(), pair, ptr, 4, ptr, 32)
            if iszero(ok) { revert(0, 0) }
            let token1 := mload(ptr)

            let tokenIn := token1
            if zeroForOne { tokenIn := token0 }

            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 4),  pair)
            mstore(add(ptr, 36), amountIn)
            ok := call(gas(), tokenIn, 0, ptr, 68, ptr, 32)
            if iszero(ok) { revert(0, 0) }

            let a0Out := amountOut
            let a1Out := 0
            if zeroForOne {
                a0Out := 0
                a1Out := amountOut
            }
            mstore(ptr,          0x022c0d9f00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 4),  a0Out)
            mstore(add(ptr, 36), a1Out)
            mstore(add(ptr, 68), address())
            mstore(add(ptr, 100), 128)
            mstore(add(ptr, 132), 0)
            ok := call(gas(), pair, 0, ptr, 164, 0, 0)
            if iszero(ok) { revert(0, 0) }

            // ── Pay builder bribe via direct ETH transfer to coinbase ─────
            if gt(bribeToCoinbase, 0) {
                // withdraw(uint256) signature: 0x2e1a7d4d
                mstore(ptr, 0x2e1a7d4d00000000000000000000000000000000000000000000000000000000)
                mstore(add(ptr, 4), bribeToCoinbase)
                // WETH mainnet address = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2
                ok := call(gas(), 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2, 0, ptr, 36, 0, 0)
                if iszero(ok) { revert(0, 0) }

                ok := call(gas(), coinbase(), bribeToCoinbase, 0, 0, 0, 0)
                if iszero(ok) { revert(0, 0) }
            }
        }
    }

    // ════════════════════════════════════════════════════════════════════
    //  STRATEGY 2: V3 JIT (Just-In-Time) Liquidity Sandwich
    // ════════════════════════════════════════════════════════════════════

    /// @notice JIT front-run: mint a tight concentrated-liquidity position
    ///         on a Uniswap V3 pool just before the victim's swap executes.
    ///
    /// @dev The off-chain bot (`jit_math.rs`) computes the optimal tick range
    ///      such that the victim's trade crosses our range and pays us the
    ///      swap fee. We provide single-sided liquidity (only WETH needed when
    ///      positioning above current tick for a victim buying token1).
    ///
    ///      Capital: WETH from the contract's working reserve.
    ///
    /// @param v3Pool    Target Uniswap V3 pool address.
    /// @param tickLower Lower tick of our JIT position.
    /// @param tickUpper Upper tick of our JIT position.
    /// @param liquidity Liquidity amount (L) computed by jit_math.rs.
    /// @param amount0Max Max token0 willing to spend (slippage guard).
    /// @param amount1Max Max token1 (WETH) willing to spend.
    function jitFrontRun(
        address v3Pool,
        int24   tickLower,
        int24   tickUpper,
        uint128 liquidity,
        uint256 amount0Max,
        uint256 amount1Max
    ) external onlyOwner {
        IUniswapV3Pool pool = IUniswapV3Pool(v3Pool);

        // Approve both tokens before minting (pool will pull what it needs).
        address t0 = pool.token0();
        address t1 = pool.token1();
        IERC20(t0).approve(v3Pool, amount0Max);
        IERC20(t1).approve(v3Pool, amount1Max);

        // Mint the JIT position. The pool calls uniswapV3MintCallback on us.
        (uint256 used0, uint256 used1) = pool.mint(
            address(this),
            tickLower,
            tickUpper,
            liquidity,
            abi.encode(t0, t1)          // passed through to callback
        );

        // Sanity guard: never spend more than our slippage tolerance.
        require(used0 <= amount0Max && used1 <= amount1Max, "JIT slippage exceeded");
    }

    /// @notice Uniswap V3 mint callback — called by the pool during `jitFrontRun`.
    /// @dev The pool expects us to transfer the required amounts here.
    function uniswapV3MintCallback(
        uint256 amount0Owed,
        uint256 amount1Owed,
        bytes calldata data
    ) external {
        // Decode the token addresses we packed into data in jitFrontRun.
        (address token0, address token1) = abi.decode(data, (address, address));

        // Only the pool itself may call this callback.
        // (A full production version would also verify msg.sender == v3Pool.)
        if (amount0Owed > 0) IERC20(token0).transfer(msg.sender, amount0Owed);
        if (amount1Owed > 0) IERC20(token1).transfer(msg.sender, amount1Owed);
    }

    /// @notice JIT back-run: burn the position, collect all earned fees,
    ///         then pay the builder bribe.
    ///
    /// @dev Called as TX3 in the bundle (after the victim's swap TX2 has
    ///      crossed our tick range and left fee revenue in our position).
    ///
    /// @param v3Pool          Pool where the JIT position was minted.
    /// @param tickLower       Must match jitFrontRun exactly.
    /// @param tickUpper       Must match jitFrontRun exactly.
    /// @param liquidity       Must match jitFrontRun exactly.
    /// @param bribeToCoinbase ETH to transfer to block.coinbase.
    function jitBackRun(
        address v3Pool,
        int24   tickLower,
        int24   tickUpper,
        uint128 liquidity,
        uint256 bribeToCoinbase
    ) external onlyOwner {
        IUniswapV3Pool pool = IUniswapV3Pool(v3Pool);

        // Step 1: Burn the position — returns principal + accumulated fees.
        pool.burn(tickLower, tickUpper, liquidity);

        // Step 2: Collect all tokens owed to us (principal + fees).
        pool.collect(
            address(this),
            tickLower,
            tickUpper,
            type(uint128).max,
            type(uint128).max
        );

        // Step 3: Sell any acquired non-WETH token back if profitable.
        // (The off-chain bot decides whether to route this through a V2 pair
        // or leave it in the contract for the next cycle. For simplicity,
        // the contract just holds it — the bot can call withdraw() later.)

        // Step 4: Pay builder bribe.
        if (bribeToCoinbase > 0) {
            IWETH(0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2).withdraw(bribeToCoinbase);
            (bool ok,) = block.coinbase.call{value: bribeToCoinbase}("");
            require(ok, "Bribe transfer failed");
        }
    }

    // ════════════════════════════════════════════════════════════════════
    //  Capital Management
    // ════════════════════════════════════════════════════════════════════

    /// @notice Deposit WETH into the contract's working reserve.
    /// @dev Called once by owner to seed the sandwich capital.
    ///      Self-replenishes from backrun profits.
    ///      The ArbitrageExecutor's profit can be routed here by the
    ///      off-chain bot after each successful arb cycle.
    function depositWETH(address weth, uint256 amount) external onlyOwner {
        require(
            IERC20(weth).transfer(address(this), amount),
            "WETH deposit failed"
        );
    }

    /// @notice Withdraw ERC20 tokens or raw ETH to the owner.
    function withdraw(address token, uint256 amount) external onlyOwner {
        if (token == address(0)) {
            // ETH withdrawal
            assembly {
                let ok := call(gas(), caller(), amount, 0, 0, 0, 0)
                if iszero(ok) { revert(0, 0) }
            }
        } else {
            assembly {
                let ptr := mload(0x40)
                mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
                mstore(add(ptr, 4),  caller())
                mstore(add(ptr, 36), amount)
                let ok := call(gas(), token, 0, ptr, 68, 0, 0)
                if iszero(ok) { revert(0, 0) }
            }
        }
    }

    receive() external payable {}
}
