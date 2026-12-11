//! Live market event feed over WebSocket.
//!
//! [`MarketFeed`] subscribes to a single `Perp` market, its `Beacon` and,
//! on `v1.0.0`, its withdrawal controller via [`WsManager`], and decodes
//! raw logs into typed [`MarketEvent`] values as the tape decodes them.
//! Consumers call [`MarketFeed::next()`] in a loop to receive real-time market
//! data with zero per-read RPC cost, or [`MarketFeed::next_stamped()`] for
//! the same event as the tape row a scan would have produced.
//!
//! There is no `perp_id`: each market is its own `Perp` contract, so the
//! address filter alone scopes the stream to one market (plus its beacon's
//! `IndexUpdated` and its controller's payouts).
//!
//! # Example
//!
//! ```rust,no_run
//! use perpcity_sdk::MarketReader;
//! use perpcity_sdk::feeds::MarketFeed;
//! use perpcity_sdk::transport::ws::{WsManager, ReconnectConfig};
//!
//! # async fn example(market: MarketReader) -> perpcity_sdk::Result<()> {
//! let ws = WsManager::connect("wss://arb-rpc.example.com", ReconnectConfig::default()).await?;
//!
//! let mut feed = MarketFeed::subscribe(&ws, market.tape_addresses().await?).await?;
//! while let Some(event) = feed.next().await {
//!     println!("{event:?}");
//! }
//! # Ok(())
//! # }
//! ```

use std::collections::{HashSet, VecDeque};

use alloy::primitives::{Address, B256};
use alloy::providers::{Provider, RootProvider};
use alloy::pubsub::Subscription;
use alloy::rpc::types::{Filter, Log};
use tokio::sync::broadcast::error::RecvError;

use crate::errors::{ContractError, Result, ValidationError};
use crate::events::MarketEvent;
use crate::history::{TapeAddresses, TapeEvent, get_logs_chunked};
use crate::transport::ws::{LogFilters, LogLease, WsManager};

/// A filtered stream of decoded [`MarketEvent`]s for a single perp.
///
/// Created via [`MarketFeed::subscribe()`]. Call [`next()`](MarketFeed::next)
/// in a loop to receive events. Returns `None` when the WebSocket
/// connection is lost.
#[derive(Debug)]
pub struct MarketFeed {
    provider: RootProvider,
    filters: LogFilters,
    subscription: Option<(LogLease, Subscription<Log>)>,
    // A replacement subscription starts before its backfill ends. Only those
    // overlapping log identities are suppressed, so forked blocks remain visible.
    overlap: HashSet<(B256, u64)>,
    replay: VecDeque<Log>,
    replay_through: u64,
    // Range to recover, anchored to the last delivered rotation when live.
    refresh: Option<(u64, Option<(u64, B256)>)>,
    addresses: TapeAddresses,
}

impl MarketFeed {
    /// Subscribe to events for a single perp market.
    ///
    /// Creates a WebSocket log subscription filtered to the market's perp,
    /// its beacons and its withdrawal controllers
    /// ([`TapeAddresses::emitters`]). `addresses` says which contract
    /// emitted a log, which is how it decodes
    /// ([`MarketReader::tape_addresses`](crate::MarketReader::tape_addresses)
    /// reads them).
    pub async fn subscribe(ws: &WsManager, addresses: TapeAddresses) -> crate::Result<Self> {
        Self::with_provider(ws.provider().clone(), ws.filters.clone(), addresses).await
    }

    async fn with_provider(
        provider: RootProvider,
        filters: LogFilters,
        addresses: TapeAddresses,
    ) -> Result<Self> {
        let subscription = filters.listen(&provider, feed_filter(&addresses)).await?;
        let mut feed = Self {
            provider,
            filters,
            subscription: Some(subscription),
            addresses,
            overlap: HashSet::new(),
            replay: VecDeque::new(),
            replay_through: 0,
            refresh: None,
        };
        // A caller can hold its inventory before subscribing. Recover missed
        // changes, but start the live event stream at the subscription's head.
        if let Some(after) = feed
            .addresses
            .controller_block
            .and_then(|n| n.checked_add(1))
        {
            let head = feed.provider.get_block_number().await?;
            if after <= head {
                let changes = Filter::new()
                    .address(feed.addresses.perp)
                    .event_signature(TapeAddresses::ROTATION_TOPICS.to_vec());
                for log in get_logs_chunked(&feed.provider, &changes, after, head).await? {
                    if feed.addresses.follow_rotation(&log)?.is_some() {
                        feed.refresh = Some((head, None));
                    }
                }
            }
        }
        Ok(feed)
    }

