//! Node access over the node's JSON wRPC (rusty-kaspa v2.1.0 `RpcApiOps`, camelCase).
//!
//! The matcher needs these calls:
//!
//! - `getServerInfo`: network, sync state, virtual DAA score.
//! - `getBlockDagInfo`: the sink, which is the acceptance cursor.
//! - `submitTransaction`: v1 transactions with per-input compute budgets, which the REST API drops.
//! - `getVirtualChainFromBlockV2` at `Low` verbosity: accepted transaction ids per chain block, and
//!   `removed` blocks for reorgs.
//! - `getUtxosByAddresses`: the operator's funding. It needs `--utxoindex`.
//! - `getFeeEstimate`: input of the fee policy (`crate::fee`).
//!
//! [`NodeApi`] adds replace-by-fee, tip timestamps and mempool lookups.
//!
//! The transport is JSON wRPC by default. A Borsh URL or a resolver entry (a public node) takes
//! every call in Borsh (`crate::rpc::bridge`, `crate::rpc::resolver`), with the same JSON in and
//! out of [`WrpcNode::call`].

use std::future::Future;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Errors of a node call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RpcError {
    /// The connection failed.
    #[error("transport: {0}")]
    Transport(String),
    /// The node did not answer within the timeout.
    #[error("timeout after {0:?}")]
    Timeout(Duration),
    /// The node answered with an error message.
    #[error("node: {0}")]
    Node(String),
    /// The node's answer could not be decoded.
    #[error("cannot decode node response: {0}")]
    Decode(String),
}

/// What a `submitTransaction` rejection means for the matcher (`docs/spec/matcher.md` §7, §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// In the mempool now.
    Accepted,
    /// Already in the mempool or already accepted by consensus: idempotent resend, success.
    AlreadyKnown,
    /// `RejectDoubleSpendInMempool`: another transaction (a competing matcher, a cancel, or our own
    /// earlier one) spends an input. Benign: back off, never replace blindly.
    DoubleSpend,
    /// An input is missing (spent on chain: the race is lost, or the parent is not in the mempool
    /// yet): re-read the book.
    MissingInput,
    /// The mempool is full: retry later.
    Busy,
    /// No verdict: the request failed on the wire (transport error, timeout, undecodable answer),
    /// so the node may or may not have taken the transaction.
    ///
    /// It is tracked as pending and its inputs stay reserved. It is resent idempotently until the
    /// node answers or the pending timeout drops it.
    Unknown,
    /// Any other rejection (a bug or a stale plan): logged, never resent unchanged.
    Rejected,
}

/// Classifies a node rejection message (rusty-kaspa `mining/errors/src/mempool.rs`).
pub fn classify_submit_error(msg: &str) -> SubmitOutcome {
    let m = msg.to_ascii_lowercase();
    if m.contains("already spent by transaction") && m.contains("in the mempool") || m.contains("double spend") {
        SubmitOutcome::DoubleSpend
    } else if m.contains("is already in the mempool") || m.contains("already accepted by the consensus") {
        SubmitOutcome::AlreadyKnown
    } else if m.contains("lacking a matching utxo") || m.contains("orphan") || m.contains("missing outpoint") {
        SubmitOutcome::MissingInput
    } else if m.contains("mempool is full") || m.contains("full with transactions") {
        SubmitOutcome::Busy
    } else {
        SubmitOutcome::Rejected
    }
}

/// Subset of `getServerInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    /// The node's software version.
    #[serde(default)]
    pub server_version: String,
    /// The node's network id.
    pub network_id: String,
    /// Whether the node says it is synced.
    pub is_synced: bool,
    /// Whether the node has a UTXO index (`--utxoindex`).
    #[serde(default)]
    pub has_utxo_index: bool,
    /// The node's virtual DAA score.
    pub virtual_daa_score: u64,
}

/// Subset of `getBlockDagInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagInfo {
    /// The node's network name.
    #[serde(default)]
    pub network: String,
    /// Hash of the sink, the newest chain block.
    pub sink: String,
    /// The node's virtual DAA score.
    pub virtual_daa_score: u64,
}

/// One added chain block with the ids of the transactions it accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainBlock {
    /// Hash of the chain block.
    pub hash: String,
    /// DAA score of the chain block.
    pub daa_score: u64,
    /// Ids of the transactions the block accepted.
    pub accepted: Vec<[u8; 32]>,
}

/// A `getVirtualChainFromBlockV2` step.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainUpdate {
    /// Chain blocks removed by a reorg (tip first).
    pub removed: Vec<String>,
    /// Chain blocks added, in chain order.
    pub added: Vec<ChainBlock>,
}

/// One P2PK UTXO of an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressUtxo {
    /// Id of the transaction that created the output.
    pub transaction_id: [u8; 32],
    /// Output index.
    pub index: u32,
    /// Amount in sompi.
    pub amount: u64,
    /// `version ‖ script` hex.
    pub script_public_key: String,
    /// DAA score of the UTXO's block.
    pub block_daa_score: u64,
    /// Covenant id of the output, if it has one.
    pub covenant_id: Option<[u8; 32]>,
}

/// Everything the matcher and keepers ask of a node. Implemented by [`WrpcNode`] and by test nodes.
pub trait NodeApi: Send + Sync {
    /// The node's `getServerInfo`.
    fn server_info(&self) -> impl Future<Output = Result<ServerInfo, RpcError>> + Send;
    /// The node's `getBlockDagInfo`.
    fn dag_info(&self) -> impl Future<Output = Result<DagInfo, RpcError>> + Send;
    /// Submits an `RpcTransaction` JSON; returns the transaction id or the node's message.
    fn submit(&self, tx: Value) -> impl Future<Output = Result<[u8; 32], RpcError>> + Send;
    /// Submits a pending transaction again to settle it
    /// (`crate::matcher::submit::Tracker::recheck_pending`).
    ///
    /// The default is [`NodeApi::submit`]. A client of several nodes ([`MultiSubmit`]) lets the
    /// primary's double spend or missing input decide here, even when another node still holds the
    /// transaction.
    fn resubmit(&self, tx: Value) -> impl Future<Output = Result<[u8; 32], RpcError>> + Send {
        self.submit(tx)
    }
    /// One `getVirtualChainFromBlockV2` step starting at `start_hash`.
    fn chain_from(&self, start_hash: &str) -> impl Future<Output = Result<ChainUpdate, RpcError>> + Send;
    /// The UTXOs of `addresses` (`getUtxosByAddresses`).
    fn utxos_by_addresses(&self, addresses: &[String]) -> impl Future<Output = Result<Vec<AddressUtxo>, RpcError>> + Send;
    /// The node's fee estimate (`getFeeEstimate`, `crate::fee`). The default is none: the fee
    /// policy then pays its floor.
    fn fee_estimate(&self) -> impl Future<Output = Result<crate::fee::FeeEstimate, RpcError>> + Send {
        async { Err(RpcError::Node("no fee estimate".into())) }
    }
    /// Replace-by-fee (`submitTransactionReplacement`, rusty-kaspa v2.1.0 `RbfPolicy::Mandatory`).
    ///
    /// The node takes `tx` only when exactly one mempool transaction spends an input of `tx` and
    /// `tx` pays a strictly higher fee rate. That transaction and its mempool descendants are
    /// removed. Returns the new transaction id or the node's refusal. The default is a refusal (a
    /// node client without replacement), and the runner then waits for the pending timeout.
    fn submit_replacement(&self, _tx: Value) -> impl Future<Output = Result<[u8; 32], RpcError>> + Send {
        async { Err(RpcError::Node("submitTransactionReplacement is not supported by this node client".into())) }
    }
    /// The timestamp (unix milliseconds) in the header of the node's sink, the newest chain block.
    ///
    /// It is the chain's clock, which the runner compares with the local one, since day-order
    /// deadlines are judged on the local clock. The default is unknown.
    fn tip_timestamp_ms(&self) -> impl Future<Output = Result<u64, RpcError>> + Send {
        async { Err(RpcError::Node("no tip timestamp from this node client".into())) }
    }
    /// The tip timestamps of every node the client asks (`MultiSubmit`: the primary and the others;
    /// with one node, its own).
    ///
    /// A timestamp is the miner's, so the runner never trusts one alone
    /// (`matcher::run::chain_skew_secs`). Empty: none known.
    fn tip_timestamps_ms(&self) -> impl Future<Output = Vec<u64>> + Send {
        async { self.tip_timestamp_ms().await.ok().into_iter().collect() }
    }
    /// Whether the node's mempool (its orphan pool included) holds the transaction `txid`
    /// (`getMempoolEntry`).
    ///
    /// `Ok(false)` only when the node says it does not (`Transaction <id> not found`). Anything
    /// else is an error, which means unsure. The default is unsure.
    fn in_mempool(&self, txid: [u8; 32]) -> impl Future<Output = Result<bool, RpcError>> + Send {
        async move {
            let _ = txid;
            Err(RpcError::Node("no mempool query from this node client".into()))
        }
    }
}

