//! On-chain contract bindings generated via Alloy's `sol!` macro.
//!
//! Two contract builds are live on Arbitrum One and the bindings cover both:
//!
//! - **build `58b42b7`** (the markets created before 2026-10-05): every
//!   function and struct in [`Perp`], and the tailed close events in
//!   [`PerpDeployedEvents`] plus `Perp::TakerClosed`;
//! - **`v0.2.2-upgradeable`** (tag `198559a`; the markets on factory
//!   `0x90C8cb83C4257156bf3eE0C9bB8f164B20A04da1`): the same views and
//!   trade entry points, plus what [`PerpV022`] declares — the partial
//!   `liquidate*` selectors, the untailed `TakerClosed`, the hooked pool
//!   and the UUPS surface. It has no `emas()`; the stored pair is read from
//!   storage slot 11 on both builds.
//!
//! Struct shapes, trade and view selectors, `createPerp` and `PerpCreated`
//! are identical across the two. A market's build is read from its pool
//! key: a `58b42b7` pool has no hook, a `v0.2.2` pool carries the
//! `PerpGuardHook`. Neither build is the audited `v1.0.0`, which has its
//! own bindings in [`v1`].
//!
//! Architecture: `PerpFactory` creates `Perp` contracts. There is no
//! `PerpManager` — each market is its own `Perp` contract (ERC721 for position
//! NFTs), identified by its contract address. Positions are keyed by `posId`
//! (the ERC721 token id) within that `Perp`. The SDK interacts with an
//! individual `Perp` contract for all trading and reads.
//!
//! Units (from `Structs.sol`): prices scaled by 2^96; margin/USD/fees in USDC
//! decimals (6); fee & margin-ratio params scaled by 1e6; funding & utilization
//! rates scaled by 1e18 per day. `BalanceDelta` packs `int128 amount0` (perp)
//! and `int128 amount1` (USD) into an `int256`; positive = asset, negative = debt.

// `sol!`-generated RPC methods mirror the Solidity arity; e.g.
// `PerpFactory::createPerp` legitimately takes 7 params, which trips clippy's
// `too_many_arguments` lint on generated code.
#![allow(clippy::too_many_arguments)]
#![doc = "\n\nThe design of this module: [`src/contracts/DESIGN.md`](https://github.com/StrobeLabs/perpcity-rust-sdk/blob/main/src/contracts/DESIGN.md)."]

use alloy::sol;

pub mod v1;

sol! {
    /// Uniswap V4 PoolManager surface used by the SDK.
    ///
    /// `extsload` feeds the local quoter and the maker-equity reads from
    /// block-pinned storage. `ModifyLiquidity` is the pool's liquidity
    /// event: perp pools are vanilla V4 pools, so a maker open/adjust emits
    /// it from the PoolManager with `sender` = the Perp and `salt` = the
    /// position id. `Initialize` and `Swap` state the pool's exact price and
    /// tick, which a liquidity change's amounts are computed at.
    #[sol(rpc)]
    interface IPoolManagerState {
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
