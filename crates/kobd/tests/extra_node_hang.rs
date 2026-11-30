//! An extra node that hangs or is slow never holds the matcher (`matcher::node::MultiSubmit`).
//!
//! The extra nodes here are real wRPC clients (`WrpcNode`) on local mock servers, with the
//! Executor's default timeouts: one server accepts the connection and never answers, one answers
//! every request 20 s late. The primary is a test node that answers at once. Every call a matcher
//! tick makes through the client (a submission that lost its race, the re-check of a pending
//! transaction, a mempool lookup, the fee estimate, the chain's clock) must end within a few
//! seconds, not within the request timeout of the extra node (30 s).
//!
//! Soak 2026-11-30: two public extra nodes hung, and fills fell from about 400 an hour to a few.

use futures_util::{SinkExt, StreamExt};
use kobd::matcher::node::{
    AddressUtxo, ChainUpdate, DagInfo, MultiSubmit, NodeApi, RpcError, ServerInfo, WrpcConfig, WrpcNode, EXTRA_NODE_FAST,
    EXTRA_NODE_WAIT,
};
use kobd::rpc::multi::{NodeBoard, NodeSpec};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

/// What one call through the client may take at most: the wait for the extra nodes plus a margin
/// for a loaded test host. The extra node's request timeout is 30 s.
const BOUND: Duration = Duration::from_secs(5);

/// The primary's double spend: the submission lost its race. The client then waits for the other
/// nodes, since one of them may already hold the transaction.
const DOUBLE_SPEND: &str = "output (ab, 0) already spent by transaction cd in the mempool";
/// The primary still holds the transaction: the usual answer at a re-check of a pending one.
const HELD: &str = "transaction x is already in the mempool";

/// The test's primary: it answers every call at once.
struct Primary {
    submit: Result<[u8; 32], RpcError>,
}

/// A node of the client: the test primary, or a real wRPC client of a mock server.
enum Node {
    Primary(Primary),
    Wrpc(Box<WrpcNode>),
}

impl NodeApi for Node {
    async fn server_info(&self) -> Result<ServerInfo, RpcError> {
        match self {
            Node::Primary(_) => Err(RpcError::Node("unused".into())),
            Node::Wrpc(w) => w.server_info().await,
        }
    }
    async fn dag_info(&self) -> Result<DagInfo, RpcError> {
        match self {
            Node::Primary(_) => Err(RpcError::Node("unused".into())),
            Node::Wrpc(w) => w.dag_info().await,
        }
    }
    async fn submit(&self, tx: Value) -> Result<[u8; 32], RpcError> {
        match self {
            Node::Primary(p) => p.submit.clone(),
            Node::Wrpc(w) => w.submit(tx).await,
        }
    }
    async fn chain_from(&self, start_hash: &str) -> Result<ChainUpdate, RpcError> {
        match self {
            Node::Primary(_) => Ok(ChainUpdate::default()),
            Node::Wrpc(w) => w.chain_from(start_hash).await,
        }
    }
    async fn utxos_by_addresses(&self, addresses: &[String]) -> Result<Vec<AddressUtxo>, RpcError> {
        match self {
            Node::Primary(_) => Ok(vec![]),
            Node::Wrpc(w) => w.utxos_by_addresses(addresses).await,
        }
    }
    async fn fee_estimate(&self) -> Result<kobd::fee::FeeEstimate, RpcError> {
        match self {
            Node::Primary(_) => Ok(kobd::fee::FeeEstimate { priority: 3.0, normal: 2.0, low: 1.0 }),
            Node::Wrpc(w) => w.fee_estimate().await,
        }
    }
    async fn tip_timestamp_ms(&self) -> Result<u64, RpcError> {
        match self {
            Node::Primary(_) => Ok(1_000),
            Node::Wrpc(w) => w.tip_timestamp_ms().await,
        }
    }
    async fn in_mempool(&self, txid: [u8; 32]) -> Result<bool, RpcError> {
        match self {
            Node::Primary(_) => Ok(false),
            Node::Wrpc(w) => w.in_mempool(txid).await,
        }
    }
}

/// How a mock extra node behaves.
#[derive(Clone, Copy)]
enum Mock {
    /// It accepts the TCP connection and never says a word, not even the WebSocket handshake.
    Mute,
    /// It completes the WebSocket handshake, reads every request and never answers.
    Silent,
    /// It answers every request this much later, one after another.
    Late(Duration),
    /// It answers its requests after the first delay and the second in turn: fast, slow, fast, ...
    Flap(Duration, Duration),
}

