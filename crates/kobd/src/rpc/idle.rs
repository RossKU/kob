//! Idle node connections: when each was last used, how many are open, and the sweep that closes
//! the idle ones.
//!
//! A node is often someone else's, and a public node serves many clients. So a connection that
//! nothing used for [`IDLE_CLOSE`] is closed, even when its slot is never asked for again.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// How long a node connection may stay unused before it is closed, 60 s.
///
/// A follower at the tip uses its main connection at every poll, so that one stays open. The
/// further connections open for a burst, such as a catch-up's windows or the chain proofs of a
/// batch, and are given back a minute after it. Reopening one costs a handshake, which is small
/// next to a minute.
pub const IDLE_CLOSE: Duration = Duration::from_secs(60);

/// How long the sweep waits to send a WebSocket close frame before it drops the connection.
const CLOSE_WAIT: Duration = Duration::from_secs(1);

/// Open connections per configured node URL, in this process.
static OPEN: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn open_map() -> std::sync::MutexGuard<'static, BTreeMap<String, usize>> {
    OPEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Connections this process holds open now to the node configured as `url`.
///
/// It counts every client of that URL: the indexer's, the matcher's and the x402 facilitator's.
pub fn open_connections(url: &str) -> usize {
    open_map().get(url).copied().unwrap_or(0)
}

/// Connections this process holds open now to all nodes.
pub fn open_connections_total() -> usize {
    open_map().values().sum()
}

/// One open connection to the node configured as `url`, counted in [`open_connections`] while it
/// lives.
pub struct Counted(String);

impl Counted {
    /// Counts one more connection to `url`.
    pub fn new(url: &str) -> Self {
        *open_map().entry(url.to_string()).or_insert(0) += 1;
        Counted(url.to_string())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        let mut m = open_map();
        if let Some(n) = m.get_mut(&self.0) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.0);
            }
        }
    }
}

/// A connection, when a request on it last finished, and its count in [`open_connections`].
pub struct Held<C> {
    /// The connection itself.
    pub conn: C,
    used: Instant,
    _open: Counted,
}

impl<C> Held<C> {
    /// A connection to the node configured as `url`, opened now.
    pub fn new(conn: C, url: &str) -> Self {
        Held { conn, used: Instant::now(), _open: Counted::new(url) }
    }

    /// A request on it finished now.
    pub fn touch(&mut self) {
        self.used = Instant::now();
    }
}

/// A WebSocket of the async clients.
pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A held connection that the sweep can close.
pub trait Socket: Send + 'static {
    /// The WebSocket the close frame goes out on.
    fn ws(&mut self) -> &mut Ws;
}

impl Socket for Ws {
    fn ws(&mut self) -> &mut Ws {
        self
    }
}

impl Socket for (Ws, String) {
    fn ws(&mut self) -> &mut Ws {
        &mut self.0
    }
}

/// One connection slot of an async client. A request holds its lock while it runs.
pub type Slot<C> = tokio::sync::Mutex<Option<Held<C>>>;

/// Runs the sweep of one client's slots ([`Sweeper::start`]).
#[derive(Default)]
pub struct Sweeper {
    running: Arc<AtomicBool>,
}

/// Clears [`Sweeper::running`] when the sweep task ends or its runtime drops it, so that the next
/// connection starts a new one.
struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Sweeper {
    /// Starts the sweep of `slots` on the current runtime, unless it runs already.
    ///
    /// A client calls it where it opens a connection, which is always inside a runtime. Outside one
    /// it does nothing. The sweep holds the slots weakly and ends once the client is dropped.
    pub fn start<C: Socket>(&self, slots: impl FnOnce() -> Vec<Weak<Slot<C>>>, limit: Duration) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        if self.running.swap(true, Ordering::AcqRel) {
            return;
        }
        rt.spawn(sweep(slots(), limit, Running(self.running.clone())));
    }
}

