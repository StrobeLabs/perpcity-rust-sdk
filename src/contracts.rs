//! On-chain contract bindings generated via Alloy's `sol!` macro.
//!
//! The market's own contracts are bound in [`v1`], from the ABI of the
//! audited `v1.0.0` deployment: `Perp`, `PerpFactory`,
//! `WithdrawalController`, `PerpGuardHook`, the beacon and the module
//! interfaces. This module holds what is not PerpCity's: the Uniswap V4
//! PoolManager a market's pool lives in, the collateral token, Multicall3
//! and Circle's CCTP.
//!
//! Architecture: `PerpFactory` creates `Perp` contracts. Each market is its
//! own `Perp` contract, identified by its address, and a position is an id
//! in it with one recorded owner.
//!
//! Units (from `Structs.sol`): prices scaled by 2^96; margin/USD/fees in USDC
//! decimals (6); fee & margin-ratio params scaled by 1e6; funding & utilization
//! rates scaled by 1e18 per day. `BalanceDelta` packs `int128 amount0` (perp)
//! and `int128 amount1` (USD) into an `int256`; positive = asset, negative = debt.

// `sol!`-generated RPC methods mirror the Solidity arity; CCTP's
// `depositForBurn` takes seven params, which trips clippy's
// `too_many_arguments` lint on generated code.
#![allow(clippy::too_many_arguments)]
#![doc = "\n\nThe design of this module: [`src/contracts/DESIGN.md`](https://github.com/StrobeLabs/perpcity-rust-sdk/blob/main/src/contracts/DESIGN.md)."]

use alloy::sol;

pub mod v1;

sol! {
    // ═══════════════════════════════════════════════════════════════════
    //  Uniswap V4 PoolManager
    // ═══════════════════════════════════════════════════════════════════

    /// Uniswap V4 PoolManager surface used by the SDK.
    ///
    /// `extsload` feeds the local quoter from block-pinned storage. `ModifyLiquidity` is the pool's liquidity
    /// event: perp pools are vanilla V4 pools, so a maker open/adjust emits
    /// it from the PoolManager with `sender` = the Perp and `salt` = the
    /// position id. `Initialize` and `Swap` state the pool's exact price and
    /// tick, which a liquidity change's amounts are computed at.
    #[sol(rpc)]
    interface IPoolManagerState {
        /// A V4 cast failed, including liquidity overflow or underflow.
        error SafeCastOverflow();

        /// Liquidity added to (`liquidityDelta > 0`) or removed from a pool's
        /// tick range.
        event ModifyLiquidity(
            bytes32 indexed id,
            address indexed sender,
            int24 tickLower,
            int24 tickUpper,
            int256 liquidityDelta,
            bytes32 salt
        );

        /// The pool created, at its first price and tick.
        event Initialize(
            bytes32 indexed id,
            address indexed currency0,
            address indexed currency1,
            uint24 fee,
            int24 tickSpacing,
            address hooks,
            uint160 sqrtPriceX96,
            int24 tick
        );

        /// A swap, with the pool's price, active liquidity and tick after it.
        event Swap(
            bytes32 indexed id,
            address indexed sender,
            int128 amount0,
            int128 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick,
            uint24 fee
        );

        function extsload(bytes32 slot) external view returns (bytes32 value);
        function extsload(bytes32[] calldata slots) external view returns (bytes32[] memory values);
    }

    // ═══════════════════════════════════════════════════════════════════
    //  ERC20 (USDC) — minimal interface for approve + balanceOf
    // ═══════════════════════════════════════════════════════════════════

    #[sol(rpc)]
    interface IERC20 {
        function approve(address spender, uint256 amount)
            external returns (bool);
        function allowance(address owner, address spender)
            external view returns (uint256);
        function balanceOf(address account)
            external view returns (uint256);
        function transfer(address to, uint256 amount)
            external returns (bool);
        function transferFrom(address from, address to, uint256 amount)
            external returns (bool);

        event Transfer(address indexed from, address indexed to, uint256 value);
        event Approval(address indexed owner, address indexed spender, uint256 value);
    }

    // ═══════════════════════════════════════════════════════════════════
    //  Circle CCTP V2 — native USDC burned on one chain, minted on another
    // ═══════════════════════════════════════════════════════════════════

    /// CCTP V2 `TokenMessengerV2`: burns USDC on the source chain.
    #[sol(rpc)]
    interface ITokenMessengerV2 {
        function depositForBurn(
            uint256 amount,
            uint32 destinationDomain,
            bytes32 mintRecipient,
            address burnToken,
            bytes32 destinationCaller,
            uint256 maxFee,
            uint32 minFinalityThreshold
        ) external;

        event DepositForBurn(
            address indexed burnToken,
            uint256 amount,
            address indexed depositor,
            bytes32 mintRecipient,
            uint32 destinationDomain,
            bytes32 destinationTokenMessenger,
            bytes32 destinationCaller,
            uint256 maxFee,
            uint32 indexed minFinalityThreshold,
            bytes hookData
        );
    }

    /// CCTP V2 `MessageTransmitterV2`: mints on the destination chain.
    #[sol(rpc)]
    interface IMessageTransmitterV2 {
        function receiveMessage(bytes message, bytes attestation)
            external returns (bool success);
        function usedNonces(bytes32 nonce) external view returns (uint256);
    }

    // ═══════════════════════════════════════════════════════════════════
    //  Multicall3 — batch multiple contract reads into a single eth_call
    // ═══════════════════════════════════════════════════════════════════

    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }

        struct Result {
            bool success;
            bytes returnData;
        }

        function aggregate3(Call3[] calldata calls)
            external payable returns (Result[] memory returnData);

        function getEthBalance(address addr)
            external view returns (uint256 balance);
    }
}