/// Starts a mock extra node. Returns its URL and the count of requests it received.
async fn mock(how: Mock) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    tokio::spawn(async move {
        let mut held = vec![];
        loop {
            let Ok((sock, _)) = listener.accept().await else { return };
            if let Mock::Mute = how {
                held.push(sock);
                continue;
            }
            let seen = seen.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else { return };
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else { continue };
                    let k = seen.fetch_add(1, Ordering::SeqCst);
                    let d = match how {
                        Mock::Late(d) => d,
                        Mock::Flap(fast, slow) => [fast, slow][k % 2],
                        Mock::Mute | Mock::Silent => continue,
                    };
                    let req: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                    tokio::time::sleep(d).await;
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let answer = match req.get("method").and_then(Value::as_str) {
                        Some("submitTransaction") => json!({"id": id, "params": {"transactionId": "11".repeat(32)}}),
                        Some("getMempoolEntry") => json!({"id": id, "params": {}}),
                        _ => json!({"id": id, "error": {"message": "unsupported"}}),
                    };
                    if ws.send(Message::text(answer.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, requests)
}

/// A client with the test primary (answering `submit`) and the extra nodes `extras`, with a board
/// over all of them.
fn client(submit: Result<[u8; 32], RpcError>, extras: &[String]) -> (MultiSubmit<Node>, Arc<NodeBoard>) {
    let spec =
        |url: &str| NodeSpec { url: url.into(), fetch: true, submit: true, connections: 1, cross_check: false, may_lead: false };
    let specs: Vec<NodeSpec> = std::iter::once(spec("primary")).chain(extras.iter().map(|u| spec(u))).collect();
    let board = NodeBoard::new(&specs);
    // The Executor's own clients of the extra nodes: default timeouts (`executor::multi_submit`).
    let others =
        extras.iter().enumerate().map(|(k, u)| (k + 1, Node::Wrpc(Box::new(WrpcNode::new(WrpcConfig::new(u.clone())))))).collect();
    (MultiSubmit::new(Node::Primary(Primary { submit }), others, Some(board.clone())), board)
}

/// Runs `n` times each call a matcher tick makes through the client and checks that each ends
/// within [`BOUND`].
async fn ticks(m: &MultiSubmit<Node>, n: usize, what: &str) {
    for k in 0..n {
        let calls: [(&str, Duration); 5] = [
            ("a submission that lost its race", timed(m.submit(json!({}))).await),
            ("the re-check of a pending transaction", timed(m.resubmit(json!({}))).await),
            ("a mempool lookup", timed(m.in_mempool([5; 32])).await),
            ("the fee estimate", timed(m.fee_estimate()).await),
            ("the chain's clock", timed(m.tip_timestamps_ms()).await),
        ];
        for (call, took) in calls {
            assert!(took < BOUND, "{what}, tick {k}: {call} took {took:?} (bound {BOUND:?})");
        }
    }
}

async fn timed<T>(f: impl std::future::Future<Output = T>) -> Duration {
    let t0 = Instant::now();
    let _ = f.await;
    t0.elapsed()
}

/// The bound of the test is above the client's own wait, and far below the extra node's request
/// timeout.
#[test]
fn the_bound_is_the_wait_plus_a_margin() {
    assert!(EXTRA_NODE_WAIT < BOUND && BOUND < WrpcConfig::new("ws://x").request_timeout);
}

/// An extra node that accepts the connection and never answers, before and after the WebSocket
/// handshake, delays no call of a tick by more than the bound: the primary decides.
#[tokio::test]
async fn an_extra_node_that_never_answers_holds_no_tick() {
    let (mute, _) = mock(Mock::Mute).await;
    let (silent, _) = mock(Mock::Silent).await;
    let (m, _) = client(Err(RpcError::Node(DOUBLE_SPEND.into())), &[mute.clone(), silent.clone()]);
    let t0 = Instant::now();
    ticks(&m, 6, "two hanging extra nodes, the primary refuses").await;
    // The primary's verdicts stand.
    assert_eq!(m.submit(json!({})).await, Err(RpcError::Node(DOUBLE_SPEND.into())));
    assert_eq!(m.in_mempool([5; 32]).await.ok(), None, "a node that does not answer leaves the lookup unsure");
    assert_eq!(m.fee_estimate().await.unwrap().normal, 2.0, "the primary's estimate");
    assert_eq!(m.tip_timestamps_ms().await, vec![1_000]);
    // Six ticks cost one wait, not one per call: a node that missed the wait is not waited for
    // again.
    assert!(t0.elapsed() < BOUND, "{:?}", t0.elapsed());

    // At a re-check the primary still holds the transaction: kept at once.
    let (m, _) = client(Err(RpcError::Node(HELD.into())), &[mute, silent]);
    ticks(&m, 3, "two hanging extra nodes, the primary holds the transaction").await;
    assert_eq!(m.resubmit(json!({})).await, Err(RpcError::Node(HELD.into())));
}

/// An extra node that answers every request 20 s late is not waited for either, and it still gets
/// the transactions.
#[tokio::test]
async fn an_extra_node_that_answers_late_holds_no_tick() {
    let (late, requests) = mock(Mock::Late(Duration::from_secs(20))).await;
    let (m, _) = client(Err(RpcError::Node(DOUBLE_SPEND.into())), &[late]);
    let t0 = Instant::now();
    ticks(&m, 6, "an extra node 20 s late").await;
    assert!(t0.elapsed() < BOUND, "{:?}", t0.elapsed());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(requests.load(Ordering::SeqCst) >= 1, "the late node got the first submission");
}

/// A node judged unusable (an alarm, `rpc::judge`) gets no call at all until the alarm ends.
#[tokio::test]
async fn a_node_with_an_alarm_gets_no_call() {
    let (silent, requests) = mock(Mock::Silent).await;
    let (m, board) = client(Err(RpcError::Node(DOUBLE_SPEND.into())), std::slice::from_ref(&silent));
    for _ in 0..kobd::rpc::judge::TIMEOUTS {
        kobd::rpc::judge::timed_out(&silent, &silent);
    }
    assert_eq!(board.snapshot()[1].state, "cut");
    let t0 = Instant::now();
    ticks(&m, 3, "an extra node with an alarm").await;
    assert!(t0.elapsed() < Duration::from_secs(1), "a node with an alarm costs no wait: {:?}", t0.elapsed());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 0, "no request reached the node with an alarm");
    assert_eq!(m.in_mempool([5; 32]).await.ok(), None, "a node left out leaves the lookup unsure");
}

/// `n` lost races and `n` re-checks of a pending transaction the primary still holds, in a row,
/// with `extra` as the only extra node. Returns how long they took in all.
async fn races_and_rechecks(extra: &str, n: usize) -> Duration {
    let (lost, _) = client(Err(RpcError::Node(DOUBLE_SPEND.into())), &[extra.to_string()]);
    let (held, _) = client(Err(RpcError::Node(HELD.into())), &[extra.to_string()]);
    let t0 = Instant::now();
    for _ in 0..n {
        // Waited for, the extra node takes the transaction within the wait; not waited for, the
        // primary refuses it.
        let _ = lost.submit(json!({})).await;
        // The primary's "already in the mempool" settles a re-check: nobody else is waited for.
        let _ = held.resubmit(json!({})).await;
    }
    t0.elapsed()
}

/// An extra node that answers every call just inside the wait (2.9 s) costs one wait in all, not
/// one per call: one call slower than `EXTRA_NODE_FAST` ends its standing.
#[tokio::test]
async fn an_extra_node_just_inside_the_wait_costs_one_wait() {
    let slow = Duration::from_millis(2_900);
    assert!(EXTRA_NODE_FAST < slow && slow < EXTRA_NODE_WAIT);
    let (node, _) = mock(Mock::Late(slow)).await;
    let took = races_and_rechecks(&node, 8).await;
    assert!(took < BOUND, "16 calls took {took:?}: more than one wait");
}

/// An extra node that answers fast and slow in turn costs one wait too: it is waited for again only
/// once its calls were fast for `EXTRA_NODE_RESTORE`.
#[tokio::test]
async fn an_extra_node_that_flaps_costs_one_wait() {
    let (node, _) = mock(Mock::Flap(Duration::from_millis(50), Duration::from_millis(2_900))).await;
    let took = races_and_rechecks(&node, 10).await;
    assert!(took < BOUND, "20 calls took {took:?}: more than one wait");
}
