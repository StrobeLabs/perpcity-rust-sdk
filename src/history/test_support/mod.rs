//! An in-memory JSON-RPC node for testing the log readers.
//!
//! [`FakeNode`] answers `eth_getLogs` from a fixed log set, rejects any
//! range wider than its span limit or holding more logs than its result
//! limit the way a capped provider does, and records every range it was
//! asked for, so tests can check that a scan covers its range exactly once.
//!
//! Public under the `test-utils` feature, so a crate building on the
//! history readers can test its own scans against the same node. The
//! rows a fold's tests are written with, and the law they are held to,
//! are in [`tape`].

pub mod tape;

use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use alloy::network::Ethereum;
use alloy::primitives::{Address, B256, Bytes, Log as PrimitiveLog, LogData, keccak256};
use alloy::providers::RootProvider;
use alloy::rpc::client::RpcClient;
use alloy::rpc::json_rpc::{
    ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload,
};
use alloy::rpc::types::{Block, Filter, Log, TransactionRequest};
use alloy::sol_types::{SolCall, SolEvent, SolValue};
use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
use serde_json::value::RawValue;
use tower::Service;

use crate::client::{ARBITRUM_CHAIN_ID, ChainDeployments};
use crate::contracts::v1::{Perp, PerpGuardHook, PoolKey};

/// How the node answers an `eth_getLogs` range it accepts.
#[derive(Debug, Clone, Copy)]
pub enum Mode {
    /// Serve the logs in range.
    Serve,
    /// Fail every request with this HTTP status.
    Http(u16),
    /// Answer every request with this JSON-RPC error code and message.
    RpcError(i64, &'static str),
}

#[derive(Debug, Default)]
struct State {
    requests: Vec<(u64, u64)>,
    header_reads: Vec<u64>,
    in_flight: usize,
    peak_in_flight: usize,
}

/// Counts a request as in flight until its answer future completes or is
/// dropped.
struct InFlight(Arc<Mutex<State>>);

impl InFlight {
    fn new(state: Arc<Mutex<State>>) -> Self {
        let mut locked = state.lock().unwrap();
        locked.in_flight += 1;
        locked.peak_in_flight = locked.peak_in_flight.max(locked.in_flight);
        drop(locked);
        Self(state)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.lock().unwrap().in_flight -= 1;
    }
}

/// In-memory node. Clones share the request log.
#[derive(Debug, Clone)]
pub struct FakeNode {
    logs: Arc<Vec<Log>>,
    max_span: u64,
    registered_market: Option<Address>,
    max_results: usize,
    mode: Mode,
    head: Option<u64>,
    latency: Option<Duration>,
    state: Arc<Mutex<State>>,
}

impl FakeNode {
    /// A node holding `logs` that accepts ranges of at most `max_span`
    /// blocks.
    pub fn new(logs: Vec<Log>, max_span: u64) -> Self {
        Self {
            logs: Arc::new(logs),
            registered_market: None,
            max_span,
            max_results: usize::MAX,
            mode: Mode::Serve,
            head: None,
            latency: None,
            state: Arc::default(),
        }
    }

    /// Serve an Arbitrum One pool key and its canonical guard registration for market-read tests.
    pub fn with_registered_market(mut self, perp: Address) -> Self {
        self.registered_market = Some(perp);
        self
    }

    /// Delay every answer by `latency` (tokio time, so paused-clock tests
    /// measure concurrency deterministically).
    pub fn with_latency(mut self, latency: Duration) -> Self {
        self.latency = Some(latency);
        self
    }

    /// The chain head the node reports to `eth_blockNumber`; without one
    /// it reports the highest stored log's block, or 0 with no logs.
    pub fn with_head(mut self, head: u64) -> Self {
        self.head = Some(head);
        self
    }

    /// Reject any range that holds more than `max_results` logs.
    pub fn with_max_results(mut self, max_results: usize) -> Self {
        self.max_results = max_results;
        self
    }

    /// Answer every accepted range per `mode` instead of serving logs.
    pub fn with_mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self
    }

    /// An alloy provider backed by this node.
    pub fn provider(&self) -> RootProvider<Ethereum> {
        RootProvider::new(RpcClient::new(self.clone(), true))
    }

    /// Every `eth_getLogs` range requested, in order.
    pub fn requests(&self) -> Vec<(u64, u64)> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Every block whose header was read, in order.
    pub fn header_reads(&self) -> Vec<u64> {
        self.state.lock().unwrap().header_reads.clone()
    }

    /// The most requests that were ever in flight at once.
    pub fn peak_in_flight(&self) -> usize {
        self.state.lock().unwrap().peak_in_flight
    }