/// Whether a node's refusal of `getMempoolEntry` for `txid` says the mempool does not hold it.
///
/// rusty-kaspa answers `RpcError::TransactionNotFound`, `Transaction <id> not found`. Another
/// failure (an unknown method, a bad request) is not a miss.
pub fn mempool_miss(msg: &str, txid: &[u8; 32]) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("not found") && m.contains(&kob_protocol::json::to_hex(txid))
}

/// Connection settings.
#[derive(Debug, Clone)]
pub struct WrpcConfig {
    /// Node URL: a wRPC URL or a resolver entry.
    pub url: String,
    /// Timeout of one request (default 30 s).
    pub request_timeout: Duration,
    /// Timeout of one connection attempt (default 10 s).
    pub connect_timeout: Duration,
    /// Largest WebSocket message and frame accepted (default 256 MiB).
    pub max_message_bytes: usize,
    /// The connection is closed once unused for this long (default
    /// [`crate::rpc::idle::IDLE_CLOSE`]).
    pub idle_close: Duration,
}

impl WrpcConfig {
    /// Settings for `url` with the default timeouts and message size.
    pub fn new(url: impl Into<String>) -> Self {
        WrpcConfig {
            url: url.into(),
            request_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            max_message_bytes: 256 << 20,
            idle_close: crate::rpc::idle::IDLE_CLOSE,
        }
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Sequential JSON wRPC client (one request in flight); reconnects lazily after a failure, and
/// closes the connection once it is unused for `idle_close` (`crate::rpc::idle`).
pub struct WrpcNode {
    cfg: WrpcConfig,
    conn: std::sync::Arc<crate::rpc::idle::Slot<Ws>>,
    sweeper: crate::rpc::idle::Sweeper,
    next_id: std::sync::atomic::AtomicU64,
    /// The node of the current connection (a resolver entry's public node, else the URL): what a
    /// failure reports.
    node: std::sync::Mutex<String>,
    /// Bounds each `chain_from` batch (`crate::rpc::window`).
    ///
    /// A matcher that fell behind under a flood pages through the backlog instead of asking for all
    /// of it and timing out forever.
    window: std::sync::Mutex<crate::rpc::window::BatchWindow>,
}

/// Interprets one frame for request `id`: `Ok(None)` for another request's frame or a notification.
pub fn parse_frame(text: &str, id: u64) -> Result<Option<Value>, RpcError> {
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    if v.get("id").and_then(Value::as_u64) != Some(id) {
        return Ok(None);
    }
    if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
        let msg = e.get("message").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| e.to_string());
        return Err(RpcError::Node(msg));
    }
    v.get("params").cloned().map(Some).ok_or_else(|| RpcError::Decode("response without params".into()))
}

impl WrpcNode {
    /// A client for `cfg`. It connects on the first call.
    pub fn new(cfg: WrpcConfig) -> Self {
        let window = std::sync::Mutex::new(crate::rpc::window::BatchWindow::for_timeout(cfg.request_timeout));
        let node = std::sync::Mutex::new(cfg.url.clone());
        WrpcNode {
            cfg,
            conn: Default::default(),
            sweeper: Default::default(),
            next_id: std::sync::atomic::AtomicU64::new(1),
            node,
            window,
        }
    }

    fn win(&self) -> std::sync::MutexGuard<'_, crate::rpc::window::BatchWindow> {
        self.window.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The window of a `chain_from` request. It is unbounded when the node does not know `start`:
    /// the request then fails fast and the runner restarts from the sink.
    async fn chain_plan(&self, start_hash: &str) -> Result<crate::rpc::window::WindowPlan, RpcError> {
        let unbounded = crate::rpc::window::WindowPlan { min_confirmations: None, until_blue: None, span: u64::MAX, timeout_scale: 1 };
        let start_blue = match self.call("getBlock", json!({"hash": start_hash, "includeTransactions": false})).await {
            Ok(p) => p.get("block").and_then(|b| b.get("header")).and_then(|h| h.get("blueScore")).and_then(Value::as_u64),
            Err(RpcError::Node(_)) => None,
            Err(e) => return Err(e),
        };
        let Some(start_blue) = start_blue else { return Ok(unbounded) };
        let sink_blue = self
            .call("getSinkBlueScore", json!({}))
            .await?
            .get("blueScore")
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::Decode("getSinkBlueScore without blueScore".into()))?;
        Ok(self.win().plan(start_blue, sink_blue, None))
    }

    async fn connect(&self) -> Result<Ws, RpcError> {
        let url = crate::rpc::endpoint(&self.cfg.url).await.map_err(|e| RpcError::Transport(e.to_string()))?;
        *self.node.lock().unwrap_or_else(|e| e.into_inner()) = url.clone();
        let ws_cfg = WebSocketConfig::default()
            .max_message_size(Some(self.cfg.max_message_bytes))
            .max_frame_size(Some(self.cfg.max_message_bytes));
        let fut = tokio_tungstenite::connect_async_with_config(url.as_str(), Some(ws_cfg), false);
        // A dropped public node's one reconnect has a short timeout
        // (`crate::rpc::resolver::failed`).
        let limit = crate::rpc::resolver::connect_timeout(&self.cfg.url, self.cfg.connect_timeout);
        match tokio::time::timeout(limit, fut).await {
            Err(_) => Err(RpcError::Timeout(limit)),
            Ok(Err(e)) => Err(RpcError::Transport(e.to_string())),
            Ok(Ok((ws, _))) => Ok(ws),
        }
    }

    /// One request; returns the response `params`.
    ///
    /// These are the small calls. A timeout counts against the node
    /// (`crate::rpc::judge::timed_out`: a node that hangs), unlike a `chain_from` batch's or the
    /// short fee estimate's.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let r = self.call_within(method, params, self.cfg.request_timeout).await;
        if matches!(r, Err(RpcError::Timeout(_))) {
            crate::rpc::judge::timed_out(&self.cfg.url, &self.node_in_use());
        }
        r
    }

    /// The node of the current connection (a resolver entry's public node, else the URL).
    fn node_in_use(&self) -> String {
        self.node.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// [`WrpcNode::call`] with another timeout.
    pub async fn call_within(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcError> {
        let borsh = crate::rpc::all_borsh(&self.cfg.url);
        // A call this client cannot carry in Borsh is refused before the wire, so nothing was sent.
        let encoded = if borsh { Some(crate::rpc::bridge::encode(method, &params).map_err(RpcError::Decode)?) } else { None };
        let mut guard = self.conn.lock().await;
        // A resolver entry's connection to a node the entry gave up (it failed elsewhere, or the
        // authority moved) is replaced.
        if guard.is_some() && crate::rpc::resolver::is_resolver(&self.cfg.url) {
            let node = self.node.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if crate::rpc::resolver::current(&self.cfg.url).as_deref() != Some(node.as_str()) {
                *guard = None;
            }
        }
        if guard.is_none() {
            match self.connect().await {
                Ok(ws) => {
                    *guard = Some(crate::rpc::idle::Held::new(ws, &self.cfg.url));
                    self.sweeper.start(|| vec![std::sync::Arc::downgrade(&self.conn)], self.cfg.idle_close);
                }
                Err(e) => {
                    self.report();
                    return Err(e);
                }
            }
        }
        let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let req = match &encoded {
            Some(e) => Message::binary(e.frame(id)),
            None => Message::text(json!({"id": id, "method": method, "params": params}).to_string()),
        };
        let ws = &mut guard.as_mut().expect("connected").conn;
        let res = tokio::time::timeout(timeout, async {
            ws.send(req).await.map_err(|e| RpcError::Transport(e.to_string()))?;
            loop {
                let msg = match ws.next().await {
                    None => return Err(RpcError::Transport("connection closed".into())),
                    Some(Err(e)) => return Err(RpcError::Transport(e.to_string())),
                    Some(Ok(m)) => m,
                };
                match msg {
                    Message::Text(text) if !borsh => {
                        if let Some(p) = parse_frame(text.as_str(), id)? {
                            return Ok(p);
                        }
                    }
                    Message::Binary(bytes) if borsh => match crate::rpc::borsh::parse_reply(&bytes[..]) {
                        Ok(crate::rpc::borsh::Reply::Ok { id: Some(i), body }) if i == id => {
                            return crate::rpc::bridge::decode(method, body).map_err(RpcError::Decode);
                        }
                        Ok(crate::rpc::borsh::Reply::Err { id: Some(i), message }) if i == id => return Err(RpcError::Node(message)),
                        Ok(_) => continue, // a notification or another request's answer
                        Err(e) => return Err(RpcError::Decode(e)),
                    },
                    Message::Close(_) => return Err(RpcError::Transport("closed by node".into())),
                    _ => continue,
                }
            }
        })
        .await;
        let r = match res {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => {
                if !matches!(e, RpcError::Node(_)) {
                    *guard = None;
                }
                if matches!(e, RpcError::Transport(_)) {
                    self.report();
                }
                Err(e)
            }
            Err(_) => {
                *guard = None;
                Err(RpcError::Timeout(timeout))
            }
        };
        if let Some(c) = guard.as_mut() {
            c.touch();
        }
        r
    }

    /// The connection failed or the node dropped it: a resolver entry moves to another public node
    /// (`crate::rpc::resolver::failed`).
    fn report(&self) {
        if crate::rpc::resolver::is_resolver(&self.cfg.url) {
            crate::rpc::resolver::failed(&self.cfg.url, &self.node_in_use());
        }
    }
}

fn hex32(v: &Value) -> Option<[u8; 32]> {
    kob_protocol::json::hex32(v.as_str()?).ok()
}

/// Parses a `getVirtualChainFromBlockV2` response (any verbosity from `Low`).
pub fn parse_chain_update(p: &Value) -> Result<ChainUpdate, RpcError> {
    let strings = |k: &str| -> Vec<String> {
        p.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
            .unwrap_or_default()
    };
    let removed = strings("removedChainBlockHashes");
    let added_hashes = strings("addedChainBlockHashes");
    let blocks = p.get("chainBlockAcceptedTransactions").and_then(Value::as_array).cloned().unwrap_or_default();
    if blocks.len() != added_hashes.len() {
        return Err(RpcError::Decode(format!("{} added hashes but {} accepted-transaction blocks", added_hashes.len(), blocks.len())));
    }
    let mut added = vec![];
    for (h, b) in added_hashes.into_iter().zip(blocks) {
        let header = b.get("chainBlockHeader").cloned().unwrap_or(Value::Null);
        if let Some(hh) = header.get("hash").and_then(Value::as_str) {
            if hh != h {
                return Err(RpcError::Decode(format!("chain block {h} carries header {hh}")));
            }
        }
        // A block without its DAA score is refused, as the Borsh path does (`rpc::borsh`). A score of
        // 0 would make every transaction it accepts final at once.
        let daa_score = header
            .get("daaScore")
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::Decode(format!("chain block {h} without DAA score")))?;
        let accepted = b
            .get("acceptedTransactions")
            .and_then(Value::as_array)
            .map(|txs| txs.iter().filter_map(|t| t.get("verboseData").and_then(|v| v.get("transactionId")).and_then(hex32)).collect())
            .unwrap_or_default();
        added.push(ChainBlock { hash: h, daa_score, accepted });
    }
    Ok(ChainUpdate { removed, added })
}

