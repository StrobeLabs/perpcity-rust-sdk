//! WebSocket subscription manager with auto-reconnect.
//!
//! Manages a WebSocket connection for real-time subscriptions (new blocks,
//! pending transactions, contract events). Handles disconnects with
//! exponential backoff reconnection.
//!
//! # Design
//!
//! One WS connection serves multiple subscription types. On disconnect,
//! the caller is responsible for re-establishing subscriptions after
//! calling [`WsManager::reconnect`]. The reconnect loop uses exponential
//! backoff capped at [`ReconnectConfig::max_backoff`].
//!
//! # Example
//!
//! ```rust,no_run
//! use perpcity_sdk::transport::ws::{WsManager, ReconnectConfig};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let manager = WsManager::connect(
//!     "wss://base-rpc.publicnode.com",
//!     ReconnectConfig::default(),
//! ).await?;
//!
//! let mut headers = manager.subscribe_blocks().await?;
//! while let Some(header) = headers.recv().await {
//!     println!("new block: {}", header.number);
//! }
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy::primitives::B256;
use alloy::providers::{Provider, RootProvider};
use alloy::pubsub::Subscription;
use alloy::rpc::types::{Filter, Header, Log};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_stream::StreamExt;

/// Configuration for WebSocket reconnection behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectConfig {
    /// Initial backoff delay after first disconnect.
    pub initial_backoff: Duration,
    /// Maximum backoff delay.
    pub max_backoff: Duration,
    /// Multiplier for exponential backoff (applied each attempt).
    pub backoff_multiplier: u32,
    /// Maximum number of consecutive reconnect attempts (0 = unlimited).
    pub max_attempts: u32,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            backoff_multiplier: 2,
            max_attempts: 0, // unlimited
        }
    }
}

/// Alloy shares subscriptions with identical filters on a connection. Hold
/// a reference per listener so replacing one feed leaves its peers running.
#[derive(Clone, Debug, Default)]
pub(crate) struct LogFilters(Arc<Mutex<HashMap<Filter, Listeners>>>);

#[derive(Debug, Default)]
struct Listeners {
    establish: Arc<AsyncMutex<()>>,
    count: usize,
    id: Option<B256>,
}

#[derive(Debug)]
pub(crate) struct LogLease {
    filters: LogFilters,
    filter: Filter,
    provider: RootProvider,
}

impl LogFilters {
    pub(crate) async fn listen(
        &self,
        provider: &RootProvider,
        filter: Filter,
    ) -> crate::Result<(LogLease, Subscription<Log>)> {
        let establish = {
            let mut active = self.0.lock().unwrap();
            let entry = active.entry(filter.clone()).or_default();
            entry.count += 1;
            Arc::clone(&entry.establish)
        };
        let lease = LogLease {
            filters: self.clone(),
            filter,
            provider: provider.clone(),
        };
        // An identical listener can arrive before eth_subscribe answers. Wait
        // only for establishment of this filter; unrelated filters can connect.
        let _establish = establish.lock().await;
        let known = self
            .0
            .lock()
            .unwrap()
            .get(&lease.filter)
            .expect("held subscription")
            .id;
        let subscription = if let Some(id) = known {
            provider.get_subscription(id).await?
        } else {
            provider.subscribe_logs(&lease.filter).await?
        };
        self.0
            .lock()
            .unwrap()
            .get_mut(&lease.filter)
            .expect("held subscription")
            .id = Some(*subscription.local_id());
        Ok((lease, subscription))
    }
}

impl Drop for LogLease {
    fn drop(&mut self) {
        let mut active = self.filters.0.lock().unwrap();
        let entry = active.get_mut(&self.filter).expect("held subscription");
        entry.count -= 1;
        if entry.count == 0 {
            if let Some(id) = entry.id {
                let _ = self.provider.unsubscribe(id);
            }
            active.remove(&self.filter);
        }
    }
}

/// WebSocket subscription manager.
///
/// Wraps an Alloy WebSocket-backed provider with auto-reconnect.
/// One connection serves all subscription types.
pub struct WsManager {
    /// Holds credentials for hosted providers: log `label`, never this.
    url: String,
    /// Host-only form of `url`, safe for logs and `Debug`.
    label: String,
    config: ReconnectConfig,
    /// The underlying provider. Uses `RootProvider` (Ethereum network, no fillers)
    /// created via `ProviderBuilder::new().connect_ws(...)`.
    provider: Arc<RootProvider>,
    pub(crate) filters: LogFilters,
}

