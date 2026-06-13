// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "forge-std/Test.sol";
import "../src/ArbitrageExecutor.sol";


/// @title ArbitrageExecutor Fork Tests
/// @notice Run against mainnet fork:
///         forge test --fork-url $MAINNET_RPC_URL -vvv
contract ArbitrageExecutorTest is Test {

    // ── Mainnet addresses ──────────────────────────────────────────────
    address constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address constant AAVE_POOL      = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;

    address constant WETH  = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant USDC  = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant USDT  = 0xdAC17F958D2ee523a2206206994597C13D831ec7;

    // Pools
    address constant UNIV3_WETH_USDC_005 = 0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640; // 0.05%
    address constant UNIV2_WETH_USDC     = 0xB4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc;

    ArbitrageExecutor executor;
    address           owner;

    function setUp() public {
        owner    = makeAddr("owner");
        vm.startPrank(owner);
        executor = new ArbitrageExecutor(BALANCER_VAULT, AAVE_POOL);
        vm.stopPrank();
    }

    // ── Access Control ─────────────────────────────────────────────────

    function test_rejectNonOwner() public {
        ArbitrageExecutor.SwapStep[] memory steps = new ArbitrageExecutor.SwapStep[](2);
        steps[0] = ArbitrageExecutor.SwapStep(UNIV3_WETH_USDC_005, WETH, USDC, 1, 500);
        steps[1] = ArbitrageExecutor.SwapStep(UNIV2_WETH_USDC,     USDC, WETH, 0, 0);

        ArbitrageExecutor.ArbParams memory params = ArbitrageExecutor.ArbParams({
            steps:         steps,
            amountIn:      1 ether,
            minNetProfit:  1,
            bribePercent:  0,
            provider:      0
        });

        address attacker = makeAddr("attacker");
        vm.prank(attacker);
        vm.expectRevert("Not owner");
        executor.executeArb(params);
    }

    function test_rejectZeroMinProfit() public {
        ArbitrageExecutor.SwapStep[] memory steps = new ArbitrageExecutor.SwapStep[](2);
        steps[0] = ArbitrageExecutor.SwapStep(UNIV3_WETH_USDC_005, WETH, USDC, 1, 500);
        steps[1] = ArbitrageExecutor.SwapStep(UNIV2_WETH_USDC,     USDC, WETH, 0, 0);

        ArbitrageExecutor.ArbParams memory params = ArbitrageExecutor.ArbParams({
            steps:        steps,
            amountIn:     1 ether,
            minNetProfit: 0,       // <-- must reject
            bribePercent: 0,
            provider:     0
        });

        vm.prank(owner);
        vm.expectRevert("minNetProfit must be positive");
        executor.executeArb(params);
    }

    // ── Profit Gate ────────────────────────────────────────────────────

    /// @notice Simulates a scenario where the spread has closed.
    ///         The bot sets an absurdly high minNetProfit → tx must revert.
    function test_profitGateReverts() public {
        // Fund the contract with 1 ETH (simulates flashloan proceeds arriving)
        deal(WETH, address(executor), 1 ether);

        ArbitrageExecutor.SwapStep[] memory steps = new ArbitrageExecutor.SwapStep[](2);
        steps[0] = ArbitrageExecutor.SwapStep(UNIV3_WETH_USDC_005, WETH, USDC, 1, 500);
        steps[1] = ArbitrageExecutor.SwapStep(UNIV2_WETH_USDC,     USDC, WETH, 0, 0);

        ArbitrageExecutor.ArbParams memory params = ArbitrageExecutor.ArbParams({
            steps:        steps,
            amountIn:     1 ether,
            minNetProfit: 999_999 ether, // impossible profit requirement
            bribePercent: 0,
            provider:     0
        });

        vm.prank(owner);
        vm.expectRevert(); // "Arb not profitable: tx reverted"
        executor.executeArb(params);
    }

    // ── Emergency Withdrawal ───────────────────────────────────────────

    function test_withdraw_token() public {
        uint256 amount = 1_000e6; // 1,000 USDC
        deal(USDC, address(executor), amount);

        uint256 ownerBefore = IERC20(USDC).balanceOf(owner);
        vm.prank(owner);
        executor.withdraw(USDC);
        uint256 ownerAfter = IERC20(USDC).balanceOf(owner);

        assertEq(ownerAfter - ownerBefore, amount);
    }

    function test_withdraw_eth() public {
        vm.deal(address(executor), 1 ether);

        uint256 ownerBefore = owner.balance;
        vm.prank(owner);
        executor.withdraw(address(0));

        assertEq(owner.balance - ownerBefore, 1 ether);
    }

    function test_withdraw_rejects_nonOwner() public {
        deal(USDC, address(executor), 1e6);
        vm.prank(makeAddr("hacker"));
        vm.expectRevert("Not owner");
        executor.withdraw(USDC);
    }

    // ── Balancer Callback Guard ────────────────────────────────────────

    function test_receiveFlashLoan_rejectsArbitraryCallers() public {
        IERC20[] memory  tokens  = new IERC20[](1);
        uint256[] memory amounts = new uint256[](1);
        uint256[] memory fees    = new uint256[](1);
        tokens[0]  = IERC20(WETH);
        amounts[0] = 1 ether;
        fees[0]    = 0;

        vm.prank(makeAddr("attacker"));
        vm.expectRevert("Untrusted: not Balancer Vault");
        executor.receiveFlashLoan(tokens, amounts, fees, bytes(""));
    }

    // ── Aave Callback Guard ────────────────────────────────────────────

    function test_executeOperation_rejectsArbitraryCallers() public {
        vm.prank(makeAddr("attacker"));
        vm.expectRevert("Untrusted: not Aave Pool");
        executor.executeOperation(WETH, 1 ether, 0, address(executor), bytes(""));
    }

    // ── Gas snapshot ───────────────────────────────────────────────────

    /// @notice Run `forge snapshot` to track gas costs over time.
    ///         Target: < 300,000 gas per arb execution.
    function test_gasBaseline() public {
        // Simple no-op to get a baseline gas measurement
        uint256 g = gasleft();
        g; // suppress unused warning
    }
}
// Note: IERC20 is available via the OpenZeppelin import in ArbitrageExecutor.sol