fn decode<T: serde::de::DeserializeOwned>(method: &str, v: Value) -> Result<T, RpcError> {
    serde_json::from_value(v).map_err(|e| RpcError::Decode(format!("{method}: {e}")))
}

impl NodeApi for WrpcNode {
    async fn server_info(&self) -> Result<ServerInfo, RpcError> {
        let info: ServerInfo = decode("getServerInfo", self.call("getServerInfo", json!({})).await?)?;
        // A node that answers but is useless (another network, no UTXO index, not synced for long)
        // is judged like a failed one.
        crate::rpc::judge::server_info(&self.cfg.url, &self.node_in_use(), &info.network_id, info.is_synced, info.has_utxo_index)
            .map_err(RpcError::Node)?;
        Ok(info)
    }

    async fn dag_info(&self) -> Result<DagInfo, RpcError> {
        decode("getBlockDagInfo", self.call("getBlockDagInfo", json!({})).await?)
    }

    async fn submit(&self, tx: Value) -> Result<[u8; 32], RpcError> {
        let p = self.call("submitTransaction", json!({"transaction": tx, "allowOrphan": false})).await?;
        p.get("transactionId").and_then(hex32).ok_or_else(|| RpcError::Decode(format!("no transactionId in {p}")))
    }

    async fn submit_replacement(&self, tx: Value) -> Result<[u8; 32], RpcError> {
        let p = self.call("submitTransactionReplacement", json!({"transaction": tx})).await?;
        p.get("transactionId").and_then(hex32).ok_or_else(|| RpcError::Decode(format!("no transactionId in {p}")))
    }

    async fn chain_from(&self, start_hash: &str) -> Result<ChainUpdate, RpcError> {
        let plan = self.chain_plan(start_hash).await?;
        let timeout = self.cfg.request_timeout.saturating_mul(plan.timeout_scale.max(1));
        let t0 = std::time::Instant::now();
        let params = json!({"startHash": start_hash, "dataVerbosityLevel": "Low", "minConfirmationCount": plan.min_confirmations});
        let p = match self.call_within("getVirtualChainFromBlockV2", params, timeout).await {
            Ok(p) => p,
            Err(e) => {
                if matches!(e, RpcError::Timeout(_)) {
                    let mut w = self.win();
                    w.on_timeout(plan.span);
                    tracing::warn!(
                        window_blue = w.current(),
                        timeout_scale = w.timeout_scale(),
                        "VSPC batch timed out; asking for a smaller one"
                    );
                }
                return Err(e);
            }
        };
        let u = parse_chain_update(&p)?;
        if plan.by_window() && u.added.is_empty() {
            // The next chain block lies beyond the window: widen it and apply nothing. The next
            // tick asks again.
            self.win().on_empty();
            return Ok(ChainUpdate::default());
        }
        self.win().on_success(t0.elapsed(), plan.by_window());
        Ok(u)
    }