impl std::fmt::Debug for WsManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsManager")
            .field("endpoint", &self.label)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl WsManager {
    /// Connect to a WebSocket endpoint.
    ///
    /// Establishes the initial connection. If this fails, the error is returned
    /// immediately (no retry on initial connect — the caller should handle it).
    pub async fn connect(url: impl Into<String>, config: ReconnectConfig) -> crate::Result<Self> {
        let url = url.into();
        let ws_connect = alloy::providers::WsConnect::new(&url);
        // Build RPC client directly (no fillers — we manage nonce/gas ourselves)
        let rpc_client = alloy::rpc::client::ClientBuilder::default()
            .ws(ws_connect)
            .await
            .map_err(|e| super::redact::redact_error(e, &url))?;
        let provider = RootProvider::new(rpc_client);

        let label = super::redact_url(&url);
        tracing::debug!(endpoint = %label, "WebSocket connected");

        Ok(Self {
            url,
            label,
            config,
            provider: Arc::new(provider),
            filters: LogFilters::default(),
        })
    }

    /// Subscribe to new block headers.
    ///
    /// Returns a channel receiver that yields blocks as they arrive.
    /// If the WebSocket disconnects, the sender is dropped and the receiver
    /// will return `None`.
    pub async fn subscribe_blocks(&self) -> crate::Result<mpsc::Receiver<Header>> {
        let (tx, rx) = mpsc::channel(64);
        let provider = Arc::clone(&self.provider);
        let url = self.url.clone();
        let label = self.label.clone();

        tracing::debug!(endpoint = %label, "subscribing to blocks");

        tokio::spawn(async move {
            let sub = match provider.subscribe_blocks().await {
                Ok(sub) => sub,
                Err(e) => {
                    tracing::warn!(
                        endpoint = %label,
                        error = %super::redact::redact_in(&e.to_string(), &url),
                        "block subscription failed"
                    );
                    return;
                }
            };
            tracing::debug!(endpoint = %label, "block subscription established");
            let mut stream = sub.into_stream();
            while let Some(block) = stream.next().await {
                if tx.send(block).await.is_err() {
                    break; // receiver dropped
                }
            }
            tracing::debug!(endpoint = %label, "block subscription ended");
        });

        Ok(rx)
    }

    /// Subscribe to contract event logs matching a filter.
    ///
    /// Returns a channel receiver that yields log entries.
    pub async fn subscribe_logs(&self, filter: Filter) -> crate::Result<mpsc::Receiver<Log>> {
        let (tx, rx) = mpsc::channel(256);
        let (lease, subscription) = self.filters.listen(&self.provider, filter).await?;
        tokio::spawn(async move {
            let _lease = lease;
            let mut stream = subscription.into_stream();
            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    next = stream.next() => {
                        let Some(log) = next else { break };
                        if tx.send(log).await.is_err() { break; }
                    }
                }
            }
        });

        Ok(rx)
    }

    /// Create a new WsManager by reconnecting to the same URL.
    ///
    /// Uses exponential backoff with the configured parameters.
    /// Returns `None` if max_attempts is exceeded.
    pub async fn reconnect(&self) -> Option<Self> {
        let mut delay = self.config.initial_backoff;
        let mut attempts = 0u32;

        loop {
            attempts += 1;
            if self.config.max_attempts > 0 && attempts > self.config.max_attempts {
                tracing::warn!(endpoint = %self.label, max_attempts = self.config.max_attempts, "reconnect attempts exhausted");
                return None;
            }

            tracing::debug!(endpoint = %self.label, attempt = attempts, delay_ms = delay.as_millis() as u64, "reconnecting");
            tokio::time::sleep(delay).await;

            match Self::connect(self.url.clone(), self.config).await {
                Ok(new_manager) => {
                    tracing::debug!(endpoint = %self.label, attempt = attempts, "reconnected");
                    return Some(new_manager);
                }
                Err(e) => {
                    tracing::warn!(
                        endpoint = %self.label,
                        attempt = attempts,
                        error = %super::redact::redact_in(&e.to_string(), &self.url),
                        "reconnect failed"
                    );
                    delay = (delay * self.config.backoff_multiplier).min(self.config.max_backoff);
                }
            }
        }
    }

    /// The WebSocket URL this manager is connected to, credentials included.
    /// Never log it; use [`redact_url`](super::redact_url) for diagnostics.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Get a reference to the underlying provider for direct RPC calls.
    pub fn provider(&self) -> &RootProvider {
        &self.provider
    }
}

/// Compute the backoff delay for a given attempt number.
///
/// Uses exponential backoff: `min(initial * multiplier^attempt, max_backoff)`.
pub fn backoff_delay(config: &ReconnectConfig, attempt: u32) -> Duration {
    let multiplier = config
        .backoff_multiplier
        .checked_pow(attempt)
        .unwrap_or(u32::MAX);
    config
        .initial_backoff
        .saturating_mul(multiplier)
        .min(config.max_backoff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_delay_exponential() {
        let config = ReconnectConfig {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(10),
            backoff_multiplier: 2,
            max_attempts: 0,
        };
        assert_eq!(backoff_delay(&config, 0), Duration::from_millis(100));
        assert_eq!(backoff_delay(&config, 1), Duration::from_millis(200));
        assert_eq!(backoff_delay(&config, 2), Duration::from_millis(400));
        assert_eq!(backoff_delay(&config, 3), Duration::from_millis(800));
    }

    #[test]
    fn backoff_delay_capped_at_max() {
        let config = ReconnectConfig {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(500),
            backoff_multiplier: 2,
            max_attempts: 0,
        };
        assert_eq!(backoff_delay(&config, 5), Duration::from_millis(500));
        assert_eq!(backoff_delay(&config, 10), Duration::from_millis(500));
    }

    #[test]
    fn backoff_delay_handles_overflow() {
        let config = ReconnectConfig {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            backoff_multiplier: 10,
            max_attempts: 0,
        };
        // 10^30 overflows u32, should clamp
        assert_eq!(backoff_delay(&config, 30), Duration::from_secs(60));
    }

    #[test]
    fn backoff_delay_multiplier_one_is_constant() {
        let config = ReconnectConfig {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(10),
            backoff_multiplier: 1,
            max_attempts: 0,
        };
        assert_eq!(backoff_delay(&config, 0), Duration::from_millis(100));
        assert_eq!(backoff_delay(&config, 5), Duration::from_millis(100));
        assert_eq!(backoff_delay(&config, 100), Duration::from_millis(100));
    }
}
