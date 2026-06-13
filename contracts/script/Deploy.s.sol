// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import "forge-std/Script.sol";
import "../src/ArbitrageExecutor.sol";

/// @notice Deploy ArbitrageExecutor to Sepolia or Mainnet.
///
/// Sepolia:
///   forge script script/Deploy.s.sol \
///     --rpc-url $SEPOLIA_RPC_URL \
///     --private-key $PRIVATE_KEY \
///     --broadcast --verify
///
/// Mainnet:
///   forge script script/Deploy.s.sol \
///     --rpc-url $MAINNET_RPC_URL \
///     --private-key $PRIVATE_KEY \
///     --broadcast --verify
contract DeployArbitrageExecutor is Script {

    // ── Mainnet addresses ──────────────────────────────────────────────
    address constant BALANCER_VAULT_MAINNET = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address constant AAVE_POOL_MAINNET      = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;

    // ── Sepolia addresses ──────────────────────────────────────────────
    // Balancer V2 Vault is not deployed on Sepolia; use Aave V3 only for testnet.
    address constant BALANCER_VAULT_SEPOLIA = address(0); // placeholder
    address constant AAVE_POOL_SEPOLIA      = 0x6Ae43d3271ff6888e7Fc43Fd7321a503ff738951;

    function run() external {
        uint256 deployerKey = vm.envUint("PRIVATE_KEY");
        vm.startBroadcast(deployerKey);

        address balancerVault;
        address aavePool;

        if (block.chainid == 1) {
            // Mainnet
            balancerVault = BALANCER_VAULT_MAINNET;
            aavePool      = AAVE_POOL_MAINNET;
        } else {
            // Sepolia (testnet)
            balancerVault = BALANCER_VAULT_SEPOLIA;
            aavePool      = AAVE_POOL_SEPOLIA;
        }

        ArbitrageExecutor executor = new ArbitrageExecutor(balancerVault, aavePool);

        console.log("ArbitrageExecutor deployed at:", address(executor));
        console.log("Owner:         ", vm.addr(deployerKey));
        console.log("Balancer Vault:", balancerVault);
        console.log("Aave Pool:     ", aavePool);
        console.log("Chain ID:      ", block.chainid);

        vm.stopBroadcast();
    }
}