    /// Subscribe before backfilling so emitters discovered in a rotation
    /// can supply logs from its own block.
    async fn refresh(&mut self, from: u64, anchor: Option<(u64, B256)>) -> Result<()> {
        let mut addresses = self.addresses.clone();
        loop {
            let filter = feed_filter(&addresses);
            let subscription = self.filters.listen(&self.provider, filter.clone()).await?;
            let head = self.provider.get_block_number().await?;
            if head < from {
                return Err(ContractError::BlockUnavailable { number: from }.into());
            }
            let logs = get_logs_chunked(&self.provider, &filter, from, head).await?;
            if let Some((index, hash)) = anchor
                && !logs.iter().any(|log| {
                    log.block_number == Some(from)
                        && log.log_index == Some(index)
                        && log.block_hash == Some(hash)
                })
            {
                self.subscription = None;
                return Err(ContractError::MarketFeedInvalidated { block: from, hash }.into());
            }
            let mut expanded = false;
            for log in &logs {
                expanded |= addresses.follow_rotation(log)?.is_some();
            }
            if expanded {
                continue;
            }
            self.replay_through = head;
            self.overlap = logs
                .iter()
                .filter_map(|log| log.block_hash.zip(log.log_index))
                .collect();
            self.replay = logs
                .into_iter()
                .filter(|log| {
                    anchor.is_none_or(|(index, _)| {
                        log.block_number.zip(log.log_index) > Some((from, index))
                    })
                })
                .collect();
            self.addresses = addresses;
            self.subscription = Some(subscription);
            self.refresh = None;
            return Ok(());
        }
    }

    /// Receive the next decoded event for this market.
    ///
    /// Blocks until a recognized event arrives. `None` means the WebSocket
    /// connection is lost or the feed has been invalidated. A log from an
    /// address that is not the market's is skipped silently; the market's
    /// own contracts emit nothing outside the vocabulary.
    ///
    /// A `Some(Err(_))` is a log of *this* vocabulary that would not
    /// decode, or a topic the market's contract emitted that its ABI
    /// does not have. It is surfaced rather than skipped: the feed would
    /// otherwise show a caller a stream with a hole in it, and only the
    /// caller can decide whether to carry on. The feed does carry on — the
    /// next `next` reads the following log. A subscription or backfill error
    /// during rotation is returned to the caller. The next read retries that handoff.
    /// A removed event or a rotation missing from backfill closes the feed
    /// with [`ContractError::MarketFeedInvalidated`]. A subscription overflow
    /// closes it with [`ContractError::MarketFeedLagged`] and the number of skipped
    /// notifications. Resume from the last canonical checkpoint in either case.
    pub async fn next(&mut self) -> Option<Result<MarketEvent>> {
        Some(self.next_decoded().await?.map(|(_, event)| event))
    }

    /// [`Self::next`], with the event stamped as the tape would stamp it:
    /// block, block hash, log index, timestamp and transaction.
    ///
    /// This is the feed for a fold that orders on chain point or pairs the
    /// logs of one transaction: each row is the [`TapeEvent`] a scan would
    /// have built from the same log, so the fold never knows which tense fed
    /// it. The event *set* is the subscription's, the perp, its beacon and
    /// its controllers; the PoolManager's events that
    /// [`History::market_tape`](crate::history::History::market_tape) also
    /// carries are not on this feed, so a fold that needs the pool live
    /// follows the lagged tail through the handle until a feed over the
    /// PoolManager too exists. When the subscription's log omits its block
    /// timestamp, the header is read from `provider` by the log's block hash.
    ///
    /// `None` and `Some(Err)` as on [`Self::next`]; the header read's own
    /// failure comes back as its error.
    pub async fn next_stamped<P: Provider>(
        &mut self,
        provider: &P,
    ) -> Option<crate::Result<TapeEvent>> {
        let decoded = self.next_decoded().await?;
        Some(
            async {
                let (log, event) = decoded?;
                let timestamp = match log.block_timestamp {
                    Some(timestamp) => timestamp,
                    None => {
                        let (number, hash) =
                            log.block_number.zip(log.block_hash).ok_or_else(|| {
                                ValidationError::DecodeFailed {
                                    context: format!(
                                        "market event log from {} is not mined",
                                        log.address()
                                    ),
                                }
                            })?;
                        provider
                            .get_block_by_hash(hash)
                            .await?
                            .ok_or(ContractError::BlockUnavailable { number })?
                            .header
                            .timestamp
                    }
                };
                Ok(TapeEvent::stamped(&log, event, timestamp)?)
            }
            .await,
        )
    }

