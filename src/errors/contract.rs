//! On-chain / protocol state errors.

use alloy::primitives::{Address, B256, Bytes, U256};
use thiserror::Error;

use super::PerpCityError;

/// Errors from querying on-chain protocol state.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ContractError {
    /// The position does not exist on-chain. Not transient.
    #[error("position not found: id={pos_id}")]
    PositionNotFound {
        /// The position ID that was not found.
        pos_id: U256,
    },

    /// The position exists but belongs to another account.
    ///
    /// Raised by writes that must own the position (transfer). The
    /// contract would revert `TransferFromIncorrectOwner`; checking first
    /// turns a wasted broadcast into a typed error. Not transient.
    #[error("position {pos_id} is owned by {owner}, not {caller}")]
    PositionNotOwned {
        /// The position ID.
        pos_id: U256,
        /// The account that actually owns it.
        owner: Address,
        /// The account that attempted the write.
        caller: Address,
    },

    /// A required module is not registered. Not transient: only
    /// governance registers one.
    #[error("module not registered: {module}")]
    ModuleNotRegistered {
        /// Name of the missing module.
        module: String,
    },

    /// An expected event was not found in the transaction receipt. Not
    /// transient: the receipt is final.
    #[error("event not found: {event_name}")]
    EventNotFound {
        /// Name of the missing event.
        event_name: String,
    },

    /// A mined v1 transaction lacks its expected event. Never transient.
    #[error("transaction {tx_hash} mined without {event}; do not retry")]
    MinedEventMissing {
        /// Final transaction hash.
        tx_hash: B256,
        /// Expected event signature.
        event: &'static str,
    },

    /// A successful receipt does not read as the chain wrote it: a
    /// matching event has invalid data, or its payouts name no one
    /// controller. Not transient: the transaction mined.
    #[error("invalid event in transaction {tx_hash}: {reason}")]
    MinedEventInvalid {
        /// Final transaction hash.
        tx_hash: B256,
        /// Event decoding, arithmetic or attribution failure.
        reason: String,
    },

    /// A mined transaction's payouts are unread: a read of the withdrawal
    /// controller that served it failed. Not transient: the transaction
    /// mined and is not to be sent again. `source` says whether reading
    /// again can succeed;
    /// [`MarketReader::receipt_emitters`](crate::MarketReader::receipt_emitters)
    /// reads again.
    #[error("transaction {tx_hash} mined; its payout controller could not be read")]
    MinedControllerUnread {
        /// Final transaction hash.
        tx_hash: B256,
        /// The failed read.
        #[source]
        source: Box<PerpCityError>,
    },

    /// A contract read reverted with fewer than four bytes. Not transient.
    #[error("contract read reverted without a selector: {data}")]
    RevertedWithoutSelector {
        /// The complete return data, including an empty payload.
        data: Bytes,
    },

    /// A multicall returned unexpected results (wrong count or subcall failure).
    /// Not transient: the batch's shape or a subcall, not the transport.
    #[error("multicall failed: {reason}")]
    MulticallFailed {
        /// What went wrong.
        reason: String,
    },

    /// The endpoint returned no head block. Transient while the node catches up.
    #[error("the endpoint returned no head block")]
    HeadUnavailable,

    /// A live market event was removed or a delivered rotation was missing
    /// from backfill. Not transient for this feed.
    /// Recover from canonical history before subscribing again.
    #[error("market feed invalidated at block {block} ({hash})")]
    MarketFeedInvalidated {
        /// Height of the block previously seen by the feed.
        block: u64,
        /// Hash of the block previously seen by the feed.
        hash: B256,
    },

    /// The subscription buffer overflowed. Non-transient for this feed. Resume from a checkpoint.
    #[error("market feed skipped {skipped} subscription notifications")]
    MarketFeedLagged {
        /// Raw notifications lost before the next read.
        skipped: u64,
    },

    /// A numbered block header the read needed to pin to was not available from the
    /// RPC endpoint (e.g. a lagging load-balanced replica). Transient: the
    /// replica catches up.
    #[error("block {number} header unavailable from RPC")]
    BlockUnavailable {
        /// The block number whose header was requested.
        number: u64,
    },

    /// The endpoint serves block `number`'s header but has pruned the
    /// state behind it: a full node asked for a block outside its window.
    /// Retrying gets the same answer; an archive endpoint is the fix. Not
    /// transient.
    #[error("block {number} state unavailable from RPC (pruned; needs an archive endpoint)")]
    StateUnavailable {
        /// The pinned block whose state the endpoint no longer holds.
        number: u64,
    },

    /// The RPC endpoint refused an `eth_getLogs` request that no narrower
    /// range fixes: a single block it still rejects, or a method, parse or
    /// auth error. Retrying the same request gets the same answer. Not
    /// transient.
    #[error("eth_getLogs rejected for blocks {from_block}..={to_block}")]
    LogsRejected {
        /// First block of the refused request.
        from_block: u64,
        /// Last block of the refused request.
        to_block: u64,
        /// The server's answer.
        #[source]
        source: alloy::transports::TransportError,
    },

    /// A raw storage read (`eth_getStorageAt`, `extsload`)
    /// failed or returned an unexpected shape.
    ///
    /// The transport error, when one exists, is preserved as the source
    /// (behind an `Arc` so a single failed read shared by several positions
    /// keeps its cause on every affected result). Transient when the transport
    /// failed to deliver an execution answer. A revert or malformed row is permanent.
    #[error("storage read failed: {context}")]
    StorageReadFailed {
        /// What was being read.
        context: String,
        /// The underlying transport error, if the failure came from RPC.
        #[source]
        source: Option<std::sync::Arc<alloy::transports::TransportError>>,
    },

    /// The endpoint serves another chain than the reader was built for, so
    /// every address the reader holds would name another chain's contract.
    /// Not transient: the endpoint or the deployments are misconfigured.
    #[error("endpoint serves chain {served}, the reader was built for chain {expected}")]
    WrongChain {
        /// The chain the reader's deployments describe.
        expected: u64,
        /// The chain the endpoint answered `eth_chainId` with.
        served: u64,
    },

    /// The proxy's implementation at this block differs from the one configured for approval.
    /// Non-transient for this block and deployment.
    #[error("market {perp} at block {block} runs implementation {actual}, expected {expected}")]
    UnexpectedImplementation {
        /// The market proxy.
        perp: Address,
        /// The block whose hash pinned the storage read.
        block: u64,
        /// The configured Perp implementation.
        expected: Address,
        /// The implementation in the proxy's ERC-1967 slot.
        actual: Address,
    },

    /// The market has no matching registration with the configured v1 guard hook.
    /// Non-transient for this deployment. The guard registers each pool once during market creation.
    #[error(
        "market {perp} has no matching registration with the configured v1 guard hook (pool hook {hook})"
    )]
    UnknownBuild {
        /// The market.
        perp: Address,
        /// The hook its pool key names.
        hook: Address,
    },
}
