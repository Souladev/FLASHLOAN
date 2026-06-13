// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "forge-std/Script.sol";
import "../src/SolverExecutor.sol";

contract DeploySolver is Script {
    address constant AAVE_POOL_MAINNET      = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;
    address constant WETH_MAINNET           = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;

    function run() external {
        uint256 deployerKey = vm.envUint("PRIVATE_KEY");
        vm.startBroadcast(deployerKey);
        SolverExecutor solver = new SolverExecutor(AAVE_POOL_MAINNET, WETH_MAINNET);
        console.log("SolverExecutor deployed at:", address(solver));
        vm.stopBroadcast();
    }
}