    /// The next log of this vocabulary and what it decoded to, skipping
    /// the logs that are not ours.
    async fn next_decoded(&mut self) -> Option<Result<(Log, MarketEvent)>> {
        loop {
            self.subscription.as_ref()?;
            if let Some((from, anchor)) = self.refresh
                && let Err(error) = self.refresh(from, anchor).await
            {
                return Some(Err(error));
            }
            let log = match self.replay.pop_front() {
                Some(log) => log,
                None => {
                    let log = match self.subscription.as_mut()?.1.recv().await {
                        Ok(log) => log,
                        Err(RecvError::Lagged(skipped)) => {
                            self.subscription = None;
                            return Some(Err(ContractError::MarketFeedLagged { skipped }.into()));
                        }
                        Err(RecvError::Closed) => return None,
                    };
                    if log
                        .block_number
                        .is_some_and(|number| number > self.replay_through)
                    {
                        self.overlap.clear();
                    }
                    if !log.removed
                        && log
                            .block_hash
                            .zip(log.log_index)
                            .is_some_and(|id| self.overlap.remove(&id))
                    {
                        continue;
                    }
                    log
                }
            };
            let event = match self.addresses.decode(&log) {
                Ok(Some(event)) => event,
                Ok(None) => continue,
                Err(error) => return Some(Err(error.into())),
            };
            if log.removed {
                self.subscription = None;
                let error = match log.block_number.zip(log.block_hash) {
                    Some((block, hash)) => {
                        ContractError::MarketFeedInvalidated { block, hash }.into()
                    }
                    None => ValidationError::DecodeFailed {
                        context: "removed market log has no block identity".into(),
                    }
                    .into(),
                };
                return Some(Err(error));
            }
            match self.addresses.follow_rotation(&log) {
                Ok(Some(_)) => {
                    let Some((number, anchor)) =
                        log.block_number.zip(log.log_index.zip(log.block_hash))
                    else {
                        self.subscription = None;
                        return Some(Err(ValidationError::DecodeFailed {
                            context: "live rotation has no mined position".into(),
                        }
                        .into()));
                    };
                    self.refresh = Some((number, Some(anchor)));
                }
                Ok(None) => {}
                Err(error) => return Some(Err(error.into())),
            }
            return Some(Ok((log, event)));
        }
    }

    /// The `Perp` market address this feed is subscribed to.
    pub fn perp(&self) -> Address {
        self.addresses.perp
    }
}