/// Selectors and topics of bindings outside PerpCity's own contracts.
#[cfg(test)]
mod abi_lock {
    use alloy::primitives::b256;
    use alloy::sol_types::{SolError, SolEvent};

    use super::*;

    #[test]
    fn v4_liquidity_overflow_selector_matches_the_pool_manager() {
        // LiquidityMath.addDelta in the v4-core dependency pinned by v1.0.0.
        assert_eq!(
            IPoolManagerState::SafeCastOverflow::SELECTOR,
            [0x93, 0xda, 0xfd, 0xf1]
        );
    }

    #[test]
    fn event_signatures_match_the_live_contracts() {
        // The topic0 the live PoolManager (0x360e68faccca8ca495c1b759fd9eee466db9fb32,
        // Arbitrum One) emits for every perp pool's liquidity change.
        assert_eq!(
            IPoolManagerState::ModifyLiquidity::SIGNATURE,
            "ModifyLiquidity(bytes32,address,int24,int24,int256,bytes32)"
        );
        assert_eq!(
            IPoolManagerState::ModifyLiquidity::SIGNATURE_HASH,
            b256!("f208f4912782fd25c7f114ca3723a2d5dd6f3bcc3ac8db5af63baa85f711d5ec")
        );
        // And for a pool's creation and its swaps.
        assert_eq!(
            IPoolManagerState::Initialize::SIGNATURE_HASH,
            b256!("dd466e674ea557f56295e2d0218a125ea4b4f0f6f3307b95f85e6110838d6438")
        );
        assert_eq!(
            IPoolManagerState::Swap::SIGNATURE_HASH,
            b256!("40e9cecb9f5f1f1c5b9c97dec2917b7ee92e57ba5563708daca94dd84ad7112f")
        );
        assert_eq!(
            IERC20::Transfer::SIGNATURE_HASH,
            b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef")
        );
        // The beacon's print, in the `v1` binding.
        assert_eq!(
            v1::IBeacon::IndexUpdated::SIGNATURE_HASH,
            b256!("acfc085c9be45d2b3f9e5c09a19d4a95749cc16939519c13e090de3a4cb192c6")
        );
    }
}