    async fn tip_timestamp_ms(&self) -> Result<u64, RpcError> {
        let sink = self.dag_info().await?.sink;
        let p = self.call("getBlock", json!({"hash": sink, "includeTransactions": false})).await?;
        p.get("block")
            .and_then(|b| b.get("header"))
            .and_then(|h| h.get("timestamp"))
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::Decode("getBlock without a header timestamp".into()))
    }

    async fn in_mempool(&self, txid: [u8; 32]) -> Result<bool, RpcError> {
        let params =
            json!({"transactionId": kob_protocol::json::to_hex(&txid), "includeOrphanPool": true, "filterTransactionPool": false});
        match self.call("getMempoolEntry", params).await {
            Ok(_) => Ok(true),
            Err(RpcError::Node(m)) if mempool_miss(&m, &txid) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn fee_estimate(&self) -> Result<crate::fee::FeeEstimate, RpcError> {
        // A small answer: a short timeout, so a stalled node delays a tick by seconds, not by the
        // request timeout.
        let p = self.call_within("getFeeEstimate", json!({}), self.cfg.request_timeout.min(Duration::from_secs(5))).await?;
        crate::fee::FeeEstimate::parse(&p).map_err(RpcError::Decode)
    }

    async fn utxos_by_addresses(&self, addresses: &[String]) -> Result<Vec<AddressUtxo>, RpcError> {
        let p = self.call("getUtxosByAddresses", json!({"addresses": addresses})).await?;
        // An answer without its entries is not "no UTXOs": the caller would take every queried
        // output as spent.
        let entries =
            p.get("entries").and_then(Value::as_array).cloned().ok_or_else(|| RpcError::Decode(format!("no entries in {p}")))?;
        let mut out = vec![];
        for e in entries {
            let op = e.get("outpoint").cloned().unwrap_or(Value::Null);
            let u = e.get("utxoEntry").cloned().unwrap_or(Value::Null);
            let (Some(txid), Some(index)) = (op.get("transactionId").and_then(hex32), op.get("index").and_then(Value::as_u64)) else {
                continue;
            };
            out.push(AddressUtxo {
                transaction_id: txid,
                index: index as u32,
                amount: u.get("amount").and_then(Value::as_u64).unwrap_or(0),
                script_public_key: u.get("scriptPublicKey").and_then(Value::as_str).unwrap_or_default().to_string(),
                block_daa_score: u.get("blockDaaScore").and_then(Value::as_u64).unwrap_or(0),
                covenant_id: u.get("covenantId").and_then(hex32),
            });
        }
        Ok(out)
    }
}

/// How long a call of the matcher waits for the nodes other than the primary, from its start.
///
/// After that only the primary's answer is waited for. The other nodes add broadcast and a second
/// opinion. One that hangs or is slow must not hold a tick, a submission or the re-check of pending
/// transactions for its request timeout. In the soak of 2026-11-30 two hanging extra nodes cut the
/// fills by a factor of ten or more.
pub const EXTRA_NODE_WAIT: Duration = Duration::from_secs(3);

/// A call of a node other than the primary that takes longer than this ends the node's good
/// standing: it is not waited for until [`EXTRA_NODE_RESTORE`].
///
/// A healthy remote node answers a submission, a mempool lookup or a fee estimate in tens to a few
/// hundred milliseconds, and a new TLS connection to a public node takes about half a second. One
/// second leaves room for that. A node slower than that adds little: the primary still decides.
pub const EXTRA_NODE_FAST: Duration = Duration::from_secs(1);

/// A node out of good standing is waited for again once its calls were fast ([`EXTRA_NODE_FAST`])
/// for this long without a break, and at least [`EXTRA_NODE_RESTORE_CALLS`] of them.
///
/// So a node costs at most one wait ([`EXTRA_NODE_WAIT`]) per this period, however it flaps.
pub const EXTRA_NODE_RESTORE: Duration = Duration::from_secs(60);

/// Fast calls in a row a node needs to be waited for again ([`EXTRA_NODE_RESTORE`]).
pub const EXTRA_NODE_RESTORE_CALLS: u32 = 3;

/// Calls open at once to one node other than the primary.
///
/// A node client has one request in flight ([`WrpcNode`]), so the calls to a node that hangs queue
/// up. Past this many, the node gets no further call until one ends. So the queue and the load on
/// that node stay bounded, and no transaction reaches it minutes late.
pub const EXTRA_NODE_CALLS: usize = 4;

/// Whether a node other than the primary is waited for ([`MultiSubmit`], *A bad node other than the
/// primary*).
#[derive(Debug, Default)]
struct Standing {
    /// It lost its good standing: nobody waits for its calls.
    late: bool,
    /// Since when its calls were all fast, while it is late.
    fast_since: Option<tokio::time::Instant>,
    /// Its fast calls in a row, while it is late.
    fast_calls: u32,
}

type SharedStanding = std::sync::Arc<std::sync::Mutex<Standing>>;

impl Standing {
    /// The node was slow: a call took longer than [`EXTRA_NODE_FAST`], missed its deadline, or found
    /// no free slot.
    fn slow(s: &SharedStanding) {
        *s.lock().unwrap_or_else(|e| e.into_inner()) = Standing { late: true, fast_since: None, fast_calls: 0 };
    }

    /// A call of the node ended after `took`.
    fn ended(s: &SharedStanding, took: Duration) {
        if took > EXTRA_NODE_FAST {
            return Standing::slow(s);
        }
        let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
        if !g.late {
            return;
        }
        let now = tokio::time::Instant::now();
        let since = *g.fast_since.get_or_insert(now.checked_sub(took).unwrap_or(now));
        g.fast_calls = g.fast_calls.saturating_add(1);
        if g.fast_calls >= EXTRA_NODE_RESTORE_CALLS && now.saturating_duration_since(since) >= EXTRA_NODE_RESTORE {
            *g = Standing::default();
        }
    }

    /// Whether the node is waited for now.
    fn waited(s: &SharedStanding) -> bool {
        !s.lock().unwrap_or_else(|e| e.into_inner()).late
    }
}

/// A node other than the primary, as [`MultiSubmit`] uses it.
struct Other<N> {
    /// Its index in the node board.
    i: usize,
    node: std::sync::Arc<N>,
    /// [`EXTRA_NODE_CALLS`] slots, one per open call.
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Whether it is waited for.
    standing: SharedStanding,
}

/// A call started on a node other than the primary ([`MultiSubmit::launch`]).
struct Launched<T> {
    i: usize,
    /// Whether the caller waits for it, until the deadline of the call.
    waited: bool,
    standing: SharedStanding,
    answer: tokio::sync::oneshot::Receiver<Result<T, RpcError>>,
}

/// The answer of a call that runs in a task of its own. A task that ended without one is a
/// transport error.
async fn answer_of<T>(
    i: usize,
    waited: bool,
    rx: tokio::sync::oneshot::Receiver<Result<T, RpcError>>,
) -> (usize, bool, Result<T, RpcError>) {
    (i, waited, rx.await.unwrap_or_else(|_| Err(RpcError::Transport("the call ended without an answer".into()))))
}

/// The answers of `launched` that come by `deadline`, in order. `None` is no answer in time. A
/// waited call that missed the deadline ends its node's standing. A call nobody waits for counts only
/// when it answered already.
async fn answers_by<T>(launched: Vec<Launched<T>>, deadline: tokio::time::Instant) -> Vec<Option<Result<T, RpcError>>> {
    let ask = |l: Launched<T>| async move {
        if !l.waited {
            return (l.answer, None);
        }
        let mut rx = l.answer;
        match tokio::time::timeout_at(deadline, &mut rx).await {
            Ok(r) => (rx, Some(r.ok())),
            Err(_) => {
                Standing::slow(&l.standing);
                (rx, Some(None))
            }
        }
    };
    let got = futures_util::future::join_all(launched.into_iter().map(ask)).await;
    got.into_iter().map(|(mut rx, a)| a.unwrap_or_else(|| rx.try_recv().ok())).collect()
}

/// Counts the outcome `r` of a submission to node `i` on `board`.
fn note_submit(board: &Option<std::sync::Arc<crate::rpc::multi::NodeBoard>>, i: usize, r: &Result<[u8; 32], RpcError>) {
    if let Some(b) = board {
        // A node that already has the transaction (from a peer, or the chain) took it too.
        let known = matches!(r, Err(RpcError::Node(m)) if classify_submit_error(m) == SubmitOutcome::AlreadyKnown);
        b.submitted(i, r.is_ok() || known, r.as_ref().err().filter(|_| !known).map(|e| e.to_string()));
    }
}

/// The matcher's node with more nodes for submissions (`rpc::multi`).
///
/// Every call goes to the primary, and a transaction is submitted to every node at once. The first
/// node that takes it answers the matcher. The others go on in the background for propagation, so
/// the transaction reaches the miners through several peers. When none takes it, the primary's
/// rejection is the answer, since it decides double spends and missing inputs, unless the primary
/// failed on the wire and another node gave a verdict.
///
/// At the first submission, a node that already holds the transaction answers "already known" over
/// the primary's refusal, since the race is still open. When a pending transaction is checked again
/// ([`NodeApi::resubmit`]), the primary's double spend or missing input wins. Otherwise a stalled or
/// partitioned node that still holds the losing copy would keep it pending, and its funding coin
/// reserved, forever.
///
/// # A bad node other than the primary
///
/// - Per call: no call waits for the other nodes longer than [`EXTRA_NODE_WAIT`] (3 s) from its
///   start. After that the primary's answer decides. A primary answer that settles the call (it took
///   the transaction or holds it already; at a re-check its double spend or missing input) ends the
///   call at once.
/// - Per node: one call slower than [`EXTRA_NODE_FAST`] (1 s), a missed deadline, or
///   [`EXTRA_NODE_CALLS`] calls open end the node's good standing. Its calls then still go out, but
///   nobody waits for them, until they were all fast for [`EXTRA_NODE_RESTORE`] (60 s, at least
///   [`EXTRA_NODE_RESTORE_CALLS`] calls). So a slow or flapping node costs at most one wait of 3 s
///   per 60 s, whatever it does, and a tick at most 3 s per extra node.
/// - A node with an alarm (`rpc::judge`: it hangs, lags, is not synced, ...; `NodeBoard::cut`) gets
///   no call at all until the alarm ends. Its timeouts in the background are what raise the alarm.
///
/// While a node is left out or not waited for, these are lost:
///
/// - its "already known" over the primary's refusal at a first submission;
/// - its share of the broadcast (while it has an alarm);
/// - its vote in the fee estimate and the chain's clock;
/// - a mempool lookup that rules out every node: the lookup is unsure, so a retired transaction is
///   held until its hold ends.
pub struct MultiSubmit<N: NodeApi + 'static> {
    primary: std::sync::Arc<N>,
    others: Vec<Other<N>>,
    board: Option<std::sync::Arc<crate::rpc::multi::NodeBoard>>,
}