/// Closes every connection of `slots` unused for `limit`, a few times per `limit`.
///
/// It only takes a slot no request holds (`try_lock`), and only for as long as it takes the
/// connection out, so it never delays a call.
async fn sweep<C: Socket>(slots: Vec<Weak<Slot<C>>>, limit: Duration, _running: Running) {
    let every = (limit / 4).max(Duration::from_millis(10));
    loop {
        tokio::time::sleep(every).await;
        let mut alive = false;
        for slot in &slots {
            let Some(slot) = slot.upgrade() else { continue };
            alive = true;
            let idle = match slot.try_lock() {
                Ok(mut g) if g.as_ref().is_some_and(|h| h.used.elapsed() >= limit) => g.take(),
                _ => None,
            };
            drop(slot);
            if let Some(mut h) = idle {
                let _ = tokio::time::timeout(CLOSE_WAIT, h.conn.ws().close(None)).await;
            }
        }
        if !alive {
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::open_connections;
    use crate::rpc::types::{Verbosity, VspcRequest};
    use crate::rpc::{ChainSource, Hash32, WrpcClient, WrpcConfig};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message;

    /// The live and the accepted sockets of a [`counting_node`].
    pub(crate) struct Sockets {
        pub live: Arc<AtomicUsize>,
        pub accepted: Arc<AtomicUsize>,
    }

    struct Live(Arc<AtomicUsize>);

    impl Drop for Live {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A JSON node that answers every request with `{"blueScore": 1}` after `delay(method)`, and
    /// counts its live sockets. A socket counts until the client closes or drops it, a request in
    /// wait included.
    pub(crate) async fn counting_node(delay: fn(&str) -> Duration) -> (String, Sockets, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let live = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::new(AtomicUsize::new(0));
        let sockets = Sockets { live: live.clone(), accepted: accepted.clone() };
        let server = tokio::spawn(async move {
            loop {
                let Ok((s, _)) = listener.accept().await else { return };
                accepted.fetch_add(1, Ordering::SeqCst);
                live.fetch_add(1, Ordering::SeqCst);
                let guard = Live(live.clone());
                tokio::spawn(async move {
                    let _guard = guard;
                    let Ok(mut ws) = tokio_tungstenite::accept_async(s).await else { return };
                    loop {
                        let t = match ws.next().await {
                            None | Some(Err(_)) => return,
                            Some(Ok(Message::Text(t))) => t,
                            Some(Ok(_)) => continue,
                        };
                        let req: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
                        let answer = serde_json::json!({ "id": req["id"], "params": { "blueScore": 1 } });
                        // The client sends nothing else while it waits: a frame here closes.
                        tokio::select! {
                            _ = tokio::time::sleep(delay(req["method"].as_str().unwrap_or(""))) => {}
                            _ = ws.next() => return,
                        }
                        if ws.send(Message::text(answer.to_string())).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (format!("ws://{addr}"), sockets, server)
    }

    /// Windows time out after 5 s of the node's wait, small calls answer after 50 ms.
    fn slow_windows(method: &str) -> Duration {
        match method {
            "getVirtualChainFromBlockV2" => Duration::from_secs(5),
            _ => Duration::from_millis(50),
        }
    }

    fn client(url: &str, idle: Duration) -> Arc<WrpcClient> {
        let mut cfg = WrpcConfig::new(url);
        cfg.request_timeout = Duration::from_millis(300);
        cfg.small_connections = 3;
        cfg.vspc_connections = 2;
        cfg.idle_close = idle;
        Arc::new(WrpcClient::new(cfg))
    }

    async fn overlapping_calls(c: &Arc<WrpcClient>, small: usize, windows: usize) {
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..small {
            let c = c.clone();
            calls.spawn(async move { assert_eq!(c.sink_blue_score().await.unwrap(), 1) });
        }
        for _ in 0..windows {
            let c = c.clone();
            calls.spawn(async move {
                let r = c.vspc_v2(VspcRequest::new(Hash32([1; 32]), Verbosity::High, None)).await;
                assert!(matches!(r, Err(crate::rpc::RpcError::Timeout(_))), "{r:?}");
            });
        }
        while let Some(r) = calls.join_next().await {
            r.unwrap();
        }
    }

    /// Overlapping small calls and windows that time out never hold more connections than the
    /// client has slots, round after round. The client's count is sampled all the time, and the
    /// node's once each round settled.
    #[tokio::test]
    async fn connections_never_exceed_the_slots() {
        const SLOTS: usize = 3 + 2;
        let (url, sockets, server) = counting_node(slow_windows).await;
        let c = client(&url, super::IDLE_CLOSE);
        let most = Arc::new(AtomicUsize::new(0));
        let sampler = {
            let (url, most) = (url.clone(), most.clone());
            tokio::spawn(async move {
                loop {
                    most.fetch_max(open_connections(&url), Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
        };
        for round in 0..5 {
            overlapping_calls(&c, 8, 4).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let live = sockets.live.load(Ordering::SeqCst);
            assert!(live <= SLOTS, "round {round}: {live} sockets at the node");
            assert_eq!(live, open_connections(&url), "round {round}: the client counts what the node sees");
        }
        sampler.abort();
        assert!(most.load(Ordering::SeqCst) <= SLOTS, "{} connections at once", most.load(Ordering::SeqCst));
        assert!(sockets.accepted.load(Ordering::SeqCst) > SLOTS, "the windows that timed out reconnected");
        drop(c);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(sockets.live.load(Ordering::SeqCst), 0, "a dropped client closes its connections");
        assert_eq!(open_connections(&url), 0);
        server.abort();
    }

    /// With no calls, every connection closes once the idle limit passed.
    #[tokio::test]
    async fn idle_connections_close_without_a_call() {
        let (url, sockets, server) = counting_node(|_| Duration::from_millis(50)).await;
        let c = client(&url, Duration::from_millis(300));
        overlapping_calls(&c, 6, 0).await;
        assert!(sockets.live.load(Ordering::SeqCst) > 1, "the overlapping calls opened further connections");
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        assert_eq!(sockets.live.load(Ordering::SeqCst), 0);
        assert_eq!(open_connections(&url), 0);
        server.abort();
    }

    /// A call after the idle close opens a new connection and succeeds.
    #[tokio::test]
    async fn a_call_after_the_idle_close_reconnects() {
        let (url, sockets, server) = counting_node(|_| Duration::ZERO).await;
        let c = client(&url, Duration::from_millis(200));
        assert_eq!(c.sink_blue_score().await.unwrap(), 1);
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(sockets.live.load(Ordering::SeqCst), 0);
        assert_eq!(c.sink_blue_score().await.unwrap(), 1);
        assert_eq!(sockets.accepted.load(Ordering::SeqCst), 2);
        assert_eq!(open_connections(&url), 1);
        server.abort();
    }
}