fn feed_filter(addresses: &TapeAddresses) -> Filter {
    Filter::new().address(addresses.emitters().collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use alloy::primitives::U256;
    use alloy::pubsub::{ConnectionHandle, ConnectionInterface, PubSubConnect};
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::TransportResult;
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use super::*;
    use crate::constants::Q96;
    use crate::contracts::v1::{IBeacon, Perp, WithdrawalController};
    use crate::errors::PerpCityError;
    use crate::history::test_support::mined_event_log;

    struct Node(mpsc::UnboundedSender<ConnectionInterface>);

    impl PubSubConnect for Node {
        fn is_local(&self) -> bool {
            true
        }
        async fn connect(&self) -> TransportResult<ConnectionHandle> {
            let (handle, interface) = ConnectionHandle::new();
            self.0.send(interface).unwrap();
            Ok(handle)
        }
    }

    async fn reply(socket: &mut ConnectionInterface, method: &str, result: Value) -> Value {
        loop {
            let raw = socket.recv_from_frontend().await.unwrap();
            let request: Value = serde_json::from_str(raw.get()).unwrap();
            if request["method"] == "eth_unsubscribe" {
                continue;
            }
            assert_eq!(request["method"], method);
            socket
                .send_to_frontend(
                    serde_json::from_str(
                        &json!({
                            "jsonrpc": "2.0", "id": request["id"], "result": result,
                        })
                        .to_string(),
                    )
                    .unwrap(),
                )
                .unwrap();
            return request["params"].clone();
        }
    }

    fn notify(socket: &ConnectionInterface, subscription: &str, log: &Log) {
        socket
            .send_to_frontend(
                serde_json::from_str(
                    &json!({
                        "jsonrpc":"2.0", "method":"eth_subscription",
                        "params": {"subscription":subscription, "result":log}
                    })
                    .to_string(),
                )
                .unwrap(),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn simultaneous_listeners_share_one_subscription_until_the_last_drops() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = ClientBuilder::default().pubsub(Node(tx)).await.unwrap();
        let provider = RootProvider::new(client);
        let mut socket = rx.recv().await.unwrap();
        let (advance, advanced) = tokio::sync::oneshot::channel();
        let address = Address::repeat_byte(1);
        let server = tokio::spawn(async move {
            reply(&mut socket, "eth_subscribe", json!("0x1")).await;
            let event = WithdrawalController::ClaimPaused { claimId: U256::ONE };
            notify(
                &socket,
                "0x1",
                &mined_event_log(&event, address, 12, 0, Some(100)),
            );
            advanced.await.unwrap();
            notify(
                &socket,
                "0x1",
                &mined_event_log(&event, address, 12, 1, Some(100)),
            );
            let raw = socket.recv_from_frontend().await.unwrap();
            let request: Value = serde_json::from_str(raw.get()).unwrap();
            assert_eq!(
                request["method"], "eth_unsubscribe",
                "one server subscription, closed once"
            );
            assert_eq!(request["params"], json!(["0x1"]));
        });
        let filters = LogFilters::default();
        let filter = Filter::new().address(address);
        let work = async {
            let (first, second) = tokio::join!(
                biased;
                filters.listen(&provider, filter.clone()),
                filters.listen(&provider, filter),
            );
            let (first_lease, mut first) = first.unwrap();
            let (second_lease, mut second) = second.unwrap();
            assert_eq!(
                first.recv().await.unwrap().log_index,
                Some(0),
                "the first listener keeps the buffered log"
            );
            drop((first, first_lease));
            advance.send(()).unwrap();
            while second.recv().await.unwrap().log_index != Some(1) {}
            drop((second, second_lease));
            server.await.unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), work)
            .await
            .expect("one subscription served both listeners");
    }

    #[tokio::test]
    async fn a_live_rotation_backfills_its_own_transaction_and_deduplicates_the_overlap() {
        let perp = Address::repeat_byte(1);
        let old = Address::repeat_byte(2);
        let new = Address::repeat_byte(3);
        let market = TapeAddresses {
            perp,
            beacon: Address::repeat_byte(4),
            beacon_history: Default::default(),
            pool_manager: Address::repeat_byte(5),
            pool_id: B256::ZERO,
            withdrawal_controller: Some(old),
            controller_starts: Default::default(),
            last_controller_rotation: None,
            controller_block: None,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = ClientBuilder::default().pubsub(Node(tx)).await.unwrap();
        let provider = RootProvider::new(client);
        let mut socket = rx.recv().await.unwrap();
        let server = tokio::spawn(async move {
            let rotation = mined_event_log(
                &Perp::SetWithdrawalController { controller: new },
                perp,
                10,
                0,
                Some(100),
            );
            let claim = WithdrawalController::ClaimPaused { claimId: U256::ONE };
            let new_claim = mined_event_log(&claim, new, 10, 1, Some(100));
            let old_claim = mined_event_log(&claim, old, 10, 2, Some(100));
            let mut later = mined_event_log(&claim, new, 11, 0, Some(101));
            later.block_hash = Some(B256::with_last_byte(11));
            reply(&mut socket, "eth_subscribe", json!("0x1")).await;
            notify(&socket, "0x1", &rotation);
            let expanded = reply(&mut socket, "eth_subscribe", json!("0x2")).await;
            assert!(
                expanded[1]["address"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(new))
            );
            // The new controller's first claim was already mined before resubscribing.
            // One overlapping old claim is also delivered by the new subscription.
            notify(&socket, "0x2", &old_claim);
            notify(&socket, "0x2", &later);
            reply(&mut socket, "eth_blockNumber", json!("0xa")).await;
            reply(
                &mut socket,
                "eth_getLogs",
                json!([rotation, new_claim, old_claim]),
            )
            .await;
            socket
        });
        let mut feed = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            MarketFeed::with_provider(provider.clone(), LogFilters::default(), market),
        )
        .await
        .expect("subscription")
        .unwrap();
        let mut rows = Vec::new();
        for _ in 0..4 {
            rows.push(
                tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    feed.next_stamped(&provider),
                )
                .await
                .expect("next live or backfilled row")
                .unwrap()
                .unwrap(),
            );
        }
        let _socket = server.await.unwrap();
        assert_eq!(
            rows.iter().map(|row| row.emitter).collect::<Vec<_>>(),
            [perp, new, old, new]
        );
        assert_eq!(
            rows.iter()
                .map(|row| (row.block_number, row.log_index))
                .collect::<Vec<_>>(),
            [(10, 0), (10, 1), (10, 2), (11, 0)]
        );
    }

    #[tokio::test]
    async fn a_live_feed_switches_beacons_and_closes_on_a_removed_print() {
        verify_beacon_handoff(true).await;
    }

    #[tokio::test]
    async fn a_live_feed_closes_when_backfill_omits_the_rotation() {
        verify_beacon_handoff(false).await;
    }

    fn beacon_market(perp: Address, beacon: Address) -> TapeAddresses {
        TapeAddresses {
            perp,
            beacon,
            beacon_history: Default::default(),
            pool_manager: Address::repeat_byte(4),
            pool_id: B256::ZERO,
            withdrawal_controller: None,
            controller_starts: Default::default(),
            last_controller_rotation: None,
            controller_block: None,
        }
    }

    #[tokio::test]
    async fn subscription_overflow_reports_the_gap_before_returning_a_later_event() {
        let perp = Address::repeat_byte(1);
        let beacon = Address::repeat_byte(2);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = ClientBuilder::default().pubsub(Node(tx)).await.unwrap();
        let provider = RootProvider::new(client);
        let mut socket = rx.recv().await.unwrap();
        let (feed, _) = tokio::join!(
            MarketFeed::with_provider(
                provider.clone(),
                LogFilters::default(),
                beacon_market(perp, beacon)
            ),
            reply(&mut socket, "eth_subscribe", json!("0x1")),
        );
        let mut feed = feed.unwrap();
        let rotation = Perp::SetBeacon {
            beacon: Address::repeat_byte(3),
        };
        notify(
            &socket,
            "0x1",
            &mined_event_log(&rotation, perp, 10, 0, Some(100)),
        );
        let print = IBeacon::IndexUpdated { index: Q96 };
        for index in 1..=16 {
            notify(
                &socket,
                "0x1",
                &mined_event_log(&print, beacon, 10, index, Some(100)),
            );
        }
        // The RPC response follows all 17 notifications on the same connection.
        let (head, _) = tokio::join!(
            provider.get_block_number(),
            reply(&mut socket, "eth_blockNumber", json!("0xa"))
        );
        head.unwrap();

        let error = feed.next_stamped(&provider).await.unwrap().unwrap_err();
        assert!(matches!(
            error,
            PerpCityError::Contract(ContractError::MarketFeedLagged { skipped: 1 })
        ));
        assert!(!error.is_transient());
        assert!(feed.next().await.is_none());
    }

    async fn verify_beacon_handoff(rotation_in_backfill: bool) {
        let perp = Address::repeat_byte(1);
        let old = Address::repeat_byte(2);
        let new = Address::repeat_byte(3);
        let market = beacon_market(perp, old);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = ClientBuilder::default().pubsub(Node(tx)).await.unwrap();
        let provider = RootProvider::new(client);
        let mut socket = rx.recv().await.unwrap();
        let at = Some(100);
        let rotation = mined_event_log(&Perp::SetBeacon { beacon: new }, perp, 10, 0, at);
        let print = IBeacon::IndexUpdated { index: Q96 };
        let old_print = mined_event_log(&print, old, 10, 1, at);
        let new_print = mined_event_log(&print, new, 10, 2, at);
        let hash = new_print.block_hash.unwrap();
        let server = tokio::spawn(async move {
            reply(&mut socket, "eth_subscribe", json!("0x1")).await;
            notify(&socket, "0x1", &rotation);
            let expanded = reply(&mut socket, "eth_subscribe", json!("0x2")).await;
            assert!(
                expanded[1]["address"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(new))
            );
            reply(&mut socket, "eth_blockNumber", json!("0xa")).await;
            let backfill = if rotation_in_backfill {
                json!([rotation, old_print, new_print])
            } else {
                json!([old_print, new_print])
            };
            reply(&mut socket, "eth_getLogs", backfill).await;
            if rotation_in_backfill {
                let mut removed = new_print;
                removed.removed = true;
                removed.block_timestamp = None;
                notify(&socket, "0x2", &removed);
            }
            socket
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut feed =
                MarketFeed::with_provider(provider.clone(), LogFilters::default(), market)
                    .await
                    .unwrap();
            let rotation = feed.next_stamped(&provider).await.unwrap().unwrap();
            assert_eq!(rotation.emitter, perp);
            if rotation_in_backfill {
                let print = feed.next_stamped(&provider).await.unwrap().unwrap();
                assert_eq!((print.emitter, print.log_index), (new, 2));
            }
            let error = feed.next_stamped(&provider).await.unwrap().unwrap_err();
            assert!(matches!(
                error,
                PerpCityError::Contract(ContractError::MarketFeedInvalidated { block: 10, hash: lost })
                    if lost == hash
            ));
            assert!(!error.is_transient());
            assert!(feed.next().await.is_none());
            let _socket = server.await.unwrap();
        })
        .await
        .expect("rotation handoff and feed invalidation");
    }
}