    fn answer(
        &self,
        method: &str,
        params: Option<&RawValue>,
    ) -> Result<ResponsePayload, TransportError> {
        match method {
            "eth_chainId" => {
                let id = self
                    .registered_market
                    .map_or(CHAIN_ID, |_| ARBITRUM_CHAIN_ID);
                Ok(success(&format!("0x{id:x}")))
            }
            "eth_call" if self.registered_market.is_some() => {
                let (request, _): (TransactionRequest, serde_json::Value) =
                    serde_json::from_str(params.unwrap().get()).unwrap();
                let input = request.input.input().unwrap();
                let hook = ChainDeployments::ARBITRUM.v1_perp_guard_hook;
                let key = PoolKey {
                    currency0: Address::ZERO,
                    currency1: Address::ZERO,
                    fee: Default::default(),
                    tickSpacing: 30i32.try_into().unwrap(),
                    hooks: hook,
                };
                let result = if input.as_ref() == Perp::poolKeyCall::SELECTOR {
                    Perp::poolKeyCall::abi_encode_returns(&key)
                } else {
                    assert_eq!(request.to.unwrap().to(), Some(&hook));
                    let query = PerpGuardHook::perpsCall::abi_decode(input).unwrap();
                    assert_eq!(query.poolId, keccak256(key.abi_encode()));
                    PerpGuardHook::perpsCall::abi_encode_returns(&self.registered_market.unwrap())
                };
                Ok(success(&Bytes::from(result)))
            }
            "eth_blockNumber" => {
                let head = self.head.unwrap_or_else(|| {
                    self.logs
                        .iter()
                        .filter_map(|log| log.block_number)
                        .max()
                        .unwrap_or(0)
                });
                Ok(success(&format!("0x{head:x}")))
            }
            "eth_getBlockByNumber" => {
                let (tag, _full): (String, bool) =
                    serde_json::from_str(params.unwrap().get()).unwrap();
                let number = parse_quantity(&tag);
                self.state.lock().unwrap().header_reads.push(number);
                let mut block = Block::<B256>::default();
                block.header.hash = hash_of(number);
                block.header.inner.number = number;
                block.header.inner.timestamp = timestamp_of(number);
                Ok(success(&block))
            }
            "eth_getLogs" => {
                let (filter,): (Filter,) = serde_json::from_str(params.unwrap().get()).unwrap();
                let from = filter.get_from_block().unwrap();
                let to = filter.get_to_block().unwrap();
                self.state.lock().unwrap().requests.push((from, to));
                match self.mode {
                    Mode::Serve => {}
                    Mode::Http(status) => {
                        return Err(TransportErrorKind::http_error(status, String::new()));
                    }
                    Mode::RpcError(code, message) => {
                        return Ok(ResponsePayload::Failure(ErrorPayload {
                            code,
                            message: message.into(),
                            data: None,
                        }));
                    }
                }
                if to - from + 1 > self.max_span {
                    return Ok(ResponsePayload::Failure(ErrorPayload {
                        code: -32_602,
                        message: format!("block range exceeds {}", self.max_span).into(),
                        data: None,
                    }));
                }
                let logs: Vec<&Log> = self
                    .logs
                    .iter()
                    .filter(|log| {
                        let block = log.block_number.unwrap();
                        (from..=to).contains(&block)
                            && filter.matches_address(log.address())
                            && filter.matches_topics(log.topics())
                    })
                    .collect();
                if logs.len() > self.max_results {
                    return Ok(ResponsePayload::Failure(ErrorPayload {
                        code: -32_005,
                        message: format!("query returned more than {} results", self.max_results)
                            .into(),
                        data: None,
                    }));
                }
                Ok(success(&logs))
            }
            other => panic!("FakeNode does not serve {other}"),
        }
    }
}

impl Service<RequestPacket> for FakeNode {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        let RequestPacket::Single(req) = req else {
            panic!("FakeNode does not serve batches");
        };
        // Answered at submission so `requests()` records issue order; the
        // latency and the in-flight window play out in the future.
        let answer = self.answer(req.method(), req.params());
        let id = req.id().clone();
        let in_flight = InFlight::new(Arc::clone(&self.state));
        let latency = self.latency;
        Box::pin(async move {
            let _in_flight = in_flight;
            if let Some(latency) = latency {
                tokio::time::sleep(latency).await;
            }
            answer.map(|payload| ResponsePacket::Single(Response { id, payload }))
        })
    }
}

/// The chain id the node reports.
pub const CHAIN_ID: u64 = 31_337;

/// The timestamp the node reports for a block.
pub fn timestamp_of(block: u64) -> u64 {
    1_700_000_000 + block / 4
}

/// The header hash the node reports for a block: a function of the
/// number, so a recording's tip hash can be checked against it.
pub fn hash_of(block: u64) -> B256 {
    let mut hash = B256::from(alloy::primitives::U256::from(block));
    hash.0[0] = 0xB1;
    hash
}

/// A mined log from `address` with one topic, the given data, and no
/// block timestamp.
pub fn mined_log(address: Address, topic0: B256, data: Bytes, block: u64, index: u64) -> Log {
    Log {
        inner: PrimitiveLog {
            address,
            data: LogData::new_unchecked(vec![topic0], data),
        },
        block_hash: Some(B256::with_last_byte(1)),
        block_number: Some(block),
        block_timestamp: None,
        transaction_hash: Some(B256::with_last_byte(2)),
        transaction_index: Some(0),
        log_index: Some(index),
        removed: false,
    }
}

/// A mined log from `address` carrying a typed `event`, as a node returns
/// it, with or without its block timestamp.
pub fn mined_event_log<E: SolEvent>(
    event: &E,
    address: Address,
    block: u64,
    index: u64,
    timestamp: Option<u64>,
) -> Log {
    Log {
        inner: PrimitiveLog {
            address,
            data: event.encode_log_data(),
        },
        block_hash: Some(B256::with_last_byte(1)),
        block_number: Some(block),
        block_timestamp: timestamp,
        transaction_hash: Some(B256::with_last_byte(3)),
        transaction_index: Some(0),
        log_index: Some(index),
        removed: false,
    }
}

fn success<T: serde::Serialize>(value: &T) -> ResponsePayload {
    ResponsePayload::Success(serde_json::value::to_raw_value(value).unwrap())
}

fn parse_quantity(hex: &str) -> u64 {
    u64::from_str_radix(hex.trim_start_matches("0x"), 16).unwrap()
}
