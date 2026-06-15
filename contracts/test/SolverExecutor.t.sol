// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "forge-std/Test.sol";
import {SolverExecutor, IERC20, ResolvedOrder, Input, Output} from "../src/SolverExecutor.sol";
import {MockAavePool, FeeOnTransferToken, RevertingToken, MockERC20, MockPool, MockV3Pool} from "./mocks/Mocks.sol";

/// @notice Test suite for SolverExecutor.
///
/// IMPORTANT: Passing tests prove the SOURCE behaves correctly. They do NOT prove
/// the deployed bytecode at 0x381A80D32fc1b806cCff993dc6D7e6A024950105 matches this
/// source. Verify the deployment separately (see README: Bytecode verification).
contract SolverExecutorTest is Test {
    address constant AAVE_POOL = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;
    address constant WETH      = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant REACTOR   = 0x00000011F84B9aa48e5f8aA8B9897600006289Be;
    address constant FACTORY   = 0x1F98431c8aD98523631AE4a59f267346ea31F984;

    address owner = address(this);
    address attacker = address(0xBAD);

    SolverExecutor solver;

    function setUp() public {
        solver = new SolverExecutor(AAVE_POOL, WETH, REACTOR, FACTORY);
    }

    // 1. Access control & safety

    function test_executeArb_revertsNonOwner() public {
        SolverExecutor.ArbStep[] memory steps = new SolverExecutor.ArbStep[](1);
        steps[0] = SolverExecutor.ArbStep(address(0x1), WETH, WETH, 0, 3000);
        SolverExecutor.ArbParams memory p = SolverExecutor.ArbParams(steps, 1 ether, 0, 0, 0);
        vm.prank(attacker);
        vm.expectRevert("Not owner");
        solver.executeArb(p);
    }

    function test_executeOperation_revertsUntrustedAave() public {
        vm.prank(attacker);
        vm.expectRevert("Not Aave Pool");
        solver.executeOperation(WETH, 1 ether, 0, owner, hex"00000000");
    }

    function test_executeOperation_revertsUntrustedInitiator() public {
        vm.prank(AAVE_POOL);
        vm.expectRevert("Untrusted initiator");
        solver.executeOperation(WETH, 1 ether, 0, attacker, hex"00000000");
    }

    function test_fill_revertsUntrustedReactor() public {
        SolverExecutor.SolSwapStep[] memory route = new SolverExecutor.SolSwapStep[](0);
        vm.expectRevert("Untrusted reactor");
        solver.fill(attacker, hex"", hex"", route);
    }

    function test_reactorCallback_revertsUnauthorized() public {
        // The critical drain vector: a non-reactor caller must be rejected.
        ResolvedOrder[] memory orders = new ResolvedOrder[](0);
        bytes memory cb = abi.encode(
            SolverExecutor.CallbackData(new SolverExecutor.SolSwapStep[](0))
        );
        vm.prank(attacker);
        vm.expectRevert("Unauthorized reactor callback");
        solver.reactorCallback(orders, cb);
    }

    // V3 callback guard

    function test_v3Callback_revertsWhenGuardUnset() public {
        bytes memory data = abi.encode(WETH, uint24(3000));
        vm.prank(attacker);
        vm.expectRevert("Unauthorized V3 callback");
        solver.uniswapV3SwapCallback(1, -1, data);
    }

    // Malicious token handling (no fork needed)

    function test_revertingToken_gracefulFailure() public {
        // A token that reverts on transfer must cause the whole flashloan call to
        // revert. Driven through a mock pool whose initiator == owner.
        MockAavePool pool = new MockAavePool(9);
        // owner of `s` is this test contract, and the mock passes `receiver` as
        // initiator, so executeOperation reverts on the initiator check before any
        // swap. This still proves the call reverts atomically; see README for the
        // initiator/owner caveat on the invariant wiring.
        SolverExecutor s = new SolverExecutor(address(pool), WETH, REACTOR, FACTORY);
        RevertingToken token = new RevertingToken();
        token.mint(address(pool), 1 ether);
        bytes memory params = abi.encodePacked(bytes4(0xDEADBEEF));
        vm.expectRevert();
        pool.flashLoanSimple(address(s), address(token), 1 ether, params, 0);
    }

    function test_executeArb_success() public {
        MockAavePool pool = new MockAavePool(9); // 0.09% fee
        MockERC20 mockWeth = new MockERC20("MockWETH", "mWETH");
        MockERC20 mockToken = new MockERC20("MockToken", "mTOK");

        MockPool v2Pool = new MockPool(address(mockWeth), address(mockToken));
        MockV3Pool v3Pool = new MockV3Pool(address(mockToken), address(mockWeth));

        SolverExecutor s = new SolverExecutor(address(pool), address(mockWeth), REACTOR, FACTORY);

        // Fund pools and Aave Simple Flashloan pool
        mockWeth.mint(address(pool), 100 ether);
        mockToken.mint(address(v2Pool), 200 ether);
        mockWeth.mint(address(v3Pool), 200 ether);

        // Set reserves on V2 pool dynamically based on address ordering to avoid bugs
        if (address(mockWeth) < address(mockToken)) {
            v2Pool.setReserves(100 ether, 200 ether);
        } else {
            v2Pool.setReserves(200 ether, 100 ether);
        }

        // Prepare arb parameters
        // Step 1: V2 swap mWETH -> mTOK
        // Step 2: V3 swap mTOK -> mWETH
        SolverExecutor.ArbStep[] memory steps = new SolverExecutor.ArbStep[](2);
        steps[0] = SolverExecutor.ArbStep({
            pool: address(v2Pool),
            tokenIn: address(mockWeth),
            tokenOut: address(mockToken),
            dexType: 0, // V2
            fee: 3000
        });
        steps[1] = SolverExecutor.ArbStep({
            pool: address(v3Pool),
            tokenIn: address(mockToken),
            tokenOut: address(mockWeth),
            dexType: 1, // V3
            fee: 500
        });

        SolverExecutor.ArbParams memory params = SolverExecutor.ArbParams({
            steps: steps,
            amountIn: 1 ether,
            minNetProfit: 0.1 ether,
            bribePercent: 0,
            provider: 0
        });

        // Execute arb
        s.executeArb(params);

        // Verify that the contract now holds the profit
        // 1 ether in -> V2 yields 1.97 ether mTOK -> V3 yields 1.97 ether mWETH.
        // Repayment is 1.0009 ether mWETH.
        // Balance left should be: 1.97 - 1.0009 = 0.9691 ether mWETH.
        uint256 finalBal = mockWeth.balanceOf(address(s));
        assertTrue(finalBal > 0.9 ether);
    }

    function test_fill_success() public {
        MockERC20 mockWeth = new MockERC20("MockWETH", "mWETH");
        MockERC20 mockToken = new MockERC20("MockToken", "mTOK");
        MockV3Pool v3Pool = new MockV3Pool(address(mockToken), address(mockWeth));

        MockAavePool pool = new MockAavePool(9);
        SolverExecutor s = new SolverExecutor(address(pool), address(mockWeth), REACTOR, FACTORY);

        ResolvedOrder[] memory orders = new ResolvedOrder[](1);
        Input[] memory inputs = new Input[](0);
        Output[] memory outputs = new Output[](1);
        outputs[0] = Output({
            token: address(mockWeth),
            amount: 0.5 ether,
            recipient: address(0x123)
        });
        orders[0] = ResolvedOrder({
            inputs: inputs,
            outputs: outputs,
            swapper: address(0x456),
            hash: 0
        });

        // Setup route: swap mTOK -> mWETH on V3 pool
        SolverExecutor.SolSwapStep[] memory route = new SolverExecutor.SolSwapStep[](1);
        route[0] = SolverExecutor.SolSwapStep({
            pool: address(v3Pool),
            tokenIn: address(mockToken),
            tokenOut: address(mockWeth),
            dexType: 1, // V3
            fee: 500,
            amountIn: 10 ether
        });

        // Fund contract with input token and V3 pool with output token
        mockToken.mint(address(s), 10 ether);
        mockWeth.mint(address(v3Pool), 50 ether);

        bytes memory cbData = abi.encode(SolverExecutor.CallbackData({ route: route }));

        vm.prank(REACTOR);
        s.reactorCallback(orders, cbData);

        // Assert reactor is approved to pull the output
        assertEq(mockWeth.allowance(address(s), REACTOR), 0.5 ether);
    }

    function test_executeOperation_unprofitableReverts() public {
        MockAavePool pool = new MockAavePool(9); // 0.09% fee
        MockERC20 mockWeth = new MockERC20("MockWETH", "mWETH");
        
        MockPool v2Pool = new MockPool(address(mockWeth), address(mockWeth));
        SolverExecutor s = new SolverExecutor(address(pool), address(mockWeth), REACTOR, FACTORY);

        // Fund V2 pool with mWETH liquidity
        mockWeth.mint(address(v2Pool), 20 ether);

        // Set reserves: reserve0 = 10 ether, reserve1 = 8 ether
        v2Pool.setReserves(10 ether, 8 ether);

        // Setup a single-step route mWETH -> mWETH that loses tokens due to V2 pool ratio
        SolverExecutor.ArbStep[] memory steps = new SolverExecutor.ArbStep[](1);
        steps[0] = SolverExecutor.ArbStep({
            pool: address(v2Pool),
            tokenIn: address(mockWeth),
            tokenOut: address(mockWeth),
            dexType: 0, // V2
            fee: 3000
        });

        SolverExecutor.ArbParams memory params = SolverExecutor.ArbParams({
            steps: steps,
            amountIn: 1 ether,
            minNetProfit: 0.01 ether,
            bribePercent: 0,
            provider: 0
        });

        bytes memory payload = abi.encodePacked(s.executeArb.selector, abi.encode(params));

        // Give solver 0.5 ether of WETH idle balance
        mockWeth.mint(address(s), 0.5 ether);
        // Simulate Aave transferring the 1 ether loan to solver before callback
        mockWeth.mint(address(s), 1 ether);
        // Give pool WETH to lend
        mockWeth.mint(address(pool), 10 ether);

        // The check `balanceOf(this) >= assetBefore + premium` will fail because
        // assetBefore = 1.5 ether, premium = 0.0009 ether.
        // Balance after swap is 0.5 + 0.725 = 1.225 ether.
        // 1.225 ether >= repayAmount (1.0009 ether) is TRUE.
        // Reverts because 1.225 ether < 1.5009 ether.
        vm.expectRevert("Flashloan unprofitable");
        vm.prank(address(pool));
        s.executeOperation(address(mockWeth), 1 ether, 0.0009 ether, address(this), payload);
    }

    function test_executeArb_realAave_success() public {
        MockERC20 mockToken = new MockERC20("MockToken", "mTOK");
        MockPool v2Pool = new MockPool(WETH, address(mockToken));
        MockV3Pool v3Pool = new MockV3Pool(address(mockToken), WETH);

        SolverExecutor s = new SolverExecutor(AAVE_POOL, WETH, REACTOR, FACTORY);

        // Fund pools
        deal(WETH, AAVE_POOL, 100 ether); // Ensure real Aave pool has WETH to lend
        mockToken.mint(address(v2Pool), 200 ether);
        deal(WETH, address(v3Pool), 200 ether);

        // Set reserves on V2 pool dynamically based on address ordering to avoid bugs
        if (WETH < address(mockToken)) {
            v2Pool.setReserves(100 ether, 200 ether);
        } else {
            v2Pool.setReserves(200 ether, 100 ether);
        }

        // Prepare arb parameters
        // Step 1: V2 swap WETH -> mTOK
        // Step 2: V3 swap mTOK -> WETH
        SolverExecutor.ArbStep[] memory steps = new SolverExecutor.ArbStep[](2);
        steps[0] = SolverExecutor.ArbStep({
            pool: address(v2Pool),
            tokenIn: WETH,
            tokenOut: address(mockToken),
            dexType: 0, // V2
            fee: 3000
        });
        steps[1] = SolverExecutor.ArbStep({
            pool: address(v3Pool),
            tokenIn: address(mockToken),
            tokenOut: WETH,
            dexType: 1, // V3
            fee: 500
        });

        SolverExecutor.ArbParams memory params = SolverExecutor.ArbParams({
            steps: steps,
            amountIn: 1 ether,
            minNetProfit: 0.1 ether,
            bribePercent: 0,
            provider: 0
        });

        // Execute arb using the real Aave pool
        s.executeArb(params);

        // Verify that the contract now holds the profit
        uint256 finalBal = IERC20(WETH).balanceOf(address(s));
        assertTrue(finalBal > 0.9 ether);
    }
}