impl<N: NodeApi + 'static> MultiSubmit<N> {
    /// A client that submits to `primary` and to `others`, with an optional board that counts the
    /// outcomes and says which node has an alarm.
    pub fn new(primary: N, others: Vec<(usize, N)>, board: Option<std::sync::Arc<crate::rpc::multi::NodeBoard>>) -> Self {
        let others = others
            .into_iter()
            .map(|(i, n)| Other {
                i,
                node: std::sync::Arc::new(n),
                slots: std::sync::Arc::new(tokio::sync::Semaphore::new(EXTRA_NODE_CALLS)),
                standing: SharedStanding::default(),
            })
            .collect();
        MultiSubmit { primary: std::sync::Arc::new(primary), others, board }
    }

    /// The primary node.
    pub fn primary(&self) -> &N {
        &self.primary
    }

    /// Starts `call` on every other node that can take it now, each in a task of its own.
    ///
    /// A node with an alarm (`NodeBoard::cut`) is skipped, and so is one without a free slot. A
    /// call goes on when its caller stops waiting. When it ends, it notes whether its node answered
    /// within [`EXTRA_NODE_FAST`] ([`Standing`]).
    fn launch<T, F, Fut>(&self, call: F) -> Vec<Launched<T>>
    where
        T: Send + 'static,
        F: Fn(usize, std::sync::Arc<N>) -> Fut,
        Fut: Future<Output = Result<T, RpcError>> + Send + 'static,
    {
        let mut out = vec![];
        for o in &self.others {
            if self.board.as_ref().is_some_and(|b| b.cut(o.i)) {
                continue;
            }
            let Ok(slot) = o.slots.clone().try_acquire_owned() else {
                Standing::slow(&o.standing);
                continue;
            };
            let waited = Standing::waited(&o.standing);
            let (send, answer) = tokio::sync::oneshot::channel();
            let (fut, standing) = (call(o.i, o.node.clone()), o.standing.clone());
            tokio::spawn(async move {
                let t0 = tokio::time::Instant::now();
                let r = fut.await;
                Standing::ended(&standing, t0.elapsed());
                drop(slot);
                let _ = send.send(r);
            });
            out.push(Launched { i: o.i, waited, standing: o.standing.clone(), answer });
        }
        out
    }

    /// Submits `tx` to every node. With `primary_decides`, the primary's double spend or missing
    /// input is the answer whatever the other nodes say, and a taker other than the primary answers
    /// only once the primary has answered too.
    async fn submit_to_all(&self, tx: Value, primary_decides: bool) -> Result<[u8; 32], RpcError> {
        if self.others.is_empty() {
            return self.primary.submit(tx).await;
        }
        let deadline = tokio::time::Instant::now() + EXTRA_NODE_WAIT;
        // The primary in a task of its own too: it goes on when another node answers first.
        let (send, primary_answer) = tokio::sync::oneshot::channel();
        {
            let (node, tx, board) = (self.primary.clone(), tx.clone(), self.board.clone());
            tokio::spawn(async move {
                let r = node.submit(tx).await;
                note_submit(&board, 0, &r);
                let _ = send.send(r);
            });
        }
        let launched = self.launch(|i, node| {
            let (tx, board) = (tx.clone(), self.board.clone());
            async move {
                let r = node.submit(tx).await;
                note_submit(&board, i, &r);
                r
            }
        });
        let mut waiting: Vec<(usize, SharedStanding)> =
            launched.iter().filter(|l| l.waited).map(|l| (l.i, l.standing.clone())).collect();
        let mut pending: futures_util::stream::FuturesUnordered<_> =
            launched.into_iter().map(|l| answer_of(l.i, l.waited, l.answer)).collect();
        pending.push(answer_of(0, true, primary_answer));
        let (mut primary_err, mut other_verdict, mut first_err, mut known, mut taken) = (None, None, None, None, None);
        let mut answer: Option<Result<[u8; 32], RpcError>> = None;
        let mut primary_answered = false;
        loop {
            // Once the primary has answered, only the waited nodes are waited for, until the
            // deadline.
            if primary_answered && waiting.is_empty() {
                break;
            }
            let next = if primary_answered {
                match tokio::time::timeout_at(deadline, pending.next()).await {
                    Ok(n) => n,
                    Err(_) => break,
                }
            } else {
                pending.next().await
            };
            let Some((i, _, r)) = next else { break };
            if i == 0 {
                primary_answered = true;
            }
            waiting.retain(|(k, _)| *k != i);
            match r {
                // At a recheck the primary decides: the transaction's inputs went elsewhere.
                Err(RpcError::Node(m))
                    if i == 0
                        && primary_decides
                        && matches!(classify_submit_error(&m), SubmitOutcome::DoubleSpend | SubmitOutcome::MissingInput) =>
                {
                    answer = Some(Err(RpcError::Node(m)));
                    break;
                }
                // The primary holds the transaction already (or the chain does). That settles it: the
                // tracker treats "taken" and "already known" alike (`matcher::submit`), and an answer
                // "accepted by the consensus" is best taken from the primary. Nobody else is waited
                // for.
                Err(RpcError::Node(m)) if i == 0 && classify_submit_error(&m) == SubmitOutcome::AlreadyKnown => {
                    answer = Some(Err(RpcError::Node(m)));
                    break;
                }
                // A node that holds the transaction already (or the chain does): it is out there,
                // whatever another node says. The primary's refusal must not drop a transaction a
                // mempool holds, except at a recheck (above).
                Err(RpcError::Node(m)) if classify_submit_error(&m) == SubmitOutcome::AlreadyKnown => {
                    known.get_or_insert(RpcError::Node(m));
                }
                Ok(id) if i == 0 || !primary_decides => {
                    answer = Some(Ok(id));
                    break;
                }
                Ok(id) => {
                    taken.get_or_insert(id);
                }
                Err(e) if i == 0 => primary_err = Some(e),
                Err(e @ RpcError::Node(_)) => {
                    other_verdict.get_or_insert(e);
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        // A waited node that missed the deadline is not waited for again until it is fast again.
        if tokio::time::Instant::now() >= deadline {
            for (_, standing) in &waiting {
                Standing::slow(standing);
            }
        }
        // The calls still open go on for propagation. Their tasks count their outcomes.
        if let Some(r) = answer {
            return r;
        }
        if let Some(id) = taken {
            return Ok(id);
        }
        if let Some(k) = known {
            return Err(k);
        }
        Err(match primary_err {
            Some(e @ RpcError::Node(_)) => e,
            p => other_verdict.or(p).or(first_err).unwrap_or_else(|| RpcError::Transport("no node took the transaction".into())),
        })
    }
}

/// The lower median of each bucket of non-empty `ests` (two nodes: the lower one). Each node's
/// buckets are ordered, so the result's are too.
fn median_estimate(ests: &[crate::fee::FeeEstimate]) -> crate::fee::FeeEstimate {
    let pick = |f: fn(&crate::fee::FeeEstimate) -> f64| {
        let mut v: Vec<f64> = ests.iter().map(f).collect();
        v.sort_by(f64::total_cmp);
        v[(v.len() - 1) / 2]
    };
    crate::fee::FeeEstimate { priority: pick(|e| e.priority), normal: pick(|e| e.normal), low: pick(|e| e.low) }
}

impl<N: NodeApi + 'static> NodeApi for MultiSubmit<N> {
    async fn server_info(&self) -> Result<ServerInfo, RpcError> {
        self.primary.server_info().await
    }

    async fn dag_info(&self) -> Result<DagInfo, RpcError> {
        self.primary.dag_info().await
    }

    async fn submit(&self, tx: Value) -> Result<[u8; 32], RpcError> {
        self.submit_to_all(tx, false).await
    }

    async fn resubmit(&self, tx: Value) -> Result<[u8; 32], RpcError> {
        self.submit_to_all(tx, true).await
    }

    /// The primary decides, since it holds the replaced transaction. The other nodes get the
    /// replacement in the background ([`MultiSubmit::launch`]), and their verdicts are only
    /// counted.
    async fn submit_replacement(&self, tx: Value) -> Result<[u8; 32], RpcError> {
        let r = self.primary.submit_replacement(tx.clone()).await;
        if r.is_ok() {
            drop(self.launch(|i, node| {
                let (tx, board) = (tx.clone(), self.board.clone());
                async move {
                    let r = node.submit_replacement(tx).await;
                    if let Some(b) = &board {
                        b.submitted(i, r.is_ok(), r.as_ref().err().map(|e| e.to_string()));
                    }
                    r
                }
            }));
        }
        r
    }

    async fn chain_from(&self, start_hash: &str) -> Result<ChainUpdate, RpcError> {
        self.primary.chain_from(start_hash).await
    }

    async fn utxos_by_addresses(&self, addresses: &[String]) -> Result<Vec<AddressUtxo>, RpcError> {
        self.primary.utxos_by_addresses(addresses).await
    }

    /// Every node's estimate, bucket by bucket the lower median, so no one node sets the fee. The
    /// primary has 5 s, the others [`EXTRA_NODE_WAIT`] ([`MultiSubmit`], *A bad node other than
    /// the primary*). A node that fails is left out. With none answering, the primary's error.
    async fn fee_estimate(&self) -> Result<crate::fee::FeeEstimate, RpcError> {
        if self.others.is_empty() {
            return self.primary.fee_estimate().await;
        }
        let deadline = tokio::time::Instant::now() + EXTRA_NODE_WAIT;
        let launched = self.launch(|_, n| async move { n.fee_estimate().await });
        let primary = async {
            tokio::time::timeout(Duration::from_secs(5), self.primary.fee_estimate())
                .await
                .unwrap_or_else(|_| Err(RpcError::Timeout(Duration::from_secs(5))))
        };
        let (first, others) = tokio::join!(primary, answers_by(launched, deadline));
        let ests: Vec<crate::fee::FeeEstimate> =
            std::iter::once(first.clone()).chain(others.into_iter().flatten()).filter_map(Result::ok).collect();
        if ests.is_empty() {
            return first;
        }
        Ok(median_estimate(&ests))
    }

    async fn tip_timestamp_ms(&self) -> Result<u64, RpcError> {
        self.primary.tip_timestamp_ms().await
    }

    /// Held by any node the transaction was submitted to.
    ///
    /// `Ok(false)` only when every node says it does not hold it, since the transaction went to all
    /// of them. An error from any node, with none holding it, is unsure. So is a node left out or
    /// not answering within [`EXTRA_NODE_WAIT`] ([`MultiSubmit`], *A bad node other than the
    /// primary*): it may hold the transaction.
    async fn in_mempool(&self, txid: [u8; 32]) -> Result<bool, RpcError> {
        let deadline = tokio::time::Instant::now() + EXTRA_NODE_WAIT;
        let launched = self.launch(|_, n| async move { n.in_mempool(txid).await });
        let left_out = self.others.len() - launched.len();
        let (primary, others) = tokio::join!(self.primary.in_mempool(txid), answers_by(launched, deadline));
        if matches!(primary, Ok(true)) || others.iter().any(|a| matches!(a, Some(Ok(true)))) {
            return Ok(true);
        }
        primary?;
        if let Some(e) = others.iter().find_map(|a| a.as_ref().and_then(|r| r.as_ref().err())) {
            return Err(e.clone());
        }
        if left_out > 0 || others.iter().any(Option::is_none) {
            return Err(RpcError::Transport(
                "a node other than the primary was left out or did not answer in time: it may hold the transaction".into(),
            ));
        }
        Ok(false)
    }

    /// Every node's tip timestamp: the primary within 5 s, the others within [`EXTRA_NODE_WAIT`]. A
    /// node that does not answer is left out.
    async fn tip_timestamps_ms(&self) -> Vec<u64> {
        let deadline = tokio::time::Instant::now() + EXTRA_NODE_WAIT;
        let launched = self.launch(|_, n| async move { n.tip_timestamp_ms().await });
        let primary =
            async { tokio::time::timeout(Duration::from_secs(5), self.primary.tip_timestamp_ms()).await.ok().and_then(Result::ok) };
        let (first, others) = tokio::join!(primary, answers_by(launched, deadline));
        first.into_iter().chain(others.into_iter().flatten().filter_map(Result::ok)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        verdict: Result<[u8; 32], RpcError>,
        delay: Duration,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl NodeApi for Fake {
        async fn server_info(&self) -> Result<ServerInfo, RpcError> {
            Err(RpcError::Node("unused".into()))
        }
        async fn dag_info(&self) -> Result<DagInfo, RpcError> {
            Err(RpcError::Node("unused".into()))
        }
        async fn submit(&self, _tx: Value) -> Result<[u8; 32], RpcError> {
            tokio::time::sleep(self.delay).await;
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.verdict.clone()
        }
        async fn chain_from(&self, _start_hash: &str) -> Result<ChainUpdate, RpcError> {
            Ok(ChainUpdate::default())
        }
        async fn utxos_by_addresses(&self, _addresses: &[String]) -> Result<Vec<AddressUtxo>, RpcError> {
            Ok(vec![])
        }
    }

    /// Submissions go to every node. The first that takes the transaction answers. With no taker
    /// the primary's verdict counts, unless the primary failed on the wire and another node gave
    /// one.
    #[tokio::test]
    async fn multi_submit_first_taker_answers_and_every_node_gets_the_transaction() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake =
            |verdict: Result<[u8; 32], RpcError>, ms: u64| Fake { verdict, delay: Duration::from_millis(ms), calls: calls.clone() };
        let board = crate::rpc::multi::NodeBoard::new(
            &(0..3)
                .map(|i| crate::rpc::multi::NodeSpec {
                    url: format!("n{i}"),
                    fetch: true,
                    submit: true,
                    connections: 1,
                    cross_check: false,
                    may_lead: true,
                })
                .collect::<Vec<_>>(),
        );
        // A slow primary, a fast taker: the fast one answers at once, the primary still gets it.
        let m = MultiSubmit::new(
            fake(Ok([1; 32]), 300),
            vec![(1, fake(Ok([1; 32]), 5)), (2, fake(Err(RpcError::Transport("down".into())), 1))],
            Some(board.clone()),
        );
        let t0 = std::time::Instant::now();
        assert_eq!(m.submit(json!({})).await, Ok([1; 32]));
        assert!(t0.elapsed() < Duration::from_millis(250), "{:?}", t0.elapsed());
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3, "every node got the transaction");
        let st = board.snapshot();
        assert_eq!((st[0].submits_ok, st[1].submits_ok, st[2].submits_failed), (1, 1, 1), "{st:?}");
        // Nobody takes it: the primary's verdict.
        let ds = RpcError::Node("output already spent by transaction x in the mempool".into());
        let m = MultiSubmit::new(fake(Err(ds.clone()), 1), vec![(1, fake(Err(RpcError::Node("orphan".into())), 1))], None);
        assert_eq!(m.submit(json!({})).await, Err(ds.clone()));
        // The primary failed on the wire: another node's verdict.
        let m = MultiSubmit::new(
            fake(Err(RpcError::Timeout(Duration::from_secs(1))), 1),
            vec![(1, fake(Err(RpcError::Node("transaction x is already in the mempool".into())), 1))],
            None,
        );
        assert_eq!(m.submit(json!({})).await, Err(RpcError::Node("transaction x is already in the mempool".into())));
        // The primary refuses, another node already holds it: the transaction is out there.
        let m = MultiSubmit::new(
            fake(Err(ds.clone()), 1),
            vec![(1, fake(Err(RpcError::Node("transaction x is already in the mempool".into())), 5))],
            None,
        );
        assert_eq!(m.submit(json!({})).await, Err(RpcError::Node("transaction x is already in the mempool".into())));
        // A single node: exactly that node.
        let m: MultiSubmit<Fake> = MultiSubmit::new(fake(Ok([2; 32]), 1), vec![], None);
        assert_eq!(m.submit(json!({})).await, Ok([2; 32]));
    }

    /// A stalled or partitioned secondary that still holds the losing copy of a transaction cannot keep it pending. At the
    /// first submission its "already known" keeps the transaction (the race is open). At a recheck the primary's double
    /// spend or missing input wins and the tracker drops it, so its funding coin is free again. A transaction without
    /// order inputs (a keeper job) is dropped no other way.
    #[tokio::test]
    async fn at_a_recheck_the_primary_decides_a_double_spend_or_a_missing_input() {
        use crate::matcher::submit::{ResendClock, Tracked, Tracker, TrackerConfig};
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fake =
            |verdict: Result<[u8; 32], RpcError>, ms: u64| Fake { verdict, delay: Duration::from_millis(ms), calls: calls.clone() };
        let ds =
            RpcError::Node(format!("output ({}, 0) already spent by transaction {} in the mempool", "ab".repeat(32), "cd".repeat(32)));
        let held = RpcError::Node("transaction x is already in the mempool".into());
        let gone = RpcError::Node("transaction x is an orphan where orphan is disallowed".into());
        let m = MultiSubmit::new(fake(Err(ds.clone()), 5), vec![(1, fake(Err(held.clone()), 1))], None);
        assert_eq!(m.submit(json!({})).await, Err(held.clone()), "the first submission: the race is open");
        assert_eq!(m.resubmit(json!({})).await, Err(ds.clone()), "a recheck: the primary decides");
        // at a recheck, a taker other than the primary waits for the primary's verdict
        let m = MultiSubmit::new(fake(Err(gone.clone()), 30), vec![(1, fake(Ok([3; 32]), 1))], None);
        assert_eq!(m.submit(json!({})).await, Ok([3; 32]));
        assert_eq!(m.resubmit(json!({})).await, Err(gone));
        // the primary has no verdict, or refuses for another reason: as at the first submission
        let m = MultiSubmit::new(fake(Err(RpcError::Transport("down".into())), 1), vec![(1, fake(Err(held.clone()), 5))], None);
        assert_eq!(m.resubmit(json!({})).await, Err(held.clone()));
        let m =
            MultiSubmit::new(fake(Err(RpcError::Node("transaction x is invalid".into())), 1), vec![(1, fake(Ok([4; 32]), 5))], None);
        assert_eq!(m.resubmit(json!({})).await, Ok([4; 32]));
        // through the tracker: a keeper job pending past the timeout, a secondary still holding it
        let m = MultiSubmit::new(fake(Err(ds.clone()), 5), vec![(1, fake(Err(held), 1))], None);
        let mut tr = Tracker::new(TrackerConfig::default());
        let t = Tracked {
            txid: [7; 32],
            spends: [([8; 32], 0)].into_iter().collect(),
            orders: [[9; 32]].into_iter().collect(),
            owners: Default::default(),
            addresses: Default::default(),
            parent: None,
            submitted_daa: 1_000,
            rpc_tx: json!({}),
            accepted: None,
            kind: "refund".into(),
            profit: 1,
            fee: 1,
            fee_rate: 100,
            unconfirmed: false,
            deadline: None,
            resend_until: None,
            retired: None,
            optional: false,
        };
        tr.txs.insert(t.txid, t);
        let at = 1_000 + tr.cfg.pending_timeout;
        let r = tr.recheck_pending(&m, &ResendClock::at(at), true).await;
        assert_eq!(r.dropped.len(), 1, "{r:?}");
        assert!(tr.txs.is_empty() && tr.spent_outpoints().is_empty(), "its inputs are free again");
        assert!(tr.backed_off(at).contains(&[9; 32]));
    }

    /// One step of a scripted node: a delay in milliseconds and the verdict.
    type Step = (u64, Result<[u8; 32], RpcError>);

    /// A node whose submissions follow a script: each call takes the next delay (ms) and verdict,
    /// then `then` for ever. `started` counts the calls that reached it.
    struct Scripted {
        script: std::sync::Mutex<std::collections::VecDeque<Step>>,
        then: Step,
        started: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    fn scripted(script: Vec<Step>, then: Step) -> Scripted {
        Scripted { script: std::sync::Mutex::new(script.into()), then, started: Default::default() }
    }

    impl NodeApi for Scripted {
        async fn server_info(&self) -> Result<ServerInfo, RpcError> {
            Err(RpcError::Node("unused".into()))
        }
        async fn dag_info(&self) -> Result<DagInfo, RpcError> {
            Err(RpcError::Node("unused".into()))
        }
        async fn submit(&self, _tx: Value) -> Result<[u8; 32], RpcError> {
            self.started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next = self.script.lock().unwrap().pop_front();
            let (ms, verdict) = next.unwrap_or_else(|| self.then.clone());
            tokio::time::sleep(Duration::from_millis(ms)).await;
            verdict
        }
        async fn chain_from(&self, _start_hash: &str) -> Result<ChainUpdate, RpcError> {
            Ok(ChainUpdate::default())
        }
        async fn utxos_by_addresses(&self, _addresses: &[String]) -> Result<Vec<AddressUtxo>, RpcError> {
            Ok(vec![])
        }
    }

    fn ds() -> RpcError {
        RpcError::Node(format!("output ({}, 0) already spent by transaction {} in the mempool", "ab".repeat(32), "cd".repeat(32)))
    }

    fn held() -> RpcError {
        RpcError::Node("transaction x is already in the mempool".into())
    }

    /// Runs `m.submit` and returns its answer and how long it took on the runtime's clock.
    async fn timed_submit(m: &MultiSubmit<Scripted>) -> (Result<[u8; 32], RpcError>, Duration) {
        let t0 = tokio::time::Instant::now();
        let r = m.submit(json!({})).await;
        (r, t0.elapsed())
    }

    /// One call slower than `EXTRA_NODE_FAST` ends a node's standing. It is waited for again, and its
    /// "already known" then counts over the primary's double spend, only after its calls were fast
    /// for `EXTRA_NODE_RESTORE`.
    #[tokio::test(start_paused = true)]
    async fn a_slow_extra_node_is_waited_for_again_after_a_minute_of_fast_answers() {
        let primary = scripted(vec![], (0, Err(ds())));
        let extra = scripted(vec![(1_500, Err(held()))], (10, Err(held())));
        let m = MultiSubmit::new(primary, vec![(1, extra)], None);
        // In good standing: waited for, its "already known" keeps the transaction.
        let (r, took) = timed_submit(&m).await;
        assert_eq!((r, took), (Err(held()), Duration::from_millis(1_500)));
        // 1.5 s ends its standing: the primary decides at once.
        for _ in 0..3 {
            let (r, took) = timed_submit(&m).await;
            assert_eq!((r, took), (Err(ds()), Duration::ZERO));
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        // Fast for 60 s and 3 calls: waited for again.
        let (r, took) = timed_submit(&m).await;
        assert_eq!((r, took), (Err(held()), Duration::from_millis(10)));
    }

    /// A node that flaps costs at most one wait per `EXTRA_NODE_RESTORE`: alternating fast and slow
    /// answers, or fast for just over a minute and then one slow answer, again and again.
    #[tokio::test(start_paused = true)]
    async fn a_flapping_extra_node_costs_at_most_one_wait_per_minute() {
        let patterns: [(&str, Vec<u64>); 2] = [
            ("alternating", vec![10, 2_900]),
            ("a minute fast, one slow", {
                let mut v = vec![10; 70];
                v.push(2_900);
                v
            }),
        ];
        for (what, pattern) in patterns {
            let script: Vec<_> = pattern.iter().cycle().take(400).map(|&ms| (ms, Ok([1; 32]))).collect();
            let m = MultiSubmit::new(scripted(vec![], (0, Err(ds()))), vec![(1, scripted(script, (10, Ok([1; 32]))))], None);
            let t0 = tokio::time::Instant::now();
            let mut added = Duration::ZERO;
            for _ in 0..400 {
                added += timed_submit(&m).await.1;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let periods = 1 + (t0.elapsed().as_secs() / EXTRA_NODE_RESTORE.as_secs()) as u32;
            assert!(added <= EXTRA_NODE_WAIT * periods, "{what}: {added:?} over {:?}", t0.elapsed());
        }
    }

    /// A node that never answers gets at most `EXTRA_NODE_CALLS` calls open, and costs one wait.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_extra_node_gets_a_bounded_number_of_calls() {
        let extra = scripted(vec![], (u64::MAX / 4, Ok([1; 32])));
        let started = extra.started.clone();
        let m = MultiSubmit::new(scripted(vec![], (0, Err(ds()))), vec![(1, extra)], None);
        let (r, took) = timed_submit(&m).await;
        assert_eq!((r, took), (Err(ds()), EXTRA_NODE_WAIT), "the first call waits once");
        for _ in 0..10 {
            assert_eq!(timed_submit(&m).await, (Err(ds()), Duration::ZERO));
        }
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), EXTRA_NODE_CALLS);
    }

    /// The primary's "already in the mempool" settles a re-check and a first submission: nobody else
    /// is waited for, even a node in good standing.
    #[tokio::test(start_paused = true)]
    async fn the_primarys_already_known_ends_the_call_at_once() {
        let m = MultiSubmit::new(scripted(vec![], (5, Err(held()))), vec![(1, scripted(vec![], (2_000, Ok([1; 32]))))], None);
        let t0 = tokio::time::Instant::now();
        assert_eq!(m.resubmit(json!({})).await, Err(held()));
        assert_eq!(m.submit(json!({})).await, Err(held()));
        assert_eq!(t0.elapsed(), Duration::from_millis(10));
    }

    /// A node that answers only the fee estimate.
    struct FeeNode(Result<crate::fee::FeeEstimate, RpcError>);

    impl NodeApi for FeeNode {
        async fn server_info(&self) -> Result<ServerInfo, RpcError> {
            Err(RpcError::Node("unused".into()))
        }
        async fn dag_info(&self) -> Result<DagInfo, RpcError> {
            Err(RpcError::Node("unused".into()))
        }
        async fn submit(&self, _tx: Value) -> Result<[u8; 32], RpcError> {
            Err(RpcError::Node("unused".into()))
        }
        async fn chain_from(&self, _start_hash: &str) -> Result<ChainUpdate, RpcError> {
            Ok(ChainUpdate::default())
        }
        async fn utxos_by_addresses(&self, _addresses: &[String]) -> Result<Vec<AddressUtxo>, RpcError> {
            Ok(vec![])
        }
        async fn fee_estimate(&self) -> Result<crate::fee::FeeEstimate, RpcError> {
            self.0.clone()
        }
    }

    /// With several nodes no one node sets the fee. Each bucket is the lower median of the nodes,
    /// and a failing node is left out.
    #[tokio::test]
    async fn the_fee_estimate_is_the_median_of_the_nodes() {
        let e = |p: f64, n: f64, l: f64| Ok(crate::fee::FeeEstimate { priority: p, normal: n, low: l });
        let down = || Err(RpcError::Transport("down".into()));
        // one inflating primary among three: the middle one
        let m = MultiSubmit::new(
            FeeNode(e(9_000.0, 5_000.0, 1_000.0)),
            vec![(1, FeeNode(e(200.0, 150.0, 100.0))), (2, FeeNode(e(300.0, 120.0, 100.0)))],
            None,
        );
        assert_eq!(m.fee_estimate().await, e(300.0, 150.0, 100.0));
        // two answers: the lower; a failing node is skipped
        let m = MultiSubmit::new(
            FeeNode(e(9_000.0, 5_000.0, 1_000.0)),
            vec![(1, FeeNode(down())), (2, FeeNode(e(200.0, 150.0, 100.0)))],
            None,
        );
        assert_eq!(m.fee_estimate().await, e(200.0, 150.0, 100.0));
        // the primary down: the others decide
        let m = MultiSubmit::new(FeeNode(down()), vec![(1, FeeNode(e(250.0, 150.0, 100.0)))], None);
        assert_eq!(m.fee_estimate().await, e(250.0, 150.0, 100.0));
        // none answers: the primary's error; a single node: exactly its estimate
        let m = MultiSubmit::new(FeeNode(down()), vec![(1, FeeNode(down()))], None);
        assert_eq!(m.fee_estimate().await, down());
        let m: MultiSubmit<FeeNode> = MultiSubmit::new(FeeNode(e(9_000.0, 5_000.0, 1_000.0)), vec![], None);
        assert_eq!(m.fee_estimate().await, e(9_000.0, 5_000.0, 1_000.0));
    }

    #[test]
    fn submit_errors_are_classified() {
        let c = classify_submit_error;
        assert_eq!(c("output abc:0 already spent by transaction def in the mempool"), SubmitOutcome::DoubleSpend);
        assert_eq!(c("transaction abc is already in the mempool"), SubmitOutcome::AlreadyKnown);
        assert_eq!(c("transaction abc was already accepted by the consensus"), SubmitOutcome::AlreadyKnown);
        assert_eq!(c("at least one outpoint of the transaction is lacking a matching UTXO entry"), SubmitOutcome::MissingInput);
        assert_eq!(c("transaction abc is an orphan where orphan is disallowed"), SubmitOutcome::MissingInput);
        assert_eq!(
            c("transaction could not be added to the mempool because it's full with transactions with higher priority"),
            SubmitOutcome::Busy
        );
        assert_eq!(c("transaction abc is invalid"), SubmitOutcome::Rejected);
    }

    #[test]
    fn frames_and_chain_updates_parse() {
        assert_eq!(parse_frame(r#"{"id":2,"params":{}}"#, 1).unwrap(), None);
        assert_eq!(parse_frame(r#"{"id":1,"params":{"x":1}}"#, 1).unwrap(), Some(json!({"x":1})));
        assert_eq!(parse_frame(r#"{"id":1,"error":{"message":"bad"}}"#, 1), Err(RpcError::Node("bad".into())));
        let txid = "ab".repeat(32);
        let p = json!({
            "removedChainBlockHashes": ["01"],
            "addedChainBlockHashes": ["02", "03"],
            "chainBlockAcceptedTransactions": [
                {"chainBlockHeader": {"hash": "02", "daaScore": 10}, "acceptedTransactions": [{"verboseData": {"transactionId": txid}}]},
                {"chainBlockHeader": {"hash": "03", "daaScore": 11}, "acceptedTransactions": []}
            ]
        });
        let u = parse_chain_update(&p).unwrap();
        assert_eq!(u.removed, vec!["01".to_string()]);
        assert_eq!(u.added.len(), 2);
        assert_eq!(u.added[0].accepted, vec![[0xab; 32]]);
        assert_eq!(u.added[1].daa_score, 11);
        let bad = json!({"addedChainBlockHashes": ["02"], "chainBlockAcceptedTransactions": []});
        assert!(parse_chain_update(&bad).is_err());
        // a chain block without its DAA score is refused, not taken as DAA 0
        for header in [json!({"hash": "02"}), Value::Null] {
            let p = json!({
                "addedChainBlockHashes": ["02"],
                "chainBlockAcceptedTransactions": [{"chainBlockHeader": header, "acceptedTransactions": []}]
            });
            assert!(matches!(parse_chain_update(&p), Err(RpcError::Decode(m)) if m.contains("without DAA score")));
        }
    }

    /// The connection closes once unused for `idle_close`, and the next call reconnects.
    #[tokio::test]
    async fn the_idle_connection_closes_and_the_next_call_reconnects() {
        use std::sync::atomic::Ordering;
        let (url, sockets, server) = crate::rpc::idle::tests::counting_node(|_| Duration::ZERO).await;
        let mut cfg = WrpcConfig::new(url.clone());
        cfg.idle_close = Duration::from_millis(200);
        let node = WrpcNode::new(cfg);
        assert_eq!(node.call("getSinkBlueScore", json!({})).await.unwrap()["blueScore"], 1);
        assert_eq!(crate::rpc::idle::open_connections(&url), 1);
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(sockets.live.load(Ordering::SeqCst), 0);
        assert_eq!(crate::rpc::idle::open_connections(&url), 0);
        assert_eq!(node.call("getSinkBlueScore", json!({})).await.unwrap()["blueScore"], 1);
        assert_eq!(sockets.accepted.load(Ordering::SeqCst), 2);
        server.abort();
    }
}
