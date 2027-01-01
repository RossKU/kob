//! End-to-end tests of the REST and WebSocket API against a seeded on-disk SQLite database.

use super::*;
use crate::hex::{self, Hash32};
use crate::indexer::db::{open_writer, ReadPool};
use crate::indexer::ids::intern;
use crate::indexer::status::{FillNotice, FollowerState};
use crate::tokens::{TokenAllowlist, TokenEntry};
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use rusqlite::{params, Connection};
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: u8 = 0x11;
const MAKER: u8 = 0xaa;
/// One whole token of the fixtures in base units: the token has 3 decimals (scale 1 000). Prices
/// are sompi per whole token.
const W: i64 = 1_000;

fn cid(n: u8) -> Vec<u8> {
    vec![n; 32]
}

fn h(n: u8) -> String {
    hex::encode(&cid(n))
}

struct Env {
    _dir: tempfile::TempDir,
    w: Connection,
    state: ApiState,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

fn env(tweak: impl FnOnce(&mut ApiConfig)) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.sqlite3");
    let w = open_writer(&path, "testnet-10").unwrap();
    let pool = ReadPool::open(&path, 2).unwrap();
    // The steps of the read budget as in production; its wall bound wide, so a loaded runner never turns a test read into a
    // `read_budget` refusal (the tests of the budget set theirs).
    pool.set_budget(crate::indexer::db::READ_BUDGET_STEPS, std::time::Duration::from_secs(60));
    let health = Arc::new(HealthState::new("testnet-10"));
    health.update(|s| {
        s.state = FollowerState::Following;
        s.node_daa = Some(1010);
        s.cursor_daa = 1000;
        // The cursor block's time is known (readiness needs it) and not in the past, so the reads'
        // present is the cursor itself whatever time a test takes; tests of the lag set their own.
        s.cursor_time_unix_ms = Some(now_ms() + 60_000);
    });
    let mut cfg = ApiConfig::default();
    cfg.rate_limit.per_ip_rps = 0.0;
    cfg.rate_limit.global_rps = 0.0;
    tweak(&mut cfg);
    let tokens = TokenAllowlist::from_entries([TokenEntry {
        ticker: "KRON".into(),
        covenant_id: Hash32([TOKEN; 32]),
        template_hash: None,
        extension_commitment: None,
        decimals: Some(3),
        family: None,
        enabled: true,
        template_id: None,
        powers: vec![],
    }]);
    let (events, _) = tokio::sync::broadcast::channel(16);
    let state = ApiState {
        pool,
        generation: Default::default(),
        health,
        events,
        tokens: Arc::new(tokens),
        cfg,
        settle_depth_daa: 100,
        daa_per_second: 10,
        lag_alarm_hours: vec![1, 6, 12, 24],
        min_order_value_sompi: 100_000_000,
        logo: None,
        votes: None,
        price: None,
    };
    Env { _dir: dir, w, state }
}

/// An order of scale 1 000 (one whole token) and minimum fill 1 000 at `price` sompi per whole
/// token. `initial` and `remaining` in base units.
#[allow(clippy::too_many_arguments)]
fn seed_order(
    c: &Connection,
    id: u8,
    side: i64,
    price: i64,
    block: i64,
    status: &str,
    initial: Option<i64>,
    remaining: Option<i64>,
    listed: bool,
    maker: u8,
) {
    let template = kob_protocol::artifacts::pinned_hash(if side == 1 {
        kob_protocol::artifacts::TemplateId::KobAsk
    } else {
        kob_protocol::artifacts::TemplateId::KobBid
    });
    c.execute(
        "INSERT INTO orders (covenant_id, contract, template_id, family, side, maker_id, token_id, scale, min_fill, price, tip, \
         expiry_daa, in_book, initial_amount, genesis_state, genesis_block, genesis_daa, listed, unlisted_reason) \
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, 1000, 1000, ?7, 0, 100000000, 1, ?8, x'00', ?9, ?10, ?11, ?12)",
        params![
            cid(id),
            if side == 1 { "KobAsk" } else { "KobBid" },
            intern(c, &template).unwrap(),
            side,
            intern(c, &cid(maker)).unwrap(),
            intern(c, &cid(TOKEN)).unwrap(),
            price,
            initial,
            block,
            block * 100,
            listed as i64,
            if listed { None } else { Some("token_not_allowlisted") }
        ],
    )
    .unwrap();
    c.execute(
        "INSERT INTO order_state (order_id, status, filled_amount, remaining_amount, amount_exact, cur_txid, cur_idx, cur_value, state_known, last_block, last_daa) \
         VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), ?2, ?3, ?4, ?8, ?5, 0, 123456789012, 1, ?6, ?7)",
        params![cid(id), status, initial.unwrap_or(0) - remaining.unwrap_or(0), remaining, cid(id + 100), block, block * 100, initial.is_some() as i64],
    )
    .unwrap();
    // Ask-side orders are liquidity only with an exact live custody UTXO (`amountLeft` base units).
    if side == 1 && remaining.unwrap_or(0) > 0 {
        intern(c, &cid(TOKEN)).unwrap();
        c.execute(
            "INSERT INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa) \
             VALUES (?1, 1, (SELECT id FROM ids WHERE h = ?2), (SELECT id FROM orders WHERE covenant_id = ?3), ?4, 100000000, 'custody', ?5, ?6)",
            params![cid(id + 100), cid(TOKEN), cid(id), remaining.unwrap(), block, block * 100],
        )
        .unwrap();
    }
}

#[allow(clippy::too_many_arguments)]
fn seed_event(c: &Connection, cov: u8, block: i64, daa: i64, kind: &str, side: i64, amount: i64, price: i64) {
    intern(c, &cid(TOKEN)).unwrap();
    c.execute(
        "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, payout, closes, detail) \
         VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), ?2, ?3, 1700000000000, ?4, 0, ?5, (SELECT id FROM ids WHERE h = ?6), ?7, ?8, ?9, 5000, 0, '{\"k\":1}')",
        params![cid(cov), block, daa, cid(block as u8 + 50), kind, cid(TOKEN), side, amount, price],
    )
    .unwrap();
}

fn seed_all(c: &Connection) {
    seed_order(c, 1, 1, 300_000, 1, "open", Some(10 * W), Some(10 * W), true, MAKER);
    seed_order(c, 2, 1, 250_000, 2, "partial", Some(10 * W), Some(4 * W), true, MAKER);
    seed_order(c, 3, 1, 250_000, 3, "open", Some(5 * W), Some(5 * W), true, MAKER);
    seed_order(c, 4, 1, 100_000, 4, "open", Some(5 * W), Some(5 * W), false, 0xbb);
    seed_order(c, 5, 1, 90_000, 5, "filled", Some(5 * W), Some(0), true, 0xbb);
    seed_order(c, 6, 2, 240_000, 1, "open", None, Some(3 * W), true, 0xcc);
    seed_order(c, 7, 2, 260_000, 2, "open", None, Some(7 * W), true, 0xcc);
    // A child (exit) of order 2.
    c.execute("UPDATE orders SET parent = ?1 WHERE covenant_id = ?2", params![cid(2), cid(5)]).unwrap();
    seed_event(c, 2, 2, 200, "create", 1, 0, 250_000);
    seed_event(c, 2, 6, 800, "fill", 1, 2 * W, 250_000);
    seed_event(c, 2, 8, 985, "fill", 1, W, 250_000);
    seed_event(c, 6, 9, 990, "fill", 2, 3 * W, 240_000);
    c.execute("INSERT INTO blocks (seq, hash, daa) VALUES (9, ?1, 990)", params![cid(0x70)]).unwrap();
}

fn peer(ip: &str) -> axum::extract::ConnectInfo<SocketAddr> {
    axum::extract::ConnectInfo(SocketAddr::new(ip.parse().unwrap(), 4000))
}

async fn get_from(app: &Router, uri: &str, from: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder().uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut().insert(peer(from));
    let resp = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (parts.status, parts.headers, v)
}

async fn get(app: &Router, uri: &str) -> (StatusCode, Value) {
    let (s, _, v) = get_from(app, uri, "127.0.0.1", &[]).await;
    (s, v)
}

fn ids(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|o| o["covenant_id"].as_str().unwrap().to_string()).collect()
}

/// `/v1/health` serves the store counters from memory (finding R3C2-1). With the light lane held by a long read, it still answers
/// at once, with the counters it read last; it never queues behind the lane.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_answers_while_the_light_lane_is_busy() {
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    let (_, v) = get(&app, "/v1/health").await;
    assert_eq!(v["counters"]["orders_total"], 7);
    // the production wall budget: the read below runs past it
    e.state.pool.set_budget(crate::indexer::db::READ_BUDGET_STEPS, crate::indexer::db::READ_BUDGET_WALL);
    let pool = e.state.pool.clone();
    let busy = tokio::spawn(async move {
        pool.with_light(|_| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            Ok(())
        })
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // a commit makes the counters old, and the read that refreshes them waits for the lane
    e.state.generation.bump();
    let t0 = std::time::Instant::now();
    let (s, v) = get(&app, "/v1/health").await;
    assert_eq!(s, StatusCode::OK);
    assert!(t0.elapsed() < std::time::Duration::from_secs(1), "{:?}", t0.elapsed());
    assert_eq!(v["counters"]["orders_total"], 7, "the last counters: {v}");
    // a read of 3 s is past its wall budget: it ends refused
    assert!(matches!(busy.await.unwrap(), Err(crate::indexer::db::DbError::ReadBudget)));
}

#[tokio::test]
async fn health_and_ready() {
    let e = env(|_| {});
    seed_all(&e.w);
    // The node claims 10 DAA more than the cursor, and the cursor block's verified time is a second
    // ago: `lag_seconds` is that age (the shared test environment leaves the cursor time unset, so
    // the reads' present is the cursor itself).
    e.state.health.update(|h| {
        h.node_daa = Some(1000);
        h.cursor_daa = 990;
        h.cursor_time_unix_ms = Some(now_ms() - 1_000);
    });
    let app = router(e.state.clone());
    let (s, v) = get(&app, "/v1/health").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "following");
    assert_eq!(v["ok"], true);
    assert_eq!(v["caught_up"], true, "the matcher plans only while the store is caught up");
    assert_eq!(v["lag_daa"], 10);
    assert!(v["lag_seconds"].as_u64().is_some_and(|l| (1..=5).contains(&l)), "the cursor block's age: {v}");
    assert!(v["alarms"].as_array().unwrap().is_empty());
    assert_eq!(v["counters"]["orders_total"], 7);
    assert_eq!(v["counters"]["orders_by_status"]["open"], 5);
    assert_eq!(v["counters"]["last_block_seq"], 9);
    // The build that answers: the crate version, its commit when the build set one, the KOB1
    // payload version it handles.
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["commit"].as_str(), option_env!("KOB_GIT_COMMIT").map(str::trim).filter(|c| !c.is_empty()));
    assert_eq!(v["payload_version"], kob_protocol::payload::PAYLOAD_VERSION);
    // The smallest order the executor lists, in sompi as a decimal string (the web app warns below
    // it).
    assert_eq!(v["min_order_value_sompi"], "100000000");
    let (s, v) = get(&app, "/v1/health/ready").await;
    assert_eq!((s, &v["ready"]), (StatusCode::OK, &Value::Bool(true)));

    // The node claims to be 2 hours ahead of a current cursor: its claim is shown (`lag_daa`) and
    // decides nothing (finding R7B-M1).
    e.state.health.update(|h| h.node_daa = Some(990 + 2 * 3600 * 10));
    let (s, v) = get(&app, "/v1/health").await;
    assert_eq!((s, &v["ok"], v["lag_daa"].as_u64()), (StatusCode::OK, &Value::Bool(true), Some(2 * 3600 * 10)));
    assert!(v["lag_seconds"].as_u64().is_some_and(|l| l <= 5) && v["alarms"].as_array().unwrap().is_empty(), "{v}");
    let (s, _) = get(&app, "/v1/health/ready").await;
    assert_eq!(s, StatusCode::OK);

    // The cursor block 2 hours old by the local clock: alarm at 1h, not ready, health still 200.
    e.state.health.update(|h| {
        h.node_daa = Some(1000);
        h.cursor_time_unix_ms = Some(now_ms() - 2 * 3_600_000);
    });
    let (s, v) = get(&app, "/v1/health").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], false);
    assert_eq!(v["alarms"].as_array().unwrap().len(), 1);
    assert_eq!(v["alarms"][0]["lag_hours_at_least"], 1);
    let (s, _) = get(&app, "/v1/health/ready").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);

    // Still "following", but no progress for 11 minutes: a hung follower is not ok (finding C-M1).
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    e.state.health.update(|h| {
        h.node_daa = Some(1000);
        h.cursor_time_unix_ms = Some(now - 1_000);
        h.last_progress_unix_ms = now - 660_000;
    });
    let (_, v) = get(&app, "/v1/health").await;
    assert_eq!((&v["ok"], &v["stale"]), (&Value::Bool(false), &Value::Bool(true)));
    let (s, v) = get(&app, "/v1/health/ready").await;
    assert_eq!((s, v["reason"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("no progress for 10 minutes")));
    e.state.health.update(|h| h.last_progress_unix_ms = now);
    let (_, v) = get(&app, "/v1/health").await;
    assert_eq!((&v["ok"], &v["stale"]), (&Value::Bool(true), &Value::Bool(false)));

    e.state.health.update(|h| {
        h.node_daa = Some(1000);
        h.state = FollowerState::Gap;
    });
    let (s, v) = get(&app, "/v1/health/ready").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["ready"], false);
}

#[tokio::test]
async fn tokens_list_counts() {
    let e = env(|_| {});
    seed_all(&e.w);
    let (s, v) = get(&router(e.state.clone()), "/v1/tokens").await;
    assert_eq!(s, StatusCode::OK);
    let t = &v["tokens"][0];
    assert_eq!(t["ticker"], "KRON");
    assert_eq!(t["covenant_id"], h(TOKEN));
    assert_eq!((t["decimals"].as_i64(), t["scale"].as_i64()), (Some(3), Some(1000)));
    assert_eq!(t["open_asks"], 3);
    assert_eq!(t["open_bids"], 2);
}

/// The hot reads are kept for the store's data generation (`api::cache`): within one the answer is
/// the kept one, and a change the write path commits (a new generation) is read at once. The reads
/// that depend on the clock key on it as well.
#[tokio::test]
async fn hot_reads_are_kept_for_one_data_generation() {
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    let asks = |v: &Value| v["tokens"][0]["open_asks"].as_i64();
    let (_, v) = get(&app, "/v1/tokens").await;
    assert_eq!(asks(&v), Some(3));
    // What the follower would commit with a new generation: ask 1 filled.
    e.w.execute(
        "UPDATE order_state SET status = 'filled' WHERE order_id = (SELECT id FROM orders WHERE covenant_id = ?1)",
        params![cid(1)],
    )
    .unwrap();
    let (_, v) = get(&app, "/v1/tokens").await;
    assert_eq!(asks(&v), Some(3), "the same generation: the kept answer");
    e.state.generation.bump();
    let (_, v) = get(&app, "/v1/tokens").await;
    assert_eq!(asks(&v), Some(2), "a new generation reads the store again");
    // A book at another node DAA score is another read.
    let book = format!("/v1/books/{}?aggregate=false", h(TOKEN));
    let (_, v) = get(&app, &book).await;
    assert_eq!(ids(&v["asks"]), vec![h(2), h(3)]);
    e.w.execute("UPDATE orders SET active_from = 1001 WHERE covenant_id = ?1", params![cid(3)]).unwrap();
    e.state.generation.bump();
    let (_, v) = get(&app, &book).await;
    assert_eq!(ids(&v["asks"]), vec![h(2)]);
    e.state.health.update(|h| h.cursor_daa = 1001);
    let (_, v) = get(&app, &book).await;
    assert_eq!(ids(&v["asks"]), vec![h(2), h(3)], "active from DAA 1001");
}

/// A token whose registry entry says `genesis_verified: true`: its order views carry no warning.
#[tokio::test]
async fn an_order_of_a_genesis_verified_token_has_no_warning() {
    let mut e = env(|_| {});
    seed_all(&e.w);
    let tokens = (*e.state.tokens).clone().with_genesis([(Hash32([TOKEN; 32]), true)]);
    e.state.tokens = Arc::new(tokens);
    let (_, v) = get(&router(e.state.clone()), &format!("/v1/orders/{}", h(2))).await;
    assert_eq!(v["warnings"], serde_json::json!([]));
}

#[tokio::test]
async fn book_aggregated_and_per_order() {
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/books/{}", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["aggregated"], true);
    let asks = v["asks"].as_array().unwrap();
    assert_eq!(asks.len(), 2, "unlisted and filled orders are excluded");
    assert_eq!(
        (asks[0]["price"].as_str(), asks[0]["amount"].as_str(), asks[0]["orders"].as_i64(), asks[0]["scale"].as_i64()),
        (Some("250000"), Some("9000"), Some(2), Some(1000))
    );
    assert_eq!(asks[0]["amount_estimated"], false);
    assert_eq!((asks[1]["price"].as_str(), asks[1]["amount"].as_str()), (Some("300000"), Some("10000")));
    let bids = v["bids"].as_array().unwrap();
    assert_eq!(bids[0]["price"], "260000");
    assert_eq!(bids[1]["price"], "240000");
    assert_eq!(bids[0]["amount_estimated"], true);

    let (_, v) = get(&app, &format!("/v1/books/{}?aggregate=false", h(TOKEN))).await;
    assert_eq!(v["aggregated"], false);
    // Asks ascend by price, with ties by age (genesis block), then id. Bids descend.
    assert_eq!(ids(&v["asks"]), vec![h(2), h(3), h(1)]);
    assert_eq!(ids(&v["bids"]), vec![h(7), h(6)]);
    assert_eq!(v["asks"][0]["status"], "partial");
    assert_eq!(v["asks"][0]["amount_left"], "4000");
    assert_eq!((v["asks"][0]["scale"].as_i64(), v["asks"][0]["min_fill"].as_str()), (Some(1000), Some("1000")));
    assert_eq!(v["asks"][0]["confirmations"], 800);
    assert_eq!(v["asks"][0]["settled"], true);
    // Every order of the book is fillable now (an expired one is not in the book:
    // `the_kas_book_lists_only_...`).
    assert_eq!(v["asks"][0]["expired"], false);

    let (_, v) = get(&app, &format!("/v1/books/{}?aggregate=false&depth=1", h(TOKEN))).await;
    assert_eq!(ids(&v["asks"]), vec![h(2)]);
    assert_eq!(ids(&v["bids"]), vec![h(7)]);

    // An unknown token has an empty book, a malformed one is a 400.
    let (s, v) = get(&app, &format!("/v1/books/{}", h(0x55))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["asks"].as_array().unwrap().is_empty());
    let (s, v) = get(&app, "/v1/books/xyz").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "bad_request");
    let (s, _) = get(&app, &format!("/v1/books/{}?depth=0", h(TOKEN))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&app, &format!("/v1/books/{}?aggregate=maybe", h(TOKEN))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// The KAS book (`/v1/books`, aggregated and per order, and the stats' best bid and ask) lists only
/// the orders a conforming matcher may fill at the node's DAA score (`docs/spec/matcher.md` §2.2,
/// §2.3), as the pair books do: not one past its soft expiry, nor one not yet active, nor an IOC
/// past its kill time, nor a day order past its deadline. They stay in `/v1/orders`, flagged
/// `expired`, for their makers and the refund keepers.
#[tokio::test]
async fn the_kas_book_lists_only_orders_a_matcher_may_fill_now() {
    let e = env(|_| {});
    seed_all(&e.w);
    let set = |sql: &str, id: u8| {
        e.w.execute(sql, params![cid(id)]).unwrap();
    };
    // Node DAA 1000: ask 2 expires at it, ask 3 activates after it, ask 1 is an IOC whose kill time
    // passed (its UTXO at DAA 100, killed from 700), bid 7 a day order whose deadline passed.
    set("UPDATE orders SET expiry_daa = 1000 WHERE covenant_id = ?1", 2);
    set("UPDATE orders SET active_from = 1001 WHERE covenant_id = ?1", 3);
    set("UPDATE orders SET tif = 1 WHERE covenant_id = ?1", 1);
    set("UPDATE orders SET deadline = 1 WHERE covenant_id = ?1", 7);
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/books/{}", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["asks"].as_array().unwrap().is_empty(), "{v}");
    let bids = v["bids"].as_array().unwrap();
    assert_eq!(bids.len(), 1, "{v}");
    assert_eq!(bids[0]["price"], "240000");
    let (_, v) = get(&app, &format!("/v1/books/{}?aggregate=false", h(TOKEN))).await;
    assert!(ids(&v["asks"]).is_empty(), "{v}");
    assert_eq!(ids(&v["bids"]), vec![h(6)]);
    // The orders themselves stay visible, the expired one flagged.
    let (_, v) = get(&app, &format!("/v1/orders/{}", h(2))).await;
    assert_eq!((v["status"].as_str(), v["expired"].as_bool()), (Some("partial"), Some(true)));
    // One block earlier every one of them was fillable, but the IOC is a taker in flight, never a
    // resting order of the book (from its activation to its kill time too).
    e.state.health.update(|h| h.cursor_daa = 650);
    set("UPDATE orders SET active_from = 600 WHERE covenant_id = ?1", 3);
    set("UPDATE orders SET deadline = NULL WHERE covenant_id = ?1", 7);
    let (_, v) = get(&app, &format!("/v1/books/{}?aggregate=false", h(TOKEN))).await;
    assert_eq!(ids(&v["asks"]), vec![h(2), h(3)]);
    assert_eq!(ids(&v["bids"]), vec![h(7), h(6)]);
}

/// The KAS book, `/v1/depth` and the stats' touch, depth and order counts read the same RESTING
/// book, as the pair books do: each order at its quote now (an auction's current price, not its
/// limit), no IOC / FOK taker in flight, a TWAP order only once its next slice is due and for that
/// one slice (`maxFill`).
#[tokio::test]
async fn the_kas_book_depth_and_stats_read_resting_orders_at_their_current_quote() {
    use kob_protocol::state::{AnyState, AskState, BidState};
    let e = env(|_| {});
    let c = &e.w;
    let ask = |price: i64| AskState { token_cov_id: [TOKEN; 32], tip: 0, ..crate::testkit::ask(MAKER, price) };
    let bid = |price: i64| BidState { token_cov_id: [TOKEN; 32], tip: 0, ..crate::testkit::bid(0xcc, price) };
    // The node DAA is 1000. A UTXO of block n was created at DAA 100 n.
    // A plain ask at 3.00 KAS (10 whole tokens).
    seed_live(c, 0x51, &AnyState::KobAsk(ask(300_000)), 1, 10 * W);
    // A TWAP ask at 3.00, slices of 3 whole tokens every 500 DAA: its UTXO at DAA 200, the slice
    // due from 700 (now: due).
    seed_live(c, 0x52, &AnyState::KobAsk(AskState { interval: 500, max_fill: 3 * W, ..ask(300_000) }), 2, 10 * W);
    // A TWAP ask at 2.95 between its slices (UTXO at 100, next slice from 2 100): not in the book.
    seed_live(c, 0x53, &AnyState::KobAsk(AskState { interval: 2_000, max_fill: 3 * W, ..ask(295_000) }), 1, 10 * W);
    // A decaying ask from 3.20 toward 2.80, 0.03 per 100 DAA from DAA 0: at 1 000, 3.20 - 10 x 0.03
    // = 2.90.
    let decay = AskState { slope: 3_000, decay_step: 100, price_end: 280_000, ..ask(320_000) };
    seed_live(c, 0x54, &AnyState::KobAsk(decay), 1, 10 * W);
    // An IOC ask at 2.50 and a FOK ask at 2.60, both before their kill time (UTXOs at 500 and 600:
    // killed from 1 100, 1 200).
    seed_live(c, 0x55, &AnyState::KobAsk(AskState { tif: 1, ..ask(250_000) }), 5, 10 * W);
    seed_live(c, 0x56, &AnyState::KobAsk(AskState { tif: 2, ..ask(260_000) }), 6, 10 * W);
    // A plain bid at 2.00 (buying power 5 whole tokens), a rising bid from 1.80 toward 2.60, +0.03
    // per 100 DAA: 2.10 at 1 000 (2 whole tokens), and an IOC bid at 2.80 (UTXO at 700).
    seed_live(c, 0x61, &AnyState::KobBid(bid(200_000)), 1, 5 * W);
    let rise = BidState { slope: 3_000, decay_step: 100, price_end: 260_000, ..bid(180_000) };
    seed_live(c, 0x62, &AnyState::KobBid(rise), 1, 2 * W);
    seed_live(c, 0x63, &AnyState::KobBid(BidState { tif: 1, ..bid(280_000) }), 7, 5 * W);
    let app = router(e.state.clone());

    // The levels: asks 2.90 (the auction, 10 000 base units), 3.00 (the plain ask's 10 000 and the
    // TWAP slice's 3 000). Bids 2.10 (the rising bid), 2.00.
    let (s, v) = get(&app, &format!("/v1/books/{}", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let lv = |side: &str| -> Vec<(String, String, i64)> {
        v[side]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (l["price"].as_str().unwrap().to_string(), l["amount"].as_str().unwrap().to_string(), l["orders"].as_i64().unwrap())
            })
            .collect()
    };
    assert_eq!(lv("asks"), vec![("290000".into(), "10000".into(), 1), ("300000".into(), "13000".into(), 2)]);
    assert_eq!(lv("bids"), vec![("210000".into(), "2000".into(), 1), ("200000".into(), "5000".into(), 1)]);
    // Per order: the same orders, best quote first (the auction's limit 3.20 stays its `price`).
    let (_, v) = get(&app, &format!("/v1/books/{}?aggregate=false", h(TOKEN))).await;
    assert_eq!(ids(&v["asks"]), vec![h(0x54), h(0x51), h(0x52)]);
    assert_eq!((v["asks"][0]["price"].as_str(), v["asks"][0]["quote"].as_str()), (Some("320000"), Some("290000")));
    assert_eq!(ids(&v["bids"]), vec![h(0x62), h(0x61)]);
    // What a taker can fill now (finding R3T-1). The TWAP ask has 10 000 left and a slice of 3 000, as its
    // level counts; a plain order can fill all it has left.
    let row = |i: usize| (v["asks"][i]["amount_left"].as_str(), v["asks"][i]["fillable_now"].as_str());
    assert_eq!(row(2), (Some("10000"), Some("3000")), "{v}");
    assert_eq!(row(1), (Some("10000"), Some("10000")));
    assert_eq!((v["bids"][1]["amount_left"].as_str(), v["bids"][1]["fillable_now"].as_str()), (Some("5000"), Some("5000")));

    // Depth is cumulative over the same levels (2.90 x 10 = 29 KAS, then 3.00 x 13 = 39 KAS).
    let (_, v) = get(&app, &format!("/v1/depth/{}", h(TOKEN))).await;
    let asks = v["asks"].as_array().unwrap();
    assert_eq!(asks.len(), 2, "{v}");
    assert_eq!((asks[0]["price"].as_str(), asks[0]["cum_quote"].as_str()), (Some("290000"), Some("2900000")));
    assert_eq!(
        (asks[1]["amount"].as_str(), asks[1]["cum_amount"].as_str(), asks[1]["cum_quote"].as_str()),
        (Some("13000"), Some("23000"), Some("6800000"))
    );
    let bids = v["bids"].as_array().unwrap();
    assert_eq!((bids[0]["price"].as_str(), bids[1]["cum_amount"].as_str()), (Some("210000"), Some("7000")));

    // Stats: touch 2.10 / 2.90 (the IOC ask at 2.50 and bid at 2.80 would have crossed the book),
    // mid 2.50, spread 0.80 / 2.50 = 3 200 bps. The 2 % band around 2.50 (2.45 ..= 2.55) is empty.
    // 3 asks and 2 bids rest, of 6 and 3 live orders.
    let (_, v) = get(&app, &format!("/v1/stats/{}", h(TOKEN))).await;
    assert_eq!((v["best_bid"].as_str(), v["best_ask"].as_str(), v["mid"].as_str()), (Some("210000"), Some("290000"), Some("250000")));
    assert_eq!(v["spread_bps"], 3200);
    assert_eq!(
        (v["depth_2pct_quote"].as_str(), v["depth_2pct_bid_sompi"].as_str(), v["depth_2pct_ask_sompi"].as_str()),
        (Some("0"), Some("0"), Some("0"))
    );
    // The open counts are the orders of that book. The asks are the auction, the plain ask and the
    // due TWAP, and the bids are the two GTC bids. In all 6 asks and 3 bids are live.
    assert_eq!((v["open_asks"].as_i64(), v["open_bids"].as_i64()), (Some(3), Some(2)));
    // An expired ask (soft expiry at the node's DAA score) leaves the book and its count.
    e.w.execute("UPDATE orders SET expiry_daa = 1000 WHERE covenant_id = ?1", params![cid(0x51)]).unwrap();
    e.state.generation.bump();
    let (_, v) = get(&app, &format!("/v1/stats/{}", h(TOKEN))).await;
    assert_eq!((v["open_asks"].as_i64(), v["open_bids"].as_i64()), (Some(2), Some(2)));
    e.w.execute("UPDATE orders SET expiry_daa = 400000000 WHERE covenant_id = ?1", params![cid(0x51)]).unwrap();
    e.state.generation.bump();

    // 300 DAA later: the auction is at 3.20 - 13 x 0.03 = 2.81, the rising bid at 1.80 + 13 x 0.03
    // = 2.19, and the band around their mid 2.50 still empty. The IOC orders are past their kill
    // time.
    e.state.health.update(|h| h.cursor_daa = 1300);
    let (_, v) = get(&app, &format!("/v1/stats/{}", h(TOKEN))).await;
    assert_eq!((v["best_bid"].as_str(), v["best_ask"].as_str()), (Some("219000"), Some("281000")));
}

#[tokio::test]
async fn order_by_id() {
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/orders/{}", h(2))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["contract"], "KobAsk");
    assert_eq!(v["status"], "partial");
    assert_eq!(v["price"], "250000");
    assert_eq!(v["current"]["value"], "123456789012");
    assert_eq!(v["filled_amount"], "6000");
    assert_eq!(v["amount_left"], "4000");
    assert_eq!((v["initial_amount"].as_str(), v["scale"].as_i64(), v["min_fill"].as_str()), (Some("10000"), Some(1000), Some("1000")));
    // The view has base units and whole-token prices only, and no lot field.
    assert!(!v.to_string().contains("lot"), "{v}");
    assert_eq!(v["maker"], h(MAKER));
    assert_eq!(v["listed"], true);
    assert_eq!(v["children"][0], h(5));
    let (_, v) = get(&app, &format!("/v1/orders/{}", h(4))).await;
    assert_eq!(v["listed"], false);
    assert_eq!(v["unlisted_reason"], "token_not_allowlisted");
    let (_, v) = get(&app, &format!("/v1/orders/{}", h(5))).await;
    assert_eq!(v["parent"], h(2));
    assert_eq!(v["expired"], false, "closed orders are never expired");

    // docs/spec/matcher.md 1.2a: the token's genesis is not verified: every order view carries the
    // warning.
    assert_eq!(v["warnings"], serde_json::json!(["genesis_unverified"]));
    let (_, page) = get(&app, &format!("/v1/orders?token={}", h(TOKEN))).await;
    let items = page["items"].as_array().unwrap();
    assert!(!items.is_empty() && items.iter().all(|o| o["warnings"] == serde_json::json!(["genesis_unverified"])), "{page}");

    let (s, v) = get(&app, &format!("/v1/orders/{}", h(0x42))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "not_found");
    let (s, _) = get(&app, "/v1/orders/nothex").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&app, "/v1/orders/abcd").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn orders_by_maker_paging_and_filters() {
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    let base = format!("/v1/orders?maker={}", h(MAKER));
    let (s, v) = get(&app, &format!("{base}&limit=2")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ids(&v["items"]), vec![h(3), h(2)]);
    let cur = v["next_cursor"].as_str().unwrap().to_string();
    assert_eq!(cur, format!("2:{}", h(2)));
    let (_, v) = get(&app, &format!("{base}&limit=2&cursor={cur}")).await;
    assert_eq!(ids(&v["items"]), vec![h(1)]);
    assert!(v["next_cursor"].is_null());

    let (_, v) = get(&app, &format!("/v1/orders?token={}&status=active", h(TOKEN))).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 6);
    let (_, v) = get(&app, "/v1/orders?status=filled").await;
    assert_eq!(ids(&v["items"]), vec![h(5)]);
    // Every IOC / FOK / market order that returned its rest ends `killed`: the API filters it like
    // any other status.
    let (s, v) = get(&app, "/v1/orders?status=killed").await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["items"].as_array().unwrap().is_empty());
    let (s, _) = get(&app, "/v1/orders?status=bogus").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&app, "/v1/orders?cursor=garbage").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&app, "/v1/orders?maker=zz").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // Page size is capped by config.
    let (_, v) = get(&app, "/v1/orders?limit=100000").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 7);
}

#[tokio::test]
async fn page_size_cap() {
    let e = env(|c| c.max_page_size = 3);
    seed_all(&e.w);
    let app = router(e.state.clone());
    let (_, v) = get(&app, "/v1/orders?limit=100000").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 3);
    assert!(v["next_cursor"].is_string());
}

#[tokio::test]
async fn events_and_fills() {
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/orders/{}/events", h(2))).await;
    assert_eq!(s, StatusCode::OK);
    let kinds: Vec<&str> = v["items"].as_array().unwrap().iter().map(|x| x["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["create", "fill", "fill"]);
    assert_eq!(v["items"][1]["price"], "250000");
    assert_eq!(v["items"][1]["amount"], "2000");
    assert_eq!(v["items"][1]["payout"], "5000");
    assert_eq!(v["items"][1]["detail"]["k"], 1);
    let (s, _) = get(&app, &format!("/v1/orders/{}/events", h(0x42))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (_, v) = get(&app, &format!("/v1/fills?token={}", h(TOKEN))).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "creates are not fills");
    assert!(items[0]["id"].as_i64() > items[1]["id"].as_i64(), "newest first");
    assert_eq!(items[0]["confirmations"], 10);
    assert_eq!(items[0]["settled"], false);
    assert_eq!(items[2]["confirmations"], 200);
    assert_eq!(items[2]["settled"], true);
    let (_, v) = get(&app, &format!("/v1/fills?token={}&limit=2", h(TOKEN))).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    let cur = v["next_cursor"].as_str().unwrap();
    let (_, v) = get(&app, &format!("/v1/fills?before={cur}")).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    let (_, v) = get(&app, "/v1/fills?side=bid").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    assert_eq!(v["items"][0]["side"], 2);
    let (_, v) = get(&app, &format!("/v1/fills?token={}", h(0x55))).await;
    assert!(v["items"].as_array().unwrap().is_empty());
    let (s, _) = get(&app, "/v1/fills?side=3").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&app, "/v1/fills?before=x").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// `GET /v1/fills?payer=`: the fills whose transaction a key funded, by x-only key in hex or by a
/// P2PK address of the indexer's network, newest first, with `token`, `side` and the cursor. Every
/// fill item names its payer (null when not recorded). Another network's address, a script-hash
/// address and a malformed key are a 400; an unknown key is an empty page. Two keys asked within
/// one second and one data generation get their own pages.
#[tokio::test]
async fn fills_by_payer() {
    use kaspa_addresses::{Address, Prefix, Version};
    let e = env(|_| {});
    seed_all(&e.w);
    // a fill whose payer is not recorded
    seed_event(&e.w, 3, 7, 900, "fill", 1, W, 250_000);
    let (a, b) = ([0xa1u8; 32], [0xb2u8; 32]);
    for (key, blocks) in [(a, &[6i64, 8][..]), (b, &[9][..])] {
        let script = crate::indexer::activity::intern_script(&e.w, &crate::indexer::reads::payer_script(&key).unwrap()).unwrap();
        for block in blocks {
            e.w.execute("UPDATE order_events SET executor_id = ?1 WHERE kind = 'fill' AND block_seq = ?2", params![script, block])
                .unwrap();
        }
    }
    let app = router(e.state.clone());
    let ids = |v: &Value| v["items"].as_array().unwrap().iter().map(|x| x["block_seq"].as_i64().unwrap()).collect::<Vec<_>>();
    let (ha, hb) = (hex::encode(&a), hex::encode(&b));

    let (s, v) = get(&app, &format!("/v1/fills?payer={ha}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(ids(&v), [8, 6], "newest first");
    assert!(v["items"].as_array().unwrap().iter().all(|x| x["payer"] == ha && x["kind"] == "fill"));
    assert!(v["next_cursor"].is_null());
    // the same key as an address of the indexer's network; another key asked right after
    let addr = Address::new(Prefix::Testnet, Version::PubKey, &a).to_string();
    let (s, v) = get(&app, &format!("/v1/fills?payer={addr}")).await;
    assert_eq!((s, ids(&v)), (StatusCode::OK, vec![8, 6]));
    let (_, v) = get(&app, &format!("/v1/fills?payer={hb}")).await;
    assert_eq!(ids(&v), [9]);
    assert_eq!(v["items"][0]["payer"], hb);
    // pages and filters
    let (_, v) = get(&app, &format!("/v1/fills?payer={ha}&limit=1")).await;
    assert_eq!(ids(&v), [8]);
    let cur = v["next_cursor"].as_str().unwrap().to_string();
    let first_id = v["items"][0]["id"].as_i64().unwrap();
    assert_eq!(cur, format!("8:{first_id}"), "a payer cursor is <block_seq>:<id>");
    let (_, v) = get(&app, &format!("/v1/fills?payer={ha}&limit=1&before={cur}")).await;
    assert_eq!((ids(&v), v["next_cursor"].is_null()), (vec![6], true));
    let (_, v) = get(&app, &format!("/v1/fills?payer={ha}&token={}&side=ask", h(TOKEN))).await;
    assert_eq!(ids(&v), [8, 6]);
    let (_, v) = get(&app, &format!("/v1/fills?payer={ha}&side=bid")).await;
    assert_eq!(ids(&v), Vec::<i64>::new());
    let (_, v) = get(&app, &format!("/v1/fills?payer={hb}&side=bid")).await;
    assert_eq!(ids(&v), [9]);
    let (s, v) = get(&app, &format!("/v1/fills?payer={ha}&token={}", h(0x55))).await;
    assert_eq!((s, ids(&v)), (StatusCode::OK, vec![]));
    // an unknown key
    let (s, v) = get(&app, &format!("/v1/fills?payer={}", h(0xc3))).await;
    assert_eq!((s, ids(&v), v["next_cursor"].is_null()), (StatusCode::OK, vec![], true));
    // every fill item names its payer, null when not recorded; other events have none
    let (_, v) = get(&app, &format!("/v1/fills?token={}", h(TOKEN))).await;
    let payers: Vec<Value> = v["items"].as_array().unwrap().iter().map(|x| x["payer"].clone()).collect();
    assert_eq!(payers, [Value::Null, Value::from(hb.clone()), Value::from(ha.clone()), Value::from(ha.clone())]);
    let (_, v) = get(&app, &format!("/v1/orders/{}/events", h(2))).await;
    let payers: Vec<Value> = v["items"].as_array().unwrap().iter().map(|x| x["payer"].clone()).collect();
    assert_eq!(payers, [Value::Null, Value::from(ha.clone()), Value::from(ha.clone())]);
    // refused
    for bad in [
        Address::new(Prefix::Mainnet, Version::PubKey, &a).to_string(),
        Address::new(Prefix::Testnet, Version::ScriptHash, &a).to_string(),
        ha[..63].to_string(),
        "zz".repeat(32),
        String::new(),
    ] {
        let (s, v) = get(&app, &format!("/v1/fills?payer={bad}")).await;
        assert_eq!((s, &v["error"]["code"]), (StatusCode::BAD_REQUEST, &Value::from("bad_request")), "{bad}");
    }
    let (s, _) = get(&app, &format!("/v1/fills?payer={ha}&side=3")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // a payer page takes only its own cursor form, not a bare event id
    for bad in ["x", "12", "8:", ":12"] {
        let (s, _) = get(&app, &format!("/v1/fills?payer={ha}&before={bad}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
    // every event carries its order's scale, whatever power of ten the order uses
    e.w.execute("UPDATE orders SET scale = 100000 WHERE covenant_id = ?1", params![cid(6)]).unwrap();
    e.state.generation.bump();
    let (_, v) = get(&app, &format!("/v1/fills?token={}", h(TOKEN))).await;
    let scales: Vec<Option<i64>> = v["items"].as_array().unwrap().iter().map(|x| x["scale"].as_i64()).collect();
    assert_eq!(scales, [Some(1000), Some(100_000), Some(1000), Some(1000)]);
    let (_, v) = get(&app, &format!("/v1/fills?payer={hb}")).await;
    assert_eq!(v["items"][0]["scale"], 100_000);
    let (_, v) = get(&app, &format!("/v1/orders/{}/events", h(2))).await;
    assert!(v["items"].as_array().unwrap().iter().all(|x| x["scale"] == 1000), "{v}");
}

#[tokio::test]
async fn arm_events_carry_their_evidence_and_receipts_are_gone() {
    let e = env(|_| {});
    seed_all(&e.w);
    // An `arm` of order 3 by the plain ask filled at input 1 of the same transaction. The event
    // carries its evidence and no receipt.
    let detail = format!(
        r#"{{"input":0,"entry":"update","verified":true,"evidence":{{"input":1,"order":"{}","side":1,"price":"95"}}}}"#,
        h(0x44)
    );
    intern(&e.w, &cid(TOKEN)).unwrap();
    e.w.execute(
        "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, payout, closes, detail) \
         VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), 7, 900, 1700000000000, ?2, 0, 'arm', (SELECT id FROM ids WHERE h = ?3), 1, NULL, NULL, NULL, 0, ?4)",
        params![cid(3), cid(0x57), cid(TOKEN), detail],
    )
    .unwrap();
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/orders/{}/events", h(3))).await;
    assert_eq!(s, StatusCode::OK);
    let arm = v["items"].as_array().unwrap().iter().find(|x| x["kind"] == "arm").expect("the arm event");
    assert_eq!(arm["detail"]["evidence"]["order"], h(0x44));
    assert_eq!(arm["detail"]["evidence"]["input"], 1);
    assert_eq!(arm["detail"]["evidence"]["price"], "95");
    // There is no receipt endpoint.
    let (s, v) = get(&app, "/v1/receipts").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "not_found");
}

#[tokio::test]
async fn unknown_route_and_cors() {
    let e = env(|c| c.cors_allow_origin = Some("https://kob.example".into()));
    let app = router(e.state.clone());
    let (s, h_, v) = get_from(&app, "/v1/nope", "127.0.0.1", &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "not_found");
    assert_eq!(h_.get("access-control-allow-origin").unwrap(), "https://kob.example");
    let mut req = Request::builder().method("OPTIONS").uri("/v1/orders").body(Body::empty()).unwrap();
    req.extensions_mut().insert(peer("127.0.0.1"));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(resp.headers().contains_key("access-control-allow-methods"));
}

#[tokio::test]
async fn rate_limit_returns_429_with_retry_after() {
    let e = env(|c| {
        c.rate_limit.per_ip_rps = 0.01;
        c.rate_limit.per_ip_burst = 2;
    });
    let app = router(e.state.clone());
    assert_eq!(get_from(&app, "/v1/tokens", "203.0.113.5", &[]).await.0, StatusCode::OK);
    assert_eq!(get_from(&app, "/v1/tokens", "203.0.113.5", &[]).await.0, StatusCode::OK);
    let (s, hd, v) = get_from(&app, "/v1/tokens", "203.0.113.5", &[]).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "rate_limited");
    let ra: u64 = hd.get("retry-after").unwrap().to_str().unwrap().parse().unwrap();
    assert!(ra >= 1);
    // Another client is unaffected.
    assert_eq!(get_from(&app, "/v1/tokens", "203.0.113.6", &[]).await.0, StatusCode::OK);
}

#[tokio::test]
async fn rate_limit_keys_follow_trusted_proxy_headers() {
    let e = env(|c| {
        c.rate_limit.per_ip_rps = 0.01;
        c.rate_limit.per_ip_burst = 1;
        c.trusted_proxies = vec!["10.0.0.0/8".into()];
    });
    let app = router(e.state.clone());
    let via_proxy = |xff: &'static str| {
        let app = app.clone();
        async move { get_from(&app, "/v1/tokens", "10.1.1.1", &[("x-forwarded-for", xff)]).await.0 }
    };
    assert_eq!(via_proxy("9.9.9.9").await, StatusCode::OK);
    // Same client again: limited, even with a spoofed extra left-most entry.
    assert_eq!(via_proxy("9.9.9.9").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(via_proxy("1.2.3.4, 9.9.9.9").await, StatusCode::TOO_MANY_REQUESTS);
    // A different real client behind the same proxy has its own bucket.
    assert_eq!(via_proxy("8.8.8.8").await, StatusCode::OK);
    // An untrusted peer cannot pick its bucket with the header.
    assert_eq!(get_from(&app, "/v1/tokens", "203.0.113.1", &[("x-forwarded-for", "5.5.5.5")]).await.0, StatusCode::OK);
    assert_eq!(get_from(&app, "/v1/tokens", "203.0.113.1", &[("x-forwarded-for", "6.6.6.6")]).await.0, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn global_limit_applies_across_clients() {
    let e = env(|c| {
        c.rate_limit.global_rps = 0.01;
        c.rate_limit.global_burst = 2;
    });
    let app = router(e.state.clone());
    assert_eq!(get_from(&app, "/v1/tokens", "1.1.1.1", &[]).await.0, StatusCode::OK);
    assert_eq!(get_from(&app, "/v1/tokens", "2.2.2.2", &[]).await.0, StatusCode::OK);
    assert_eq!(get_from(&app, "/v1/tokens", "3.3.3.3", &[]).await.0, StatusCode::TOO_MANY_REQUESTS);
}

#[test]
fn invalid_trusted_proxy_config_is_reported() {
    let e = env(|c| c.trusted_proxies = vec!["not-an-ip".into()]);
    assert!(e.state.validate().is_err());
    let ok = env(|c| c.trusted_proxies = vec!["10.0.0.0/8".into(), "::1".into()]);
    assert!(ok.state.validate().is_ok());
}

async fn next_json<S>(rx: &mut S) -> Value
where
    S: futures_util::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), rx.next()).await.expect("timeout").expect("closed").expect("ws error");
        if let tokio_tungstenite::tungstenite::Message::Text(t) = m {
            return serde_json::from_str(t.as_str()).unwrap();
        }
    }
}

/// With one named CORS origin, a WebSocket from another site's page is refused; one without
/// `Origin` (a script) or from the app is served.
#[tokio::test]
async fn a_websocket_from_another_sites_page_is_refused() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let e = env(|c| c.cors_allow_origin = Some("https://kob.example".into()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve_listener(listener, e.state.clone(), async move {
        let _ = stop_rx.await;
    }));
    let with_origin = |o: Option<&str>| {
        let mut r = format!("ws://{addr}/v1/ws").into_client_request().unwrap();
        if let Some(o) = o {
            r.headers_mut().insert("origin", o.parse().unwrap());
        }
        r
    };
    assert!(tokio_tungstenite::connect_async(with_origin(Some("https://evil.example"))).await.is_err());
    for o in [None, Some("https://kob.example")] {
        let (mut ws, _) = tokio_tungstenite::connect_async(with_origin(o)).await.unwrap();
        ws.close(None).await.unwrap();
    }
    let _ = stop_tx.send(());
    let _ = server.await;
}

#[tokio::test]
async fn websocket_end_to_end() {
    use tokio_tungstenite::tungstenite::Message as M;
    let e = env(|c| {
        c.max_ws_per_ip = 1;
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let events = e.state.events.clone();
    let server = tokio::spawn(serve_listener(listener, e.state.clone(), async move {
        let _ = stop_rx.await;
    }));

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws")).await.unwrap();
    let book = format!("book:{}", h(TOKEN));
    ws.send(M::text(format!(r#"{{"op":"subscribe","channels":["fills","{book}","reorg"]}}"#))).await.unwrap();
    let ack = next_json(&mut ws).await;
    assert_eq!(ack["type"], "subscribed");
    assert_eq!(ack["data"]["channels"].as_array().unwrap().len(), 3);

    // A second connection from the same address exceeds max_ws_per_ip.
    let second = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws")).await;
    assert!(second.is_err(), "per-IP WebSocket limit must reject the upgrade");

    let fill = FillNotice {
        order: Hash32([1; 32]),
        token: Some(Hash32([TOKEN; 32])),
        side: 1,
        price: Some(250_000),
        amount: 2 * W,
        payout: None,
        txid: Hash32([2; 32]),
        block: Hash32([3; 32]),
        daa: 995,
    };
    events
        .send(Arc::new(IndexEvent {
            cursor_hash: Some(Hash32([3; 32])),
            cursor_daa: 995,
            reverted_blocks: 1,
            added_blocks: 2,
            orders: vec![],
            tokens: vec![Hash32([TOKEN; 32])],
            fills: vec![fill],
        }))
        .unwrap();
    let mut seen = Vec::new();
    for _ in 0..3 {
        let f = next_json(&mut ws).await;
        seen.push(f["type"].as_str().unwrap().to_string());
        if f["type"] == "fill" {
            // The quantities of a fill are decimal strings, as in REST.
            assert_eq!(f["data"]["amount"], "2000");
            assert_eq!(f["data"]["price"], "250000");
            assert!(f["data"]["payout"].is_null());
            assert_eq!(f["channel"], "fills");
        }
    }
    seen.sort();
    assert_eq!(seen, vec!["book", "fill", "reorg"]);

    ws.send(M::text(r#"{"op":"ping"}"#)).await.unwrap();
    assert_eq!(next_json(&mut ws).await["type"], "pong");

    // Graceful shutdown closes the socket.
    let _ = stop_tx.send(());
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(M::Close(_))) => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok());
    tokio::time::timeout(Duration::from_secs(5), server).await.expect("server stops").unwrap().unwrap();
}

// `GET /v1/token-utxos`.

fn seed_holding(c: &Connection, n: u8, token: u8, owner: &[u8], family: i64, amount: i64, block: i64, spent: bool) {
    use kob_protocol::state::{Kcc20State, KronState, TokenState};
    let (program, state) = if family == 2 {
        ("KronToken2433", TokenState::Kron(KronState::addr(amount, owner.try_into().unwrap())))
    } else {
        ("KCC20Ref_8x8", TokenState::Kcc20(Kcc20State::p2pk(amount, owner.try_into().unwrap(), [0xee; 32])))
    };
    let kind = if family == 2 { 3 } else { 0 };
    intern(c, &cid(token)).unwrap();
    intern(c, owner).unwrap();
    crate::testkit::named_holdings_writable(c);
    c.execute(
        "INSERT INTO token_holdings_named (txid, idx, token_id, program, family, owner_id, owner_kind, amount, value, state, role, created_block, created_daa, spent_block, spent_txid) \
         VALUES (?1, ?2, (SELECT id FROM ids WHERE h = ?3), ?4, ?5, (SELECT id FROM ids WHERE h = ?6), ?7, ?8, 1000000000, ?9, 'owned', ?10, ?11, ?12, ?13)",
        params![
            cid(n),
            n as i64 % 3,
            cid(token),
            program,
            family,
            owner,
            kind,
            amount,
            state.encode(),
            block,
            block * 100,
            spent.then_some(block + 1),
            spent.then(|| cid(n + 100))
        ],
    )
    .unwrap();
}

#[tokio::test]
async fn token_utxos_by_owner_token_pagination_and_errors() {
    use kaspa_addresses::{Address, Prefix, Version};
    let e = env(|_| {});
    let key = [0x42u8; 32];
    seed_holding(&e.w, 1, TOKEN, &key, 1, 500, 1, false);
    seed_holding(&e.w, 2, TOKEN, &key, 1, 700, 2, true);
    seed_holding(&e.w, 3, 0x12, &key, 2, 900, 3, false);
    seed_holding(&e.w, 4, TOKEN, &[0x43u8; 32], 1, 100, 4, false);
    let app = router(e.state.clone());
    let owner = hex::encode(&key);

    // By owner: unspent only by default, both families.
    let (s, v) = get(&app, &format!("/v1/token-utxos?owner={owner}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(v["next_cursor"].is_null());
    let kcc = &items[0];
    assert_eq!(kcc["family"], "kcc20");
    assert_eq!(kcc["token"], h(TOKEN));
    assert_eq!(kcc["owner"], owner);
    assert_eq!(kcc["owner_kind"], 0);
    assert_eq!(kcc["amount"], "500");
    assert_eq!(kcc["value"], "1000000000");
    assert_eq!(kcc["role"], "owned");
    assert_eq!(kcc["program"], "KCC20Ref_8x8");
    assert_eq!(kcc["spent"], false);
    assert_eq!(kcc["created_daa"], 100);
    assert_eq!(kcc["confirmations"], 900);
    assert_eq!(kcc["settled"], true);
    assert_eq!(kcc["index"], 1);
    // The state is the kob-wasm token state JSON.
    assert_eq!(kcc["state"]["owner_scheme"], 0);
    assert_eq!(kcc["state"]["amount"], "500");
    assert_eq!(kcc["state"]["owner"], owner);
    assert_eq!(kcc["state_hex"].as_str().unwrap().len(), 224);
    assert_eq!(kcc["template_hash"].as_str().unwrap().len(), 64);
    let kron = &items[1];
    assert_eq!(kron["family"], "kron");
    assert_eq!(kron["state"]["id_type"], 3);
    assert_eq!(kron["state"]["is_minter"], 0);
    assert_eq!(kron["state_hex"].as_str().unwrap().len(), 92);

    // Include spent.
    let (_, v) = get(&app, &format!("/v1/token-utxos?owner={owner}&spent=true")).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let spent = items.iter().find(|i| i["spent"] == true).unwrap();
    assert_eq!(spent["spent_txid"], h(102));

    // By token, by owner + token.
    let (_, v) = get(&app, &format!("/v1/token-utxos?token={}", h(TOKEN))).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    let (_, v) = get(&app, &format!("/v1/token-utxos?token={}&owner={owner}", h(0x12))).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    let (_, v) = get(&app, &format!("/v1/token-utxos?token={}", h(0x77))).await;
    assert!(v["items"].as_array().unwrap().is_empty());

    // A Kaspa P2PK address names the same owner.
    let addr = Address::new(Prefix::Testnet, Version::PubKey, &key).to_string();
    let (s, v) = get(&app, &format!("/v1/token-utxos?owner={addr}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"].as_array().unwrap().len(), 2);

    // Pagination: oldest first, with a keyset cursor.
    let (_, p1) = get(&app, &format!("/v1/token-utxos?owner={owner}&spent=true&limit=2")).await;
    assert_eq!(p1["items"].as_array().unwrap().len(), 2);
    let cur = p1["next_cursor"].as_str().expect("more pages").to_string();
    let (_, p2) = get(&app, &format!("/v1/token-utxos?owner={owner}&spent=true&limit=2&cursor={cur}")).await;
    assert_eq!(p2["items"].as_array().unwrap().len(), 1);
    assert!(p2["next_cursor"].is_null());
    let mut all: Vec<_> =
        p1["items"].as_array().unwrap().iter().chain(p2["items"].as_array().unwrap()).map(|i| i["amount"].clone()).collect();
    all.sort_by_key(|a| a.as_str().unwrap().parse::<i64>().unwrap());
    assert_eq!(all, ["500", "700", "900"]);

    // Errors.
    for uri in [
        "/v1/token-utxos".to_string(),
        "/v1/token-utxos?limit=5".to_string(),
        "/v1/token-utxos?owner=xyz".to_string(),
        format!("/v1/token-utxos?owner={}", &owner[..62]),
        format!("/v1/token-utxos?token={}", &owner[..62]),
        format!("/v1/token-utxos?owner={owner}&spent=maybe"),
        format!("/v1/token-utxos?owner={owner}&limit=0"),
        format!("/v1/token-utxos?owner={owner}&cursor=garbage"),
        // A script-hash address is not a key owner.
        format!("/v1/token-utxos?owner={}", Address::new(Prefix::Testnet, Version::ScriptHash, &key)),
    ] {
        let (s, v) = get(&app, &uri).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{uri}: {v}");
        assert!(v["error"]["message"].is_string(), "{uri}");
    }
}

#[tokio::test]
async fn aggregated_levels_are_per_price_and_scale_ordered_by_price_per_base_unit() {
    let e = env(|_| {});
    // Most orders quote one whole token (scale 1 000). Some quote 10 whole tokens (scale 10 000).
    // The same price per base unit is a 10 times larger `price` there.
    let rescale = |id: u8, scale: i64| {
        e.w.execute("UPDATE orders SET scale = ?1 WHERE covenant_id = ?2", params![scale, cid(id)]).unwrap();
    };
    seed_order(&e.w, 21, 1, 250_000, 1, "open", Some(5 * W), Some(5 * W), true, MAKER); // scale 1 000: 250 per base unit
    seed_order(&e.w, 22, 1, 2_500_000, 2, "open", Some(4 * W), Some(4 * W), true, MAKER); // scale 10 000: 250 per base unit
    rescale(22, 10_000);
    seed_order(&e.w, 23, 1, 2_400_000, 3, "open", Some(3 * W), Some(3 * W), true, MAKER); // scale 10 000: 240 per base unit
    rescale(23, 10_000);
    seed_order(&e.w, 24, 1, 251_000, 4, "open", Some(2 * W), Some(2 * W), true, MAKER); // 251 per base unit
    seed_order(&e.w, 25, 1, 250_000, 5, "open", Some(6 * W), Some(6 * W), true, MAKER); // joins order 21's level
    seed_order(&e.w, 26, 2, 2_450_000, 1, "open", None, Some(3 * W), true, 0xcc); // bid, scale 10 000: 245 per base unit
    rescale(26, 10_000);
    seed_order(&e.w, 27, 2, 246_000, 2, "open", None, Some(3 * W), true, 0xcc); // bid, scale 1 000: 246 per base unit
    let app = router(e.state.clone());
    let level = |l: &Value| {
        (
            l["price"].as_str().unwrap().to_string(),
            l["scale"].as_i64().unwrap(),
            l["amount"].as_str().unwrap().to_string(),
            l["orders"].as_i64().unwrap(),
        )
    };
    let lv = |p: &str, s: i64, a: &str, n: i64| (p.to_string(), s, a.to_string(), n);

    let (s, v) = get(&app, &format!("/v1/books/{}", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK);
    let asks: Vec<_> = v["asks"].as_array().unwrap().iter().map(level).collect();
    // Ascending by price per base unit. Equal prices per base unit are two rows (one per scale),
    // the smaller raw price first. The raw price order (250000, 251000, 2400000, 2500000) would
    // have put the cheapest level in the middle.
    assert_eq!(
        asks,
        [
            lv("2400000", 10_000, "3000", 1),
            lv("250000", 1000, "11000", 2),
            lv("2500000", 10_000, "4000", 1),
            lv("251000", 1000, "2000", 1),
        ]
    );
    let bids: Vec<_> = v["bids"].as_array().unwrap().iter().map(level).collect();
    assert_eq!(bids, [lv("246000", 1000, "3000", 1), lv("2450000", 10_000, "3000", 1)]);

    // Depth cuts on the price per base unit.
    let (_, v) = get(&app, &format!("/v1/books/{}?depth=2", h(TOKEN))).await;
    let asks: Vec<_> = v["asks"].as_array().unwrap().iter().map(level).collect();
    assert_eq!(asks.iter().map(|l| l.0.as_str()).collect::<Vec<_>>(), ["2400000", "250000"]);
    let (_, v) = get(&app, &format!("/v1/books/{}?depth=1", h(TOKEN))).await;
    assert_eq!(v["bids"].as_array().unwrap().len(), 1);
    assert_eq!(v["bids"][0]["price"], "246000");
    // The per-order book follows the same order.
    let (_, v) = get(&app, &format!("/v1/books/{}?aggregate=false", h(TOKEN))).await;
    assert_eq!(ids(&v["asks"]), vec![h(23), h(21), h(22), h(25), h(24)]);
    assert_eq!(ids(&v["bids"]), vec![h(27), h(26)]);
}

/// Amounts sum in 128 bits: two listed asks whose remaining amounts sum past an `i64` at one level
/// are one level, never an error.
#[tokio::test]
async fn aggregated_amounts_never_overflow() {
    let e = env(|_| {});
    seed_order(&e.w, 31, 1, 1, 1, "open", Some(i64::MAX), Some(i64::MAX), true, MAKER);
    seed_order(&e.w, 32, 1, 1, 2, "open", Some(i64::MAX), Some(i64::MAX), true, MAKER);
    let (s, v) = get(&router(e.state.clone()), &format!("/v1/books/{}", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["asks"][0]["amount"], (2 * i64::MAX as i128).to_string());
    assert_eq!(v["asks"][0]["orders"], 2);
}

/// `t` moved by whole days to the first time a minute or more after the wall clock: a fixture's
/// newest trade then ends its 24 h window itself (the window ends at the newer of the newest event
/// and the wall clock), and every residue of `t` under a day (its candle buckets) is kept.
fn ahead(t: i64) -> i64 {
    const DAY: i64 = 86_400_000;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64 + 60_000;
    t + ((now - t).max(0) + DAY - 1) / DAY * DAY
}

fn seed_fill(c: &Connection, cov: u8, tx: u8, ts: i64, side: i64, amount: i64, price: i64) {
    intern(c, &cid(TOKEN)).unwrap();
    c.execute(
        "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, payout, closes, detail) \
         VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), 9, 990, ?2, ?3, 0, 'fill', (SELECT id FROM ids WHERE h = ?4), ?5, ?6, ?7, NULL, 0, NULL)",
        params![cid(cov), ts, cid(tx), cid(TOKEN), side, amount, price],
    )
    .unwrap();
}

#[tokio::test]
async fn market_data_trades_candles_stats_depth() {
    let e = env(|_| {});
    let c = &e.w;
    seed_order(c, 1, 1, 300_000, 1, "open", Some(10 * W), Some(10 * W), true, MAKER);
    seed_order(c, 2, 1, 250_000, 2, "partial", Some(10 * W), Some(4 * W), true, MAKER);
    seed_order(c, 3, 1, 250_000, 3, "open", Some(5 * W), Some(5 * W), true, MAKER);
    seed_order(c, 6, 2, 240_000, 1, "open", None, Some(3 * W), true, 0xcc);
    seed_order(c, 7, 2, 260_000, 2, "open", None, Some(7 * W), true, 0xcc);
    let t0 = ahead(1_700_000_000_000);
    // A: ask 2 (genesis DAA 200) and bid 7 (200) cross, 2 whole tokens: a tie goes to the asks
    // (resting), a buy at the ask's 250 000.
    seed_fill(c, 2, 0xa1, t0, 1, 2 * W, 250_000);
    seed_fill(c, 7, 0xa1, t0, 2, 2 * W, 260_000);
    // B: a wallet sells directly into bid 6: one-sided, the seller aggressed at the bid's 240 000.
    seed_fill(c, 6, 0xb1, t0 + 90_000, 2, W, 240_000);
    // C: ask 1 (100) is older than bid 7 (200): a buy at 300 000.
    seed_fill(c, 1, 0xc1, t0 + 400_000, 1, W, 300_000);
    seed_fill(c, 7, 0xc1, t0 + 400_000, 2, W, 260_000);
    let app = router(e.state.clone());

    // Trades come newest first, with the price per basis. The standard scale of the token is 3
    // decimals, so 1 000 base units are one whole token.
    let (s, v) = get(&app, &format!("/v1/trades/{}", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["price_basis"], "1000");
    assert_eq!(v["decimals"], 3);
    let items = v["items"].as_array().unwrap();
    let got: Vec<(&str, &str, &str, i64)> = items
        .iter()
        .map(|t| {
            (t["price"].as_str().unwrap(), t["amount"].as_str().unwrap(), t["side"].as_str().unwrap(), t["fills"].as_i64().unwrap())
        })
        .collect();
    assert_eq!(got, vec![("300000", "1000", "buy", 2), ("240000", "1000", "sell", 1), ("250000", "2000", "buy", 2)]);
    assert_eq!(items[2]["quote"], "500000");
    assert_eq!(items[0]["txid"], h(0xc1));
    assert!(v["next_cursor"].is_null());
    let (_, p1) = get(&app, &format!("/v1/trades/{}?limit=1", h(TOKEN))).await;
    assert_eq!(p1["items"].as_array().unwrap().len(), 1);
    let cur = p1["next_cursor"].as_str().unwrap().to_string();
    let (_, p2) = get(&app, &format!("/v1/trades/{}?limit=1&before={cur}", h(TOKEN))).await;
    assert_eq!(p2["items"][0]["price"], "240000");

    // Candles: the 5m buckets hold A + B, then C. There are three 1m buckets. Empty buckets are
    // omitted.
    let (s, v) = get(&app, &format!("/v1/candles/{}?interval=5m", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK);
    let cs = v["items"].as_array().unwrap();
    assert_eq!(cs.len(), 2);
    assert_eq!(cs[0]["t"].as_i64(), Some(t0.div_euclid(300_000) * 300_000));
    assert_eq!(
        (cs[0]["o"].as_str(), cs[0]["h"].as_str(), cs[0]["l"].as_str(), cs[0]["c"].as_str()),
        (Some("250000"), Some("250000"), Some("240000"), Some("240000"))
    );
    assert_eq!(
        (cs[0]["volume"].as_str(), cs[0]["quote_volume"].as_str(), cs[0]["trades"].as_i64()),
        (Some("3000"), Some("740000"), Some(2))
    );
    assert_eq!(cs[1]["c"], "300000");
    let (_, v) = get(&app, &format!("/v1/candles/{}?interval=1m", h(TOKEN))).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 3);
    let (_, v) = get(&app, &format!("/v1/candles/{}?interval=1m&from={}&to={}", h(TOKEN), t0 + 60_000, t0 + 120_000)).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    let (_, v) = get(&app, &format!("/v1/candles/{}?interval=1m&limit=1", h(TOKEN))).await;
    assert_eq!(v["items"][0]["c"], "300000");
    let (s, _) = get(&app, &format!("/v1/candles/{}?interval=2m", h(TOKEN))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&app, &format!("/v1/candles/{}?interval=1m&from=10&to=5", h(TOKEN))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Stats: the 24 h window ends at the newest event, which is later than the wall clock here.
    let (s, v) = get(&app, &format!("/v1/stats/{}", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (v["last"].as_str(), v["last_side"].as_str(), v["last_ts"].as_i64()),
        (Some("300000"), Some("buy"), Some(t0 + 400_000))
    );
    assert_eq!(
        (v["open_24h"].as_str(), v["high_24h"].as_str(), v["low_24h"].as_str()),
        (Some("250000"), Some("300000"), Some("240000"))
    );
    assert_eq!(v["change_24h_bps"], 2000);
    assert_eq!((v["volume_24h"].as_str(), v["trades_24h"].as_i64()), (Some("4000"), Some(3)));
    // This fixture's book is crossed (bid 260 above ask 250): the spread is negative.
    assert_eq!((v["best_bid"].as_str(), v["best_ask"].as_str(), v["mid"].as_str()), (Some("260000"), Some("250000"), Some("255000")));
    assert_eq!(v["spread_bps"], -392);
    assert_eq!((v["open_asks"].as_i64(), v["open_bids"].as_i64()), (Some(3), Some(2)));
    // Depth within 2 % of the mid (255 000: 249 900 .. 260 100): the 250 000 ask level (9 000 base
    // units = 2 250 000 sompi) and the 260 000 bid level (7 000 = 1 820 000). The 300 000 ask and
    // the 240 000 bid are outside.
    assert_eq!(v["depth_2pct_quote"], "4070000");
    // Its two sides (additive): the bid level 1 820 000, the ask level 2 250 000.
    assert_eq!((v["depth_2pct_bid_sompi"].as_str(), v["depth_2pct_ask_sompi"].as_str()), (Some("1820000"), Some("2250000")));

    // Depth: levels per basis, best first, cumulative.
    let (s, v) = get(&app, &format!("/v1/depth/{}", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK);
    let asks = v["asks"].as_array().unwrap();
    assert_eq!(
        (asks[0]["price"].as_str(), asks[0]["amount"].as_str(), asks[0]["orders"].as_i64()),
        (Some("250000"), Some("9000"), Some(2))
    );
    assert_eq!((asks[1]["cum_amount"].as_str(), asks[1]["cum_quote"].as_str()), (Some("19000"), Some("5250000")));
    let bids = v["bids"].as_array().unwrap();
    assert_eq!((bids[0]["price"].as_str(), bids[0]["estimated"].as_bool()), (Some("260000"), Some(true)));
    assert_eq!(bids[1]["cum_amount"], "10000");
    let (_, v) = get(&app, &format!("/v1/depth/{}?levels=1", h(TOKEN))).await;
    assert_eq!(v["asks"].as_array().unwrap().len(), 1);

    // An unknown token: empty, never an error.
    let (s, v) = get(&app, &format!("/v1/stats/{}", h(0x55))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["last"].is_null() && v["best_bid"].is_null() && v["depth_2pct_quote"].is_null());
    assert_eq!((v["depth_2pct_bid_sompi"].as_str(), v["depth_2pct_ask_sompi"].as_str()), (Some("0"), Some("0")));
    assert_eq!(v["trades_24h"], 0);
    let (_, v) = get(&app, &format!("/v1/candles/{}", h(0x55))).await;
    assert!(v["items"].as_array().unwrap().is_empty());
}

/// `change_24h_bps` is measured against the price 24 h ago: the last trade at or before the
/// window's start (`open_24h`), the window's first trade only when there was no earlier one
/// (`market_data_trades_candles_stats_depth`). High, low, volume and count stay the window's.
#[tokio::test]
async fn the_24h_change_is_measured_against_the_price_24_hours_ago() {
    let e = env(|_| {});
    let c = &e.w;
    seed_order(c, 6, 2, 240_000, 1, "open", None, Some(3 * W), true, 0xcc);
    let t = ahead(1_700_000_000_000);
    const HOUR: i64 = 3_600_000;
    // One-sided trades into bid 6 (each at its fill's price): 1.80 thirty hours before the newest,
    // 2.00 twenty-five hours before (the price 24 h ago), then 2.60 and 2.50 inside the window.
    seed_fill(c, 6, 0xd1, t - 30 * HOUR, 2, W, 180_000);
    seed_fill(c, 6, 0xd2, t - 25 * HOUR, 2, W, 200_000);
    seed_fill(c, 6, 0xd3, t - HOUR, 2, W, 260_000);
    seed_fill(c, 6, 0xd4, t, 2, 2 * W, 250_000);
    let app = router(e.state.clone());
    let (_, v) = get(&app, &format!("/v1/stats/{}", h(TOKEN))).await;
    // The change is (2.50 - 2.00) / 2.00 = +25 %. It is not measured against the first trade of
    // the window, 2.60, which would give -3.84 %.
    assert_eq!(
        (v["open_24h"].as_str(), v["high_24h"].as_str(), v["low_24h"].as_str(), v["last"].as_str()),
        (Some("200000"), Some("260000"), Some("250000"), Some("250000"))
    );
    assert_eq!(v["change_24h_bps"], 2500);
    assert_eq!((v["volume_24h"].as_str(), v["trades_24h"].as_i64()), (Some("3000"), Some(2)));
    // A trade exactly 24 h before the window's end is both the reference and the window's first
    // trade: (2.50 - 2.10) / 2.10 = 1 904.76 bps, truncated.
    seed_fill(c, 6, 0xd5, t - 24 * HOUR, 2, W, 210_000);
    e.state.generation.bump();
    let (_, v) = get(&app, &format!("/v1/stats/{}", h(TOKEN))).await;
    assert_eq!((v["open_24h"].as_str(), v["low_24h"].as_str(), v["trades_24h"].as_i64()), (Some("210000"), Some("210000"), Some(3)));
    assert_eq!(v["change_24h_bps"], 1904);
}

/// The 24 h window ends at the newer of the newest event and the wall clock: a market (and a pair)
/// that stopped trading ages out of its 24 h figures instead of showing its last day forever. The
/// last price stays.
#[tokio::test]
async fn a_quiet_market_ages_out_of_the_24h_figures() {
    let e = env(|_| {});
    let c = &e.w;
    seed_order(c, 6, 2, 240_000, 1, "open", None, Some(3 * W), true, 0xcc);
    seed_pair(c);
    // The store's newest events, long before the wall clock: 2.00 two hours before the last trade
    // at 2.50, and a pair fill.
    let p = 1_700_000_000_000i64;
    const HOUR: i64 = 3_600_000;
    seed_fill(c, 6, 0xd1, p - 2 * HOUR, 2, W, 200_000);
    seed_fill(c, 6, 0xd2, p, 2, W, 250_000);
    seed_pair_fill(c, 0x31, 0xd3, p, 1, W, 2 * W, 2000, "route");
    let app = router(e.state.clone());
    let (_, v) = get(&app, &format!("/v1/stats/{}", h(TOKEN))).await;
    assert_eq!((v["last"].as_str(), v["last_ts"].as_i64()), (Some("250000"), Some(p)));
    assert!(v["open_24h"].is_null() && v["high_24h"].is_null() && v["low_24h"].is_null() && v["change_24h_bps"].is_null(), "{v}");
    assert_eq!((v["volume_24h"].as_str(), v["quote_volume_24h"].as_str(), v["trades_24h"].as_i64()), (Some("0"), Some("0"), Some(0)));
    assert!(v["ts"].as_i64().unwrap() > p + 365 * 24 * HOUR, "the window ends at the wall clock: {v}");
    let (_, v) = get(&app, &format!("/v1/pairs/{}/{}/fills", h(BASE), h(QUOTE))).await;
    assert_eq!(v["volume_24h"], serde_json::json!({"amount_a": "0", "amount_b": "0", "fills": 0, "window_truncated": false}));
    assert_eq!(v["items"].as_array().unwrap().len(), 1, "the fill itself stays listed");

    // The same store read at chosen clocks (unix seconds).
    let at = |clock: Option<i64>| {
        let ctx = crate::indexer::reads::ReadCtx {
            node_daa: Some(1000),
            settle_depth_daa: 100,
            now_unix: clock.map(|ms| (ms / 1000) as u64),
        };
        crate::indexer::market::stats(c, &ctx, &Hash32([TOKEN; 32]), Some(3)).unwrap()
    };
    // No clock: the window ends at the newest event and holds both trades, the first one its open
    // (no earlier trade): +25 %.
    let s = at(None);
    assert_eq!((s.ts, s.open_24h.as_deref(), s.trades_24h, s.change_24h_bps), (Some(p), Some("200000"), 2, Some(2500)));
    // 23 h after the last trade, the window (p - 1 h .. p + 23 h) holds the 2.50 only. The price
    // 24 h ago is the 2.00 before it.
    let s = at(Some(p + 23 * HOUR));
    assert_eq!(
        (s.ts, s.open_24h.as_deref(), s.high_24h.as_deref(), s.low_24h.as_deref()),
        (Some(p + 23 * HOUR), Some("200000"), Some("250000"), Some("250000"))
    );
    assert_eq!((s.trades_24h, s.volume_24h.as_str(), s.change_24h_bps), (1, "1000", Some(2500)));
    // 30 h after: nothing left in the window.
    let s = at(Some(p + 30 * HOUR));
    assert_eq!((s.trades_24h, s.open_24h, s.change_24h_bps, s.last.as_deref()), (0, None, None, Some("250000")));
    // A clock behind the newest event never cuts it short.
    assert_eq!(at(Some(p - 5 * HOUR)).ts, Some(p));
}

/// The raw answer of `uri`: status, headers and the body bytes as they came (not decoded).
async fn raw(app: &Router, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut().insert(peer("127.0.0.1"));
    let (parts, body) = app.clone().oneshot(req).await.unwrap().into_parts();
    (parts.status, parts.headers, body.collect().await.unwrap().to_bytes().to_vec())
}

/// A JSON read is gzip for a client that accepts it and plain for one that does not. Small bodies,
/// the Prometheus text and an `Accept-Encoding` without gzip are plain.
#[tokio::test]
async fn json_answers_are_gzip_only_for_a_client_that_accepts_it() {
    use std::io::Read;
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    let (s, h0, plain) = raw(&app, "/v1/orders", &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h0.get("content-encoding").is_none(), "no Accept-Encoding: the JSON as it is");
    let want: Value = serde_json::from_slice(&plain).expect("plain JSON");
    assert!(plain.len() > 1_000, "the fixture is big enough to compress: {} B", plain.len());

    let (s, hz, packed) = raw(&app, "/v1/orders", &[("accept-encoding", "gzip")]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(hz.get("content-encoding").and_then(|v| v.to_str().ok()), Some("gzip"));
    assert_eq!(hz.get("content-type").and_then(|v| v.to_str().ok()), Some("application/json"));
    assert!(
        hz.get("vary").and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding")),
        "{hz:?}"
    );
    assert!(packed.len() * 2 < plain.len(), "{} B gzip of {} B", packed.len(), plain.len());
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(&packed[..]).read_to_end(&mut out).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), want, "the same document");

    // A cached read (the response cache keeps the plain body) and a browser's list of encodings
    // (the activity totals: a market's stats outgrew the threshold with the two depth sides).
    let (_, hc, small) = raw(&app, "/v1/stats", &[("accept-encoding", "br, gzip, deflate")]).await;
    assert!(hc.get("content-encoding").is_none(), "a body below the threshold is sent as it is: {} B", small.len());
    let (_, hb, _) = raw(&app, "/v1/orders", &[("accept-encoding", "br")]).await;
    assert!(hb.get("content-encoding").is_none(), "only gzip is offered");
    let (_, hi, _) = raw(&app, "/v1/orders", &[("accept-encoding", "identity")]).await;
    assert!(hi.get("content-encoding").is_none());

    // The Prometheus text is not compressed, nor is a tiny answer.
    let (s, hm, _) = raw(&app, "/v1/metrics", &[("accept-encoding", "gzip")]).await;
    assert_eq!(s, StatusCode::OK);
    assert!(hm.get("content-encoding").is_none());
    let (_, hr, _) = raw(&app, "/v1/health/ready", &[("accept-encoding", "gzip")]).await;
    assert!(hr.get("content-encoding").is_none());
}

/// The `Cache-Control` each class of route sends through the whole router (the policy table itself
/// is tested in `edge_cache`).
#[tokio::test]
async fn cache_control_by_route_class() {
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    let cc = |h: &HeaderMap| h.get("cache-control").and_then(|v| v.to_str().ok()).map(str::to_string);
    let t0 = 1_700_000_000_000i64;
    for (uri, want) in [
        (format!("/v1/books/{}", h(TOKEN)), "public, max-age=1, s-maxage=1"),
        ("/v1/orders".to_string(), "public, max-age=1, s-maxage=1"),
        (format!("/v1/orders?maker={}", h(MAKER)), "public, max-age=1, s-maxage=1"),
        ("/v1/fills".to_string(), "public, max-age=1, s-maxage=1"),
        (format!("/v1/trades/{}", h(TOKEN)), "public, max-age=1, s-maxage=1"),
        ("/v1/tokens".to_string(), "public, max-age=5, s-maxage=5, stale-while-revalidate=5"),
        ("/v1/pairs".to_string(), "public, max-age=5, s-maxage=5, stale-while-revalidate=5"),
        ("/v1/stats".to_string(), "public, max-age=10, s-maxage=10, stale-while-revalidate=10"),
        (format!("/v1/stats/{}", h(TOKEN)), "public, max-age=2, s-maxage=2"),
        (format!("/v1/candles/{}?interval=1h", h(TOKEN)), "public, max-age=3, s-maxage=3"),
        (format!("/v1/candles/{}?interval=1h&to={}", h(TOKEN), t0), "public, max-age=3600, s-maxage=3600"),
        ("/v1/health".to_string(), "no-store"),
        ("/v1/health/ready".to_string(), "no-store"),
        ("/v1/metrics".to_string(), "no-store"),
        (format!("/v1/books/{}?_nc=123", h(TOKEN)), "no-store"),
        // An error is never kept: a bad token, an unknown route, a bad range.
        ("/v1/books/zz".to_string(), "no-store"),
        ("/v1/nothing".to_string(), "no-store"),
        (format!("/v1/candles/{}?interval=2m", h(TOKEN)), "no-store"),
    ] {
        let (_, hd, _) = get_from(&app, &uri, "127.0.0.1", &[]).await;
        assert_eq!(cc(&hd).as_deref(), Some(want), "{uri}");
    }
    // A compressed answer carries it too, and the bypass parameter changes nothing else.
    let (_, hz, _) = raw(&app, "/v1/orders", &[("accept-encoding", "gzip")]).await;
    assert_eq!(cc(&hz).as_deref(), Some("public, max-age=1, s-maxage=1"));
    let (s, _, v) = get_from(&app, &format!("/v1/books/{}?_nc=9", h(TOKEN)), "127.0.0.1", &[]).await;
    let (s0, _, v0) = get_from(&app, &format!("/v1/books/{}", h(TOKEN)), "127.0.0.1", &[]).await;
    assert_eq!((s, v), (s0, v0), "the server ignores the bypass parameter");
    // A POST is never kept.
    let mut req = Request::builder().method("POST").uri("/v1/orders").body(Body::empty()).unwrap();
    req.extensions_mut().insert(peer("127.0.0.1"));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(cc(resp.headers()).as_deref(), Some("no-store"));
}

/// `GET /v1/stats?since=`: the activity totals over a range of the store, all time without `since`.
#[tokio::test]
async fn activity_totals_over_a_range() {
    let e = env(|_| {});
    let c = &e.w;
    // Blocks 1 and 2 are old, 3 and 4 recent: makers MAKER (orders 1, 3), 0xbb (order 2), 0xcc
    // (order 4).
    seed_order(c, 1, 1, 300_000, 1, "open", Some(10 * W), Some(10 * W), true, MAKER);
    seed_order(c, 2, 1, 250_000, 2, "partial", Some(10 * W), Some(4 * W), true, 0xbb);
    seed_order(c, 3, 1, 250_000, 3, "open", Some(5 * W), Some(5 * W), true, MAKER);
    seed_order(c, 4, 2, 240_000, 4, "open", None, Some(3 * W), true, 0xcc);
    // Tips: orders 1 and 3 pay 2 000 sompi per whole token, order 2 pays 500, order 4 none.
    c.execute("UPDATE orders SET tip = 2000 WHERE covenant_id IN (?1, ?2)", params![cid(1), cid(3)]).unwrap();
    c.execute("UPDATE orders SET tip = 500 WHERE covenant_id = ?1", params![cid(2)]).unwrap();
    let t0 = 1_700_000_000_000i64;
    // The scripts that funded the fills: A the old one (block 2), B the one of block 3. Block 4's
    // is not recorded.
    let a = crate::indexer::activity::intern_script(c, &[0, 0, 0x20, 0xa1, 0xac]).unwrap();
    let b = crate::indexer::activity::intern_script(c, &[0, 0, 0x20, 0xb1, 0xac]).unwrap();
    assert_eq!(crate::indexer::activity::intern_script(c, &[0, 0, 0x20, 0xa1, 0xac]).unwrap(), a, "once per script");
    for (cov, block, ts, kind, amount, tip, executor) in [
        (1u8, 1i64, t0 - 10 * 86_400_000, "create", 0, 0, None),
        (2, 2, t0 - 9 * 86_400_000, "create", 0, 0, None),
        (3, 3, t0 - 60_000, "create", 0, 0, None),
        (4, 4, t0, "create", 0, 0, None),
        (2, 2, t0 - 9 * 86_400_000, "fill", 2 * W, 500, Some(a)),
        (1, 3, t0 - 30_000, "fill", W, 2000, Some(b)),
        (3, 4, t0, "fill", 3 * W / 2, 2000, None),
    ] {
        let fee = (kind == "fill").then(|| crate::indexer::activity::fill_fee(Some(amount), Some(tip), Some(W)).unwrap());
        c.execute(
            "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, closes, fee, executor_id)              VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), ?2, ?3, ?4, ?5, 0, ?6, (SELECT id FROM ids WHERE h = ?7), 1, ?8, 250000, 0, ?9, ?10)",
            params![cid(cov), block, block * 100, ts, cid(block as u8 + 60), kind, cid(TOKEN), amount, fee, executor],
        )
        .unwrap();
    }
    // The transactions of the executors: income and network fee, either unknown (NULL).
    for (block, ts, income, fee) in [
        (2i64, t0 - 9 * 86_400_000, Some(50_000i64), Some(2_000i64)),
        (3, t0 - 30_000, Some(900_000), Some(3_000)),
        (4, t0, None, Some(1_000)),
        (4, t0, Some(-10_000), None),
    ] {
        c.execute(
            "INSERT INTO executor_txs (block_seq, daa, ts, txid, income, miner_fee) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![block, block * 100, ts, cid(block as u8 + 60), income, fee],
        )
        .unwrap();
    }
    // Live order UTXOs: two unspent (1 000 000 each) and one spent.
    c.execute("INSERT INTO order_utxos (txid, idx, order_id, value, spk, created_block, created_daa, spent_block) VALUES (?1, 0, (SELECT id FROM orders WHERE covenant_id = ?2), 7, x'00', 1, 100, 1)", params![cid(0x90), cid(1)]).unwrap();
    for (n, cov) in [(0x91u8, 1u8), (0x92, 4)] {
        c.execute("INSERT INTO order_utxos (txid, idx, order_id, value, spk, created_block, created_daa) VALUES (?1, 0, (SELECT id FROM orders WHERE covenant_id = ?2), 1000000, x'00', 1, 100)", params![cid(n), cid(cov)]).unwrap();
    }
    let app = router(e.state.clone());

    // All time: 4 orders, 3 makers. Fees 2 whole x 500 + 1 whole x 2000 + 1.5 whole x 2000 = 6 000.
    // Locked 2 000 000.
    let (s, v) = get(&app, "/v1/stats").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["since"].is_null());
    assert_eq!((v["orders"].as_i64(), v["traders"].as_i64(), v["fills"].as_i64()), (Some(4), Some(3), Some(3)));
    assert_eq!((v["fees_paid"].as_str(), v["kas_locked"].as_str()), (Some("6000"), Some("2000000")));
    assert_eq!(v["executors"].as_i64(), Some(2), "A and B; the fill without a recorded script is not counted");
    assert_eq!(v["ts"].as_i64(), Some(t0));
    // Income 50 000 + 900 000 - 10 000 over 3 transactions (1 unknown), fees 2 000 + 3 000 + 1 000
    // over 3 (1 unknown), net where both are known: 48 000 + 897 000.
    let earned = |v: &serde_json::Value| {
        (
            v["executor_income"].as_str().map(str::to_string),
            v["executor_income_txs"].as_i64(),
            v["executor_income_unknown_txs"].as_i64(),
            v["miner_fees"].as_str().map(str::to_string),
            v["miner_fee_txs"].as_i64(),
            v["miner_fee_unknown_txs"].as_i64(),
            v["executor_net"].as_str().map(str::to_string),
            v["executor_net_txs"].as_i64(),
        )
    };
    let want = |a: &str, b, c, d: &str, f, g, h: &str, i| {
        (Some(a.to_string()), Some(b), Some(c), Some(d.to_string()), Some(f), Some(g), Some(h.to_string()), Some(i))
    };
    assert_eq!(earned(&v), want("940000", 3, 1, "6000", 3, 1, "945000", 2));
    assert_eq!(v["tips_paid"], v["fees_paid"], "the tip sum, under its old name too");

    // The last day: orders 3 and 4 (makers MAKER and 0xcc), the fills of blocks 3 and 4 (1 whole
    // and 1.5 whole at 2 000).
    let (s, v) = get(&app, &format!("/v1/stats?since={}", t0 - 86_400_000 + 17)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["since"].as_i64(), Some((t0 - 86_400_000 + 17) / 60_000 * 60_000), "rounded down to the minute");
    assert_eq!((v["orders"].as_i64(), v["traders"].as_i64(), v["fills"].as_i64()), (Some(2), Some(2), Some(2)));
    assert_eq!(v["fees_paid"], "5000");
    assert_eq!(v["executors"].as_i64(), Some(1), "B");
    assert_eq!(earned(&v), want("890000", 2, 1, "4000", 2, 1, "897000", 1));
    // From a minute inside an hour: the minutes up to the hour and the hours after it, every bucket
    // once.
    let (_, v) = get(&app, &format!("/v1/stats?since={}", t0 - 30_000)).await;
    assert_eq!((v["fills"].as_i64(), v["fees_paid"].as_str()), (Some(2), Some("5000")));
    let (_, v) = get(&app, &format!("/v1/stats?since={}", t0 - 10_000)).await;
    assert_eq!((v["fills"].as_i64(), v["fees_paid"].as_str(), v["orders"].as_i64()), (Some(1), Some("3000"), Some(1)));
    assert_eq!(v["kas_locked"], "2000000", "locked is the state now, whatever the range");

    // A range with nothing in it.
    let (_, v) = get(&app, &format!("/v1/stats?since={}", t0 + 3_600_000)).await;
    assert_eq!((v["orders"].as_i64(), v["traders"].as_i64(), v["fees_paid"].as_str()), (Some(0), Some(0), Some("0")));
    assert_eq!((v["fills"].as_i64(), v["executors"].as_i64()), (Some(0), Some(0)));

    // The aggregates follow a delete as a revert does it: the fills and orders of block 4 go, and
    // the totals are those of blocks 1 to 3.
    c.execute_batch(
        "DELETE FROM order_events WHERE block_seq = 4; DELETE FROM orders WHERE genesis_block = 4; DELETE FROM executor_txs WHERE block_seq = 4;",
    )
    .unwrap();
    e.state.generation.bump();
    let (_, v) = get(&app, "/v1/stats").await;
    assert_eq!((v["orders"].as_i64(), v["traders"].as_i64(), v["fills"].as_i64()), (Some(3), Some(2), Some(2)));
    assert_eq!((v["fees_paid"].as_str(), v["executors"].as_i64()), (Some("3000"), Some(2)));
    assert_eq!(earned(&v), want("950000", 2, 0, "5000", 2, 0, "945000", 2));
    // The lean pruning deletes old rows under the `pruning` key: nothing is taken back (block 2 is
    // gone from the store, not from the totals).
    let all = v.clone();
    c.execute_batch(
        "INSERT INTO meta (k, v) VALUES ('pruning', '1'); DELETE FROM order_events WHERE block_seq = 2; \
         DELETE FROM executor_txs WHERE block_seq = 2; DELETE FROM orders WHERE genesis_block = 2; DELETE FROM meta WHERE k = 'pruning';",
    )
    .unwrap();
    e.state.generation.bump();
    let (_, v) = get(&app, "/v1/stats").await;
    for k in [
        "orders",
        "traders",
        "fills",
        "executors",
        "fees_paid",
        "executor_income",
        "miner_fees",
        "executor_net",
        "executor_income_txs",
    ] {
        assert_eq!(v[k], all[k], "{k}");
    }
    // A revert of block 3 still takes back what it added. What was pruned stays (the fill, the
    // maker and the executor of block 2).
    c.execute_batch(
        "DELETE FROM order_events WHERE block_seq = 3; DELETE FROM orders WHERE genesis_block = 3; DELETE FROM executor_txs WHERE block_seq = 3;",
    )
    .unwrap();
    e.state.generation.bump();
    let (_, v) = get(&app, "/v1/stats").await;
    assert_eq!((v["orders"].as_i64(), v["traders"].as_i64(), v["fills"].as_i64()), (Some(2), Some(2), Some(1)));
    assert_eq!((v["fees_paid"].as_str(), v["executors"].as_i64()), (Some("1000"), Some(1)));
    assert_eq!(earned(&v), want("50000", 1, 0, "2000", 1, 0, "48000", 1));
    let left: i64 = c.query_row("SELECT COUNT(*) FROM activity WHERE t >= ?1", [t0 - 3_600_000], |r| r.get(0)).unwrap();
    assert_eq!(left, 0, "an emptied bucket is no row");

    let (s, _) = get(&app, "/v1/stats?since=-5").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&app, "/v1/stats?since=yesterday").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// An empty store answers zeros, never an error.
#[tokio::test]
async fn activity_totals_of_an_empty_store() {
    let e = env(|_| {});
    let (s, v) = get(&router(e.state.clone()), "/v1/stats").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["orders"].as_i64(), v["traders"].as_i64(), v["fees_paid"].as_str(), v["kas_locked"].as_str()),
        (Some(0), Some(0), Some("0"), Some("0"))
    );
    assert_eq!((v["fills"].as_i64(), v["executors"].as_i64()), (Some(0), Some(0)));
    assert!(v["ts"].is_null());
}

// Pair books (pair orders).

/// A live, listed order with a real state (the pair book decodes it): its current UTXO,
/// `order_state` (`remaining` base units) and exact custodies (a pair order: one per custody of its
/// state, each of its own token).
fn seed_live(c: &Connection, id: u8, state: &kob_protocol::state::AnyState, block: i64, remaining: i64) {
    let t = state.template_id();
    let terms = crate::model::terms_of(state);
    let in_book = crate::model::in_book(t);
    let bytes = state.encode();
    let quote = state.pair_tokens().map(|p| p.b.cov_id.to_vec());
    c.execute(
        "INSERT INTO orders (covenant_id, contract, template_id, family, side, maker_id, token_id, scale, min_fill, price, tip, tif, \
         expiry_daa, active_from, in_book, initial_amount, genesis_state, genesis_block, genesis_daa, listed, quote_id, ext_id) \
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, ?13, ?14, ?15, ?16, ?17, 1, ?18, ?19)",
        params![
            cid(id),
            t.name(),
            intern(c, &kob_protocol::artifacts::pinned_hash(t)).unwrap(),
            crate::model::side_of(state) as i64,
            intern(c, &cid(MAKER)).unwrap(),
            intern(c, &state.token_cov_id()).unwrap(),
            terms.scale,
            terms.min_fill,
            if in_book { terms.price } else { None },
            terms.tip,
            terms.tif,
            terms.expiry_daa,
            in_book as i64,
            state.amount_left(),
            bytes,
            block,
            block * 100,
            quote.map(|q| intern(c, &q).unwrap()),
            // the KCC-20 extension its custody carries, as the indexer records it
            state.custody_ext(state.token_cov_id()).map(|e| intern(c, &e).unwrap()),
        ],
    )
    .unwrap();
    c.execute(
        "INSERT INTO order_utxos (txid, idx, order_id, value, spk, state, created_block, created_daa) VALUES (?1, 0, (SELECT id FROM orders WHERE covenant_id = ?2), 5000000000, x'00', ?3, ?4, ?5)",
        params![cid(id + 100), cid(id), bytes, block, block * 100],
    )
    .unwrap();
    c.execute(
        "INSERT INTO order_state (order_id, status, filled_amount, remaining_amount, amount_exact, cur_txid, cur_idx, cur_value, state_known, last_block, last_daa) \
         VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), 'open', 0, ?2, 1, ?3, 0, 5000000000, 1, ?4, ?5)",
        params![cid(id), remaining, cid(id + 100), block, block * 100],
    )
    .unwrap();
    let custodies: Vec<([u8; 32], i64)> = if state.is_pair() {
        state.custodies()
    } else {
        state.custody_amount().filter(|a| *a > 0).map(|a| (state.token_cov_id(), a)).into_iter().collect()
    };
    for (k, (token, amount)) in custodies.into_iter().enumerate() {
        intern(c, &token).unwrap();
        c.execute(
            "INSERT INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa) \
             VALUES (?1, ?2, (SELECT id FROM ids WHERE h = ?3), (SELECT id FROM orders WHERE covenant_id = ?4), ?5, 100000000, 'custody', ?6, ?7)",
            params![cid(id + 100), k as i64 + 1, token.to_vec(), cid(id), amount, block, block * 100],
        )
        .unwrap();
    }
}

/// A `KobPair` of `amount` base units of A = `base` (scale 1 000) at `price` base units of B =
/// `quote` per whole A: an ASK (custody: the amount of A) or a BID (custody: the B escrow of four
/// fills).
fn pair_of(base: u8, quote: u8, ask: bool, price: i64, amount: i64) -> kob_protocol::state::AnyState {
    use crate::testkit::{rtip, tok_fields, T3};
    use kob_protocol::state::{PairState, SIDE_ASK, SIDE_BID};
    let (th, p, s) = tok_fields(T3);
    let (sc, tc) = if ask { (base, quote) } else { (quote, base) };
    let mut x = PairState {
        maker: [MAKER; 32],
        side: if ask { SIDE_ASK } else { SIDE_BID },
        s_cov_id: [sc; 32],
        s_tpl_hash: th,
        s_pre: p,
        s_suf: s,
        s_family: 1,
        s_scale: 1000,
        t_cov_id: [tc; 32],
        t_tpl_hash: th,
        t_pre: p,
        t_suf: s,
        t_family: 1,
        t_ext: [0xee; 32],
        t_scale: 1000,
        min_fill: 1000,
        price,
        tip: 0,
        tif: 0,
        active_from: 0,
        expiry_daa: 400_000_000,
        refund_tip: rtip(T3),
        delivery_carrier: 200_000_000,
        interval: 0,
        max_fill: 0,
        slope: 0,
        price_end: 0,
        decay_step: 0,
        amount_left: amount,
        custody: amount,
        s_ext: [0xee; 32],
        mode: 0,
        recv_threshold: 0,
        topup_tip: 0,
        bought: 0,
    };
    if !ask {
        x.custody = x.bid_escrow(amount, 4).unwrap();
    }
    kob_protocol::state::AnyState::KobPair(x)
}

const BASE: u8 = 0x21;
const QUOTE: u8 = 0x22;

fn seed_pair(c: &Connection) {
    use kob_protocol::state::{AnyState, AskState, BidState};
    // Direct: an ask of base at 2 quote per base (5 whole tokens), a bid of base at 0.6 quote per
    // base (5 whole tokens), and an ask of the OTHER orientation (quote/base): it is in the
    // quote/base book only.
    seed_live(c, 0x31, &pair_of(BASE, QUOTE, true, 2000, 5 * W), 1, 5 * W);
    seed_live(c, 0x32, &pair_of(BASE, QUOTE, false, 600, 5 * W), 2, 5 * W);
    seed_live(c, 0x33, &pair_of(QUOTE, BASE, true, 500, 4 * W), 2, 4 * W);
    // The KAS route: a bid of base (260 100 000 sompi all-in per whole token of 1 000 base units,
    // buying power 3 whole tokens) and an ask of quote (129 900 000 per whole token after its tip,
    // 10 whole tokens).
    let b = BidState { token_cov_id: [BASE; 32], ..crate::testkit::bid(1, 260_000_000) };
    seed_live(c, 0x41, &AnyState::KobBid(b), 3, 3 * W);
    let a = AskState { token_cov_id: [QUOTE; 32], ..crate::testkit::ask(2, 130_000_000) };
    seed_live(c, 0x42, &AnyState::KobAsk(a), 4, 10 * W);
}

#[tokio::test]
async fn pair_book_direct_and_route_levels() {
    let e = env(|_| {});
    seed_pair(&e.w);
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/pairs/{}/{}/book?depth=10", h(BASE), h(QUOTE))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["base"].as_str(), v["quote"].as_str(), v["daa_score"].as_u64()),
        (Some(h(BASE).as_str()), Some(h(QUOTE).as_str()), Some(1000))
    );
    assert_eq!(
        v["asks"],
        serde_json::json!([{"source": "direct", "price_num": "2", "price_den": "1", "amount": "5000", "orders": 1}])
    );
    // Bids, best first: the route (sell base to the KAS bid, buy quote from the KAS ask: 260.1 /
    // 129.9 = 867 / 433), bounded by the bid's 3 000 base units. Then the pair BID (600 quote base
    // units per whole base = 3 / 5).
    assert_eq!(
        v["bids"],
        serde_json::json!([
            {"source": "route", "price_num": "867", "price_den": "433", "amount": "3000", "orders": 2},
            {"source": "direct", "price_num": "3", "price_den": "5", "amount": "5000", "orders": 1}
        ])
    );
    let (_, v) = get(&app, &format!("/v1/pairs/{}/{}/book?depth=1", h(BASE), h(QUOTE))).await;
    assert_eq!(v["bids"].as_array().unwrap().len(), 1);
    // The other orientation is its own book: the quote/base pair ask (0.5 base per quote), never
    // the base/quote orders inverted.
    let (_, v) = get(&app, &format!("/v1/pairs/{}/{}/book", h(QUOTE), h(BASE))).await;
    let direct: Vec<&Value> = v["asks"].as_array().unwrap().iter().filter(|l| l["source"] == "direct").collect();
    assert_eq!(direct.len(), 1);
    assert_eq!((direct[0]["price_num"].as_str(), direct[0]["price_den"].as_str()), (Some("1"), Some("2")));
    assert!(v["bids"].as_array().unwrap().iter().all(|l| l["source"] != "direct"));
    // Errors.
    let (s, _) = get(&app, &format!("/v1/pairs/{}/{}/book", h(BASE), h(BASE))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = get(&app, &format!("/v1/pairs/zz/{}/book", h(QUOTE))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // An unknown pair is empty, never an error.
    let (s, v) = get(&app, &format!("/v1/pairs/{}/{}/book", h(0x55), h(0x56))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["asks"].as_array().unwrap().is_empty() && v["bids"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn pairs_list_and_pair_orders_in_the_order_views() {
    let e = env(|_| {});
    seed_pair(&e.w);
    // A pair order whose custody is not exact (no live custody row) is no liquidity: neither listed
    // nor in the book.
    seed_live(&e.w, 0x34, &pair_of(BASE, QUOTE, true, 1900, 2 * W), 5, 2 * W);
    e.w.execute("DELETE FROM token_utxos WHERE order_id = (SELECT id FROM orders WHERE covenant_id = ?1)", [cid(0x34)]).unwrap();
    let app = router(e.state.clone());
    let row = |base: u8, quote: u8, asks: i64, bids: i64| {
        serde_json::json!({"base": h(base), "quote": h(quote), "direct_asks": asks, "direct_bids": bids, "entry_asks": 0, "entry_bids": 0,
                           "conditionals": 0})
    };
    let want = serde_json::json!([row(BASE, QUOTE, 1, 1), row(QUOTE, BASE, 1, 0)]);
    let (s, v) = get(&app, "/v1/pairs").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, want, "one entry per oriented pair (base = the orders' A)");
    assert_eq!(get(&app, &format!("/v1/pairs?token={}", h(QUOTE))).await.1, want);
    assert_eq!(get(&app, &format!("/v1/pairs?token={}", h(0x55))).await.1, serde_json::json!([]));
    assert_eq!(get(&app, "/v1/pairs?token=zz").await.0, StatusCode::BAD_REQUEST);
    let (_, v) = get(&app, &format!("/v1/pairs/{}/{}/book", h(BASE), h(QUOTE))).await;
    assert!(v["asks"].as_array().unwrap().iter().all(|l| l["price_num"] != "19"), "the order without custody is not quoted");
    // The KAS book of base does not hold the pair order. The order view shows its pair, side, price
    // and custody.
    let (_, v) = get(&app, &format!("/v1/books/{}?aggregate=false", h(BASE))).await;
    assert!(!v.to_string().contains(&h(0x31)));
    let (s, v) = get(&app, &format!("/v1/orders/{}", h(0x31))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((v["contract"].as_str(), v["in_book"].as_bool(), v["side"].as_i64()), (Some("KobPair"), Some(false), Some(1)));
    assert!(v["price"].is_null() && v["quote"].is_null(), "a pair order has no KAS price");
    let x = &v["pair"];
    assert_eq!((x["base"].as_str(), x["quote"].as_str()), (Some(h(BASE).as_str()), Some(h(QUOTE).as_str())));
    assert_eq!((x["side"].as_str(), x["price"].as_str(), x["base_scale"].as_i64()), (Some("ask"), Some("2000"), Some(1000)));
    assert_eq!((x["price_num"].as_str(), x["price_den"].as_str(), x["amount_left"].as_str()), (Some("2"), Some("1"), Some("5000")));
    assert_eq!(
        (x["quote_now"].as_str(), x["base_family"].as_str(), x["quote_family"].as_str()),
        (Some("2000"), Some("kcc20"), Some("kcc20"))
    );
    let cs = x["custodies"].as_array().unwrap();
    assert_eq!(cs.len(), 1);
    assert_eq!(
        (cs[0]["token"].as_str(), cs[0]["role"].as_str(), cs[0]["expected_amount"].as_str()),
        (Some(h(BASE).as_str()), Some("base"), Some("5000"))
    );
    assert_eq!(cs[0]["ok"], true);
    assert_eq!(cs[0]["utxo"]["amount"], "5000");
    assert!(v["custody"]["ok"].as_bool().unwrap());
    // A pair BID holds a B escrow: its custody is of the quote token.
    let (_, v) = get(&app, &format!("/v1/orders/{}", h(0x32))).await;
    assert_eq!((v["side"].as_i64(), v["pair"]["side"].as_str()), (Some(2), Some("bid")));
    let cs = v["pair"]["custodies"].as_array().unwrap();
    assert_eq!(
        (cs[0]["token"].as_str(), cs[0]["role"].as_str(), cs[0]["ok"].as_bool()),
        (Some(h(QUOTE).as_str()), Some("quote"), Some(true))
    );
    assert!(v["custody"]["ok"].as_bool().unwrap());
    let (_, v) = get(&app, &format!("/v1/orders/{}", h(0x34))).await;
    assert_eq!(v["custody"]["ok"], false);
    // Listed under either of its tokens.
    let (_, v) = get(&app, &format!("/v1/orders?token={}", h(QUOTE))).await;
    let got = ids(&v["items"]);
    assert!(got.contains(&h(0x31)) && got.contains(&h(0x32)) && got.contains(&h(0x33)) && got.contains(&h(0x42)));
    assert!(!got.contains(&h(0x41)), "the bid of base is not an order of quote");
}

/// A KAS fill event of `token` (no pair fields): a trade of the token.
#[allow(clippy::too_many_arguments)]
fn seed_kas_fill(c: &Connection, cov: u8, token: u8, tx: u8, ts: i64, side: i64, amount: i64, price: Option<i64>) {
    intern(c, &cid(token)).unwrap();
    c.execute(
        "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, payout, closes, detail) \
         VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), 9, 990, ?2, ?3, 0, 'fill', (SELECT id FROM ids WHERE h = ?4), ?5, ?6, ?7, NULL, 0, NULL)",
        params![cid(cov), ts, cid(tx), cid(token), side, amount, price],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn seed_pair_fill(c: &Connection, cov: u8, tx: u8, ts: i64, side: i64, amount_a: i64, amount_b: i64, price: i64, counterparty: &str) {
    c.execute(
        "INSERT INTO pair_fills (block_seq, daa, ts, txid, tx_pos, order_id, contract, base_id, quote_id, side, amount_a, \
         amount_b, price, a_scale, tip_kas, counterparty) VALUES (9, 990, ?1, ?2, 0, (SELECT id FROM orders WHERE covenant_id = ?3), 'KobPair', \
         (SELECT id FROM ids WHERE h = ?4), (SELECT id FROM ids WHERE h = ?5), ?6, ?7, ?8, ?9, 1000, 0, ?10)",
        params![ts, cid(tx), cid(cov), cid(BASE), cid(QUOTE), side, amount_a, amount_b, price, counterparty],
    )
    .unwrap();
    // The writer's commit recomputes the pair volume of the fills it wrote.
    crate::indexer::pair_volume::refresh(c).unwrap();
}

#[tokio::test]
async fn pair_candles_come_from_the_two_kas_series_and_pair_fills_are_volume_only() {
    let e = env(|_| {});
    seed_pair(&e.w);
    let t0 = ahead(1_700_000_100_000);
    // Bucket 1 (5 m): base trades at 2.60 and 2.80 KAS, quote at 1.30. Bucket 2: base at 2.70 only
    // (quote carries 1.30 forward).
    seed_kas_fill(&e.w, 0x41, BASE, 0x61, t0, 2, W, Some(260_000_000));
    seed_kas_fill(&e.w, 0x41, BASE, 0x62, t0 + 1_000, 2, W, Some(280_000_000));
    seed_kas_fill(&e.w, 0x42, QUOTE, 0x63, t0 + 2_000, 1, W, Some(130_000_000));
    seed_kas_fill(&e.w, 0x41, BASE, 0x64, t0 + 300_000, 2, W, Some(270_000_000));
    // A pair fill (a netting fill of the pair orders): its event has no price and is never a KAS
    // trade.
    seed_kas_fill(&e.w, 0x31, BASE, 0x65, t0 + 3_000, 1, 2 * W, None);
    seed_pair_fill(&e.w, 0x31, 0x65, t0 + 3_000, 1, 2 * W, 4 * W, 2000, "netting");
    seed_pair_fill(&e.w, 0x32, 0x65, t0 + 3_000, 2, 2 * W, 4 * W, 2000, "netting");
    seed_pair_fill(&e.w, 0x31, 0x66, t0 + 301_000, 1, W, 2 * W, 2000, "route");
    let app = router(e.state.clone());

    // The KAS series of base: two trades in bucket 1, one in bucket 2 (the pair fill is not one).
    let (_, v) = get(&app, &format!("/v1/candles/{}?interval=5m", h(BASE))).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{v}");
    assert_eq!(items[0]["trades"], 2);
    let (_, v) = get(&app, &format!("/v1/trades/{}", h(BASE))).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 3, "pair fills never make KAS trades");
    let (_, v) = get(&app, &format!("/v1/stats/{}", h(BASE))).await;
    assert_eq!(v["last"], "270000000", "the last price is the last KAS trade, not the later pair fill");

    let (s, v) = get(&app, &format!("/v1/pairs/{}/{}/candles?interval=5m", h(BASE), h(QUOTE))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["price_source"].as_str(), v["price_basis"].as_str(), v["quote_price_basis"].as_str()),
        (Some("kas_books"), Some("1000"), Some("1000"))
    );
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{v}");
    let rate = |c: &Value, k: &str| {
        (
            c[k]["value"].as_str().unwrap().to_string(),
            c[k]["num"].as_str().unwrap().to_string(),
            c[k]["den"].as_str().unwrap().to_string(),
        )
    };
    // Open 2.60 / 1.30 = 2 000 quote base units per 1 000 base units. High 2.80 / 1.30 (the bound)
    // = 28 000 / 13, floored.
    assert_eq!(rate(&items[0], "o"), ("2000".into(), "2000".into(), "1".into()));
    assert_eq!(rate(&items[0], "h"), ("2153".into(), "28000".into(), "13".into()));
    assert_eq!(rate(&items[0], "l"), ("2000".into(), "2000".into(), "1".into()));
    assert_eq!(rate(&items[0], "c"), ("2153".into(), "28000".into(), "13".into()));
    assert_eq!((items[0]["a_traded"].as_bool(), items[0]["b_traded"].as_bool()), (Some(true), Some(true)));
    assert_eq!(
        (items[0]["pair_volume_a"].as_str(), items[0]["pair_volume_b"].as_str(), items[0]["pair_fills"].as_u64()),
        (Some("2000"), Some("4000"), Some(1))
    );
    // Bucket 2: quote did not trade, its last close carries forward: 2.70 / 1.30 = 27 000 / 13.
    assert_eq!(rate(&items[1], "o"), ("2076".into(), "27000".into(), "13".into()));
    assert_eq!((items[1]["a_traded"].as_bool(), items[1]["b_traded"].as_bool()), (Some(true), Some(false)));
    assert_eq!(items[1]["pair_fills"], 1);
    // Errors and an unknown pair.
    assert_eq!(get(&app, &format!("/v1/pairs/{}/{}/candles?interval=7m", h(BASE), h(QUOTE))).await.0, StatusCode::BAD_REQUEST);
    // a token the store does not know is a 404 at once, before any read (finding R7C2b-1)
    let (s, v) = get(&app, &format!("/v1/pairs/{}/{}/candles", h(0x55), h(0x56))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));

    // Pair fills come newest first, with their counterparty and no price source. The 24 h pair
    // volume follows.
    let (s, v) = get(&app, &format!("/v1/pairs/{}/{}/fills", h(BASE), h(QUOTE))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!((items[0]["counterparty"].as_str(), items[0]["price_source"].as_str()), (Some("route"), Some("none")));
    assert_eq!((items[1]["counterparty"].as_str(), items[1]["side"].as_str()), (Some("netting"), Some("bid")));
    assert_eq!(
        (items[2]["price"].as_str(), items[2]["price_num"].as_str(), items[2]["price_den"].as_str()),
        (Some("2000"), Some("2"), Some("1"))
    );
    assert_eq!((items[2]["amount_a"].as_str(), items[2]["amount_b"].as_str()), (Some("2000"), Some("4000")));
    // The netting fill (both its orders record it) counts once: 2 000 + the route fill's 1 000 of A
    // in 2 transactions.
    assert_eq!(v["volume_24h"], serde_json::json!({"amount_a": "3000", "amount_b": "6000", "fills": 2, "window_truncated": false}));
    let (_, v) = get(&app, &format!("/v1/pairs/{}/{}/fills?limit=1", h(BASE), h(QUOTE))).await;
    let cursor = v["next_cursor"].as_str().unwrap().to_string();
    let (_, v) = get(&app, &format!("/v1/pairs/{}/{}/fills?limit=5&before={cursor}", h(BASE), h(QUOTE))).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    assert!(v["next_cursor"].is_null());
    // The other orientation has no fills.
    let (_, v) = get(&app, &format!("/v1/pairs/{}/{}/fills", h(QUOTE), h(BASE))).await;
    assert!(v["items"].as_array().unwrap().is_empty());
}

/// `GET /v1/tokens/{covenant_id}/declaration`: the KCC-23 launch proof the indexer holds (as the
/// write path stores it), 404 in the API's error shape when it holds none, 400 for a malformed id.
/// `GET /v1/tokens` flags the tokens that have one.
#[tokio::test]
async fn token_declarations_are_served_as_launch_proofs() {
    use crate::indexer::kcc23::{apply, proof_tx, DeclSection};
    use crate::testkit::{kcc23_genesis, kcc23_prep, kcc23_txid, kcc23_wire, KCC23_EXAMPLE};
    let mut e = env(|_| {});
    seed_all(&e.w);
    let prep = kcc23_prep(1, kob_protocol::kcc23::encode(KCC23_EXAMPLE).unwrap());
    let (gen, cov) = kcc23_genesis(&prep, 0, 1);
    let ptx = |t| proof_tx(&kcc23_wire(t, false)).unwrap();
    apply(&e.w, 9, 990, &kcc23_txid(&prep), &DeclSection { tx: ptx(&prep), preparation: true, binds: vec![], refs: vec![] }).unwrap();
    let declared = apply(
        &e.w,
        9,
        990,
        &kcc23_txid(&gen),
        &DeclSection { tx: ptx(&gen), preparation: false, binds: vec![ptx(&prep)], refs: vec![] },
    );
    assert_eq!(declared.unwrap(), vec![cov]);
    let mut entries = e.state.tokens.list().into_iter().cloned().collect::<Vec<_>>();
    entries.push(TokenEntry { ticker: "EXT".into(), covenant_id: cov, decimals: Some(8), ..entries[0].clone() });
    e.state.tokens = Arc::new(TokenAllowlist::from_entries(entries));
    let app = router(e.state.clone());

    let (s, headers, v) = get_from(&app, &format!("/v1/tokens/{cov}/declaration"), "127.0.0.1", &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get("content-type").unwrap(), "application/json");
    let proof = kob_protocol::kcc23::LaunchProof::of(&prep, &gen, kaspa_consensus_core::Hash::from_bytes(cov.0));
    assert_eq!(v, serde_json::to_value(&proof).unwrap());
    assert_eq!(v["format"], "kob-kcc23-proof/1");
    // What a client does with it.
    let back: kob_protocol::kcc23::LaunchProof = serde_json::from_value(v).unwrap();
    assert_eq!(back.verify().unwrap().token.symbol.as_deref(), Some("EXT"));

    let (s, v) = get(&app, &format!("/v1/tokens/{}/declaration", h(TOKEN))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));
    let (s, v) = get(&app, "/v1/tokens/zz/declaration").await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")));

    let (_, v) = get(&app, "/v1/tokens").await;
    let row = |id: &str| v["tokens"].as_array().unwrap().iter().find(|t| t["covenant_id"] == id).cloned().unwrap();
    assert_eq!(row(&cov.to_hex())["declaration"], true);
    assert!(row(&h(TOKEN)).get("declaration").is_none(), "absent without a declaration (older clients see no new key)");
}

/// `history_from` (`/v1/health`, `/v1/stats`): where a lean store's trade history is complete from,
/// the last event of the oldest closed order its pruning could have deleted (an entry with a live
/// exit is kept whatever its age, and a live order keeps its own older events). `null` for a full
/// store.
#[tokio::test]
async fn a_lean_store_says_where_its_history_is_complete_from() {
    let e = env(|_| {});
    let c = &e.w;
    // A live ask whose placement is the oldest event (1 000). A filled entry (last activity DAA
    // 100, events at 2 000) whose exit is live. The oldest prunable closed order (DAA 200, its last
    // event at 9 000). A newer closed one (DAA 300, at 20 000).
    seed_order(c, 1, 1, 300_000, 50, "open", Some(W), Some(W), true, MAKER);
    seed_fill(c, 1, 0xe1, 1_000, 1, 0, 300_000);
    seed_order(c, 2, 2, 250_000, 1, "filled", None, Some(0), true, MAKER);
    seed_fill(c, 2, 0xe2, 2_000, 2, W, 250_000);
    seed_order(c, 3, 1, 260_000, 60, "open", Some(W), Some(W), true, MAKER);
    c.execute("UPDATE orders SET parent = ?1 WHERE covenant_id = ?2", params![cid(2), cid(3)]).unwrap();
    seed_order(c, 4, 2, 240_000, 2, "filled", None, Some(0), true, MAKER);
    seed_fill(c, 4, 0xe3, 5_000, 2, W, 240_000);
    seed_fill(c, 4, 0xe4, 9_000, 2, W, 240_000);
    seed_order(c, 5, 2, 230_000, 3, "filled", None, Some(0), true, MAKER);
    seed_fill(c, 5, 0xe5, 20_000, 2, W, 230_000);
    let app = router(e.state.clone());
    // A full store: null. How far back it goes is the time of its oldest event.
    let (_, v) = get(&app, "/v1/health").await;
    assert!(v.get("history_from").is_some_and(Value::is_null), "{v}");
    assert_eq!(v["counters"]["first_event_ms"], 1_000);
    let (_, v) = get(&app, "/v1/stats").await;
    assert!(v.get("history_from").is_some_and(Value::is_null), "{v}");
    // The same store, lean.
    e.state.health.update(|h| h.lean = true);
    let app = router(e.state.clone());
    let (_, v) = get(&app, "/v1/health").await;
    assert_eq!(v["history_from"], 9_000);
    let (_, v) = get(&app, "/v1/stats").await;
    assert_eq!(v["history_from"], 9_000);
    // The live exit closes. Its entry is prunable and is the oldest closed order, with its last
    // event at 2 000.
    c.execute(
        "UPDATE order_state SET status = 'filled' WHERE order_id = (SELECT id FROM orders WHERE covenant_id = ?1)",
        params![cid(3)],
    )
    .unwrap();
    assert_eq!(crate::indexer::reads::history_from(c).unwrap(), Some(2_000));
    // With no closed order at all it is the oldest event. An empty store has none.
    c.execute("DELETE FROM order_state WHERE status = 'filled'", []).unwrap();
    assert_eq!(crate::indexer::reads::history_from(c).unwrap(), Some(1_000));
    // An imported order's event has no time. It does not move the start of the history.
    c.execute("UPDATE order_events SET ts = 0 WHERE ts = 1000", []).unwrap();
    assert_eq!(crate::indexer::reads::counters(c).unwrap().first_event_ms, Some(2_000));
    c.execute("DELETE FROM order_events", []).unwrap();
    assert_eq!(crate::indexer::reads::history_from(c).unwrap(), None);
    assert_eq!(crate::indexer::reads::counters(c).unwrap().first_event_ms, None);
}

/// `/v1/health` reports the minimum order value the executor lists, whatever its configuration
/// sets.
#[tokio::test]
async fn health_reports_the_configured_minimum_order_value() {
    let mut e = env(|_| {});
    e.state.min_order_value_sompi = 250_000_000;
    let (s, v) = get(&router(e.state.clone()), "/v1/health").await;
    assert_eq!((s, v["min_order_value_sompi"].as_str()), (StatusCode::OK, Some("250000000")));
    e.state.min_order_value_sompi = 0;
    let (_, v) = get(&router(e.state.clone()), "/v1/health").await;
    assert_eq!(v["min_order_value_sompi"], "0");
}

/// The decimals of a token, which are the price basis of the market views (candles, stats, trades,
/// depth, pair candles) and the `decimals` of `GET /v1/tokens`: its verified KCC-23 declaration,
/// else its registry entry, else its program's default (KaspaRocket: 3), else none (the scale of
/// its first order). `decimals_source` names which.
#[tokio::test]
async fn token_decimals_follow_the_declaration_then_the_registry_then_the_program_default() {
    use crate::indexer::kcc23::{apply, proof_tx, DeclSection};
    use crate::testkit::{kcc23_genesis, kcc23_prep, kcc23_txid, kcc23_wire, KCC23_EXAMPLE};
    use crate::tokens::StrictTemplate;
    const ROCKET: u8 = 0x61; // a KaspaRocket token without an entry or a declaration
    const REGISTERED: u8 = 0x62; // a KaspaRocket token with a registry entry that says 5
    const PLAIN: u8 = 0x63; // a token nothing is known about
    let mut e = env(|_| {});
    seed_all(&e.w);
    let profile = kob_protocol::profile::by_name("KaspaRocketToken11458").expect("the KaspaRocket program");
    assert_eq!(profile.default_decimals.as_ref().map(|d| d.decimals), Some(3));
    let tpl = Hash32::parse(&profile.template_hash).unwrap();
    let seen = |cov: &Hash32| {
        e.w.execute(
            "INSERT INTO token_events (token_cov_id, tpl_hash, ext_commit, kind, txid, block_seq, daa) VALUES (?1, ?2, NULL, 'seen', ?3, 9, 990)",
            params![&cov.0[..], &tpl.0[..], &cov.0[..]],
        )
        .unwrap();
    };
    seen(&Hash32([ROCKET; 32]));
    seen(&Hash32([REGISTERED; 32]));
    // A token that declared 8 decimals at its creation, and is of the KaspaRocket program too.
    let prep = kcc23_prep(1, kob_protocol::kcc23::encode(KCC23_EXAMPLE).unwrap());
    let (gen, declared) = kcc23_genesis(&prep, 0, 1);
    let ptx = |t| proof_tx(&kcc23_wire(t, false)).unwrap();
    apply(&e.w, 9, 990, &kcc23_txid(&prep), &DeclSection { tx: ptx(&prep), preparation: true, binds: vec![], refs: vec![] }).unwrap();
    apply(&e.w, 9, 990, &kcc23_txid(&gen), &DeclSection { tx: ptx(&gen), preparation: false, binds: vec![ptx(&prep)], refs: vec![] })
        .unwrap();
    seen(&declared);
    let mut entries = e.state.tokens.list().into_iter().cloned().collect::<Vec<_>>();
    entries.push(TokenEntry {
        ticker: "REG".into(),
        covenant_id: Hash32([REGISTERED; 32]),
        template_hash: Some(tpl),
        decimals: Some(5),
        ..entries[0].clone()
    });
    let strict = StrictTemplate { id: profile.registry_id.clone(), family: kob_protocol::Family::Kcc20, powers: vec![] };
    e.state.tokens = Arc::new(TokenAllowlist::from_entries(entries).with_strict_templates([(tpl, strict)]));
    let app = router(e.state.clone());

    for (token, want) in [
        (h(ROCKET), Some(3)),         // the program default
        (h(REGISTERED), Some(5)),     // the registry entry, not the program default
        (declared.to_hex(), Some(8)), // the declaration, not the program default
        (h(TOKEN), Some(3)),          // the registry entry of the fixture
        (h(PLAIN), None),             // nothing says: the first order's scale
    ] {
        for path in ["stats", "candles", "trades", "depth"] {
            let (s, v) = get(&app, &format!("/v1/{path}/{token}")).await;
            assert_eq!(s, StatusCode::OK, "{path} {token}");
            assert_eq!(v["decimals"].as_i64(), want, "{path} of {token}: {v}");
        }
    }
    let (_, v) = get(&app, &format!("/v1/pairs/{}/{}/candles", h(ROCKET), h(REGISTERED))).await;
    assert_eq!((v["decimals"].as_i64(), v["quote_decimals"].as_i64()), (Some(3), Some(5)), "{v}");

    let (_, v) = get(&app, "/v1/tokens").await;
    let row = |id: &str| {
        v["tokens"].as_array().unwrap().iter().find(|t| t["covenant_id"] == id).cloned().unwrap_or_else(|| panic!("{id} listed"))
    };
    let facts = |id: &str| {
        let r = row(id);
        (r["decimals"].as_i64(), r["decimals_source"].as_str().map(str::to_string), r["scale"].as_i64())
    };
    assert_eq!(facts(&h(ROCKET)), (Some(3), Some("program".into()), None), "the default of the program; the scale stays the market's");
    assert_eq!(facts(&h(REGISTERED)), (Some(5), Some("registry".into()), Some(100_000)));
    assert_eq!(facts(&declared.to_hex()), (Some(8), Some("declaration".into()), None));
    assert_eq!(facts(&h(TOKEN)), (Some(3), Some("registry".into()), Some(1000)));
}

/// While the store catches up with a lag below the first alarm threshold the probe answers 200 (it
/// is not "caught up": that is `state = following`). The health reports the pace and ETA of the
/// catch-up, and a store that began after the oldest history says so.
#[tokio::test]
async fn ready_while_catching_up_and_the_health_names_the_catch_up_and_a_partial_history() {
    let e = env(|_| {});
    let app = router(e.state.clone());
    e.state.health.update(|h| {
        h.state = FollowerState::CatchingUp;
        h.node_daa = Some(990 + 5_000);
        h.catch_up = Some(crate::indexer::status::CatchUp { rate_daa_per_sec: 150.0, eta_seconds: Some(36) });
        h.book_complete = false;
        h.history_from_daa = Some(990);
    });
    let (s, v) = get(&app, "/v1/health/ready").await;
    assert_eq!((s, &v["ready"], &v["state"]), (StatusCode::OK, &Value::Bool(true), &Value::String("catching_up".into())));
    let (s, v) = get(&app, "/v1/health").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((v["state"].as_str(), v["caught_up"].clone()), (Some("catching_up"), Value::Bool(false)));
    assert_eq!((v["catch_up"]["rate_daa_per_sec"].as_f64(), v["catch_up"]["eta_seconds"].as_u64()), (Some(150.0), Some(36)));
    assert_eq!((v["book_complete"].clone(), v["history_from_daa"].as_u64()), (Value::Bool(false), Some(990)));
    // A complete store that follows has neither field.
    e.state.health.update(|h| {
        h.state = FollowerState::Following;
        h.node_daa = Some(1000);
        h.catch_up = None;
        h.book_complete = true;
        h.history_from_daa = None;
    });
    let (_, v) = get(&app, "/v1/health").await;
    assert!(v.get("catch_up").is_none() && v.get("history_from_daa").is_none());
    assert_eq!(v["book_complete"], true);
}

/// `/v1/health` names the template generation and, under `kobd --executor`, the funds and
/// submissions of the Executor. `/v1/metrics` serves the series of the Executor after those of the
/// indexer, and the build.
#[tokio::test]
async fn health_and_metrics_carry_the_executor_and_the_build() {
    let e = env(|_| {});
    let app = router(e.state.clone());
    let (_, v) = get(&app, "/v1/health").await;
    assert_eq!(v["template_generation"], crate::version::template_generation());
    assert!(v["cancel_only_generations"].as_array().is_some_and(|a| !a.is_empty()));
    assert!(v.get("executor").is_none(), "an indexer alone has no executor part");
    e.state.health.update(|h| {
        h.executor = Some(crate::indexer::status::ExecutorHealth {
            funds_sompi: Some("12300000000".into()),
            pending: 2,
            dropped_total: 1,
            last_submit_unix: Some(1_790_000_000),
            ..Default::default()
        });
        h.executor_metrics = "# TYPE kob_matcher_pending_txs gauge\nkob_matcher_pending_txs 2\n".into();
    });
    let (_, v) = get(&app, "/v1/health").await;
    assert_eq!(v["executor"]["funds_sompi"], "12300000000");
    assert_eq!((v["executor"]["pending"].clone(), v["executor"]["dropped_total"].clone()), (2.into(), 1.into()));
    let (s, _, body) = raw(&app, "/v1/metrics", &[]).await;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("kob_indexer_cursor_daa") && text.contains("kob_matcher_pending_txs 2"), "{text}");
    assert!(text.contains("kob_build_info{"), "{text}");
}

/// The update notice: `/v1/health` `newer_release_seen` is `null` until a newer release is seen on
/// chain, then `{version, first_seen_daa}`. `/v1/metrics` has `kob_newer_release_seen`.
#[tokio::test]
async fn health_names_a_newer_release_seen_on_chain() {
    let e = env(|_| {});
    let app = router(e.state.clone());
    let (_, v) = get(&app, "/v1/health").await;
    assert!(v.as_object().unwrap().contains_key("newer_release_seen"), "{v}");
    assert_eq!(v["newer_release_seen"], Value::Null);
    let (_, _, body) = raw(&app, "/v1/metrics", &[]).await;
    assert!(String::from_utf8(body).unwrap().contains("\nkob_newer_release_seen 0\n"));
    crate::indexer::release::publish(
        &e.state.health,
        crate::indexer::release::NewerRelease { version: kob_protocol::payload::Release::new(0, 9, 1), first_seen_daa: 42 },
    );
    let (_, v) = get(&app, "/v1/health").await;
    assert_eq!(v["newer_release_seen"], serde_json::json!({"version": "0.9.1", "first_seen_daa": 42}));
    let (_, _, body) = raw(&app, "/v1/metrics", &[]).await;
    assert!(String::from_utf8(body).unwrap().contains("\nkob_newer_release_seen 1\n"));
}

/// `GET /v1/metrics` is public like the rest of `/v1/`; `[api] metrics = false` removes the route.
#[tokio::test]
async fn the_metrics_route_follows_the_config() {
    let on = env(|_| {});
    let (s, _, _) = get_from(&router(on.state.clone()), "/v1/metrics", "127.0.0.1", &[]).await;
    assert_eq!(s, StatusCode::OK);
    let off = env(|c| c.metrics = false);
    let app = router(off.state.clone());
    let (s, v) = get(&app, "/v1/metrics").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    // Everything else is still served.
    assert_eq!(get(&app, "/v1/health").await.0, StatusCode::OK);
}

// Logo reports.

async fn post_with(app: &Router, body: &str, from: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder().method("POST").uri("/v1/logo-reports").header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req.body(Body::from(body.to_string())).unwrap();
    req.extensions_mut().insert(peer(from));
    let resp = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (parts.status, parts.headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn post_from(app: &Router, body: &str, from: &str) -> (StatusCode, HeaderMap, Value) {
    post_with(app, body, from, &[]).await
}

fn report_body(id: u8, reason: &str) -> String {
    format!("{{\"covenant_id\":\"{}\",\"reason\":\"{reason}\"}}", h(id))
}

struct LogoEnv {
    _env: Env,
    state: ApiState,
    logo: Arc<crate::logo_reports::LogoReports>,
    now: Arc<std::sync::atomic::AtomicI64>,
}

fn logo_env(cfg: crate::config::LogoReportsConfig, tweak: impl FnOnce(&mut ApiConfig)) -> LogoEnv {
    let e = env(tweak);
    let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000_000));
    let clock = now.clone();
    // tokens 1..=20 are indexed (a KCC-23 declaration each); others are unknown
    let conn = crate::indexer::db::open_memory("testnet-10").unwrap();
    for n in 1..=20u8 {
        conn.execute(
            "INSERT INTO kcc23_declarations (covenant_id, proof, preparation_txid, genesis_txid, genesis_block, genesis_daa) \
             VALUES (?1, 'x', zeroblob(32), zeroblob(32), 0, 0)",
            [&[n; 32][..]],
        )
        .unwrap();
    }
    let logo = Arc::new(crate::logo_reports::LogoReports::with_connection(
        conn,
        cfg,
        64,
        Box::new(move || clock.load(std::sync::atomic::Ordering::SeqCst)),
    ));
    let mut state = e.state.clone();
    state.logo = Some(logo.clone());
    LogoEnv { _env: e, state, logo, now }
}

fn enabled() -> crate::config::LogoReportsConfig {
    crate::config::LogoReportsConfig { enabled: true, ..Default::default() }
}

#[tokio::test]
async fn logo_routes_are_absent_while_the_feature_is_off() {
    let e = env(|_| {});
    let app = router(e.state.clone());
    let (s, _) = get(&app, "/v1/logo-blocklist").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = post_from(&app, &report_body(1, "other"), "127.0.0.1").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_report_hides_the_logo_at_once_and_the_blocklist_serves_it() {
    let e = logo_env(enabled(), |_| {});
    let app = router(e.state.clone());
    let (s, _, v) = get_from(&app, "/v1/logo-blocklist", "127.0.0.1", &[]).await;
    assert_eq!((s, v), (StatusCode::OK, serde_json::json!({"hidden": [], "updated_ms": 0})));
    let (s, _, v) = post_from(&app, &report_body(7, "impersonation"), "10.1.1.1").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, serde_json::json!({"result": "hidden", "covenant_id": h(7)}));
    let (s, hd, v) = get_from(&app, "/v1/logo-blocklist", "127.0.0.1", &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, serde_json::json!({"hidden": [h(7)], "updated_ms": 1_000_000}));
    assert_eq!(hd.get("cache-control").unwrap(), "public, max-age=5");
    assert_eq!(hd.get("x-content-type-options").unwrap(), "nosniff");
    // A GitHub report of the same token (upper-case hex), from another client: still hidden.
    let gh = format!("{{\"covenant_id\":\"{}\",\"reason\":\"other\",\"source\":\"github\",\"ref\":12}}", h(7).to_uppercase());
    let (s, _, v) = post_from(&app, &gh, "10.1.1.2").await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("hidden")));
}

#[tokio::test]
async fn a_report_in_the_cooldown_after_a_restore_is_only_recorded() {
    let e = logo_env(enabled(), |_| {});
    let app = router(e.state.clone());
    let body = report_body(3, "illegal");
    assert_eq!(post_from(&app, &body, "10.1.1.1").await.2["result"], "hidden");
    // The operator restores it. The subcommand writes through a connection of its own, and here it
    // is the connection of the service.
    crate::logo_reports::restore(&mut e.logo.test_connection(), &Hash32([3; 32]), 1_000_000, false).unwrap();
    e.now.fetch_add(60_000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(post_from(&app, &body, "10.1.1.2").await.2["result"], "recorded");
    // The list is cached for 5 s, then shows the restored token as shown.
    e.now.fetch_add(5_000, std::sync::atomic::Ordering::SeqCst);
    let (_, _, v) = get_from(&app, "/v1/logo-blocklist", "127.0.0.1", &[]).await;
    assert_eq!(v["hidden"], serde_json::json!([]));
    // After the cooldown (6 h) it hides again.
    e.now.fetch_add(6 * 3_600_000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(post_from(&app, &body, "10.1.1.3").await.2["result"], "hidden");
    let (_, _, v) = get_from(&app, "/v1/logo-blocklist", "127.0.0.1", &[]).await;
    assert_eq!(v["hidden"], serde_json::json!([h(3)]));
}

#[tokio::test]
async fn bad_reports_are_refused_and_cost_no_budget() {
    let e = logo_env(crate::config::LogoReportsConfig { per_client_per_hour: 2, ..enabled() }, |_| {});
    let app = router(e.state.clone());
    for bad in [
        "not json".to_string(),
        "{}".to_string(),
        report_body(1, "spam"),
        format!("{{\"covenant_id\":\"{}\",\"reason\":\"other\",\"note\":\"free text\"}}", h(1)),
        "{\"covenant_id\":\"zz\",\"reason\":\"other\"}".to_string(),
        format!("{{\"covenant_id\":\"{}\",\"reason\":\"other\",\"source\":\"twitter\"}}", h(1)),
        format!("{{\"covenant_id\":\"{}\",\"reason\":\"other\",\"ref\":5}}", h(1)),
        format!("{{\"covenant_id\":\"{}\",\"reason\":\"other\",\"source\":\"github\",\"ref\":0}}", h(1)),
    ] {
        let (s, _, v) = post_from(&app, &bad, "10.1.1.1").await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
    // An oversize body is refused before it is read.
    let big = format!("{{\"covenant_id\":\"{}\",\"reason\":\"other\",\"x\":\"{}\"}}", h(1), "a".repeat(2000));
    assert_eq!(post_from(&app, &big, "10.1.1.1").await.0, StatusCode::PAYLOAD_TOO_LARGE);
    // None of that used the client's two reports per hour.
    for n in 1..=2u8 {
        assert_eq!(post_from(&app, &report_body(n, "other"), "10.1.1.1").await.0, StatusCode::OK);
    }
    let (s, hd, v) = post_from(&app, &report_body(9, "other"), "10.1.1.1").await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited")));
    assert!(hd.get("retry-after").is_some());
    // Another client is not affected.
    assert_eq!(post_from(&app, &report_body(9, "other"), "10.1.1.2").await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_daily_total_and_the_trusted_proxy_rule_bound_reports() {
    let e = logo_env(crate::config::LogoReportsConfig { max_per_day: 4, per_client_per_hour: 1, ..enabled() }, |c| {
        c.trusted_proxies = vec!["10.9.9.9".into()];
    });
    let app = router(e.state.clone());
    // Behind the trusted proxy the forwarded address is the client: three clients, one report each.
    for n in 1..=3u8 {
        let xff = format!("203.0.113.{n}");
        assert_eq!(post_with(&app, &report_body(n, "other"), "10.9.9.9", &[("x-forwarded-for", &xff)]).await.0, StatusCode::OK);
    }
    // The same forwarded client again: its hourly budget is spent (the proxy itself is not the
    // client).
    let (s, _, _) = post_with(&app, &report_body(5, "other"), "10.9.9.9", &[("x-forwarded-for", "203.0.113.1")]).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    // A fourth client is admitted (the refused request above was not counted). A fifth finds the
    // day's total spent.
    assert_eq!(post_with(&app, &report_body(4, "other"), "10.9.9.9", &[("x-forwarded-for", "203.0.113.4")]).await.0, StatusCode::OK);
    let (s, _, _) = post_with(&app, &report_body(6, "other"), "10.9.9.9", &[("x-forwarded-for", "203.0.113.5")]).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
}

/// A flood of reports from many addresses, or of GitHub issues (one runner address each),
/// hides a few logos, never every one. The first report of a token still hides it at once.
#[tokio::test]
async fn reports_hide_at_most_max_pending_unreviewed_logos_and_github_shares_one_budget() {
    let e = logo_env(crate::config::LogoReportsConfig { max_pending: 3, per_client_per_hour: 1, ..enabled() }, |_| {});
    let app = router(e.state.clone());
    for n in 1..=3u8 {
        assert_eq!(post_from(&app, &report_body(n, "other"), &format!("10.2.0.{n}")).await.2["result"], "hidden");
    }
    // a fourth logo from a fourth address: refused until the operator reviews
    let (s, hd, v) = post_from(&app, &report_body(4, "illegal"), "10.2.0.4").await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited")));
    assert!(hd.get("retry-after").is_some());
    // a report of a logo already hidden is still taken
    assert_eq!(post_from(&app, &report_body(2, "illegal"), "10.2.0.5").await.2["result"], "hidden");
    // the operator restores one: the next report hides at once again
    crate::logo_reports::restore(&mut e.logo.test_connection(), &Hash32([1; 32]), 1_000_000, false).unwrap();
    assert_eq!(post_from(&app, &report_body(4, "illegal"), "10.2.0.6").await.2["result"], "hidden");
    let (_, _, v) = get_from(&app, "/v1/logo-blocklist", "127.0.0.1", &[]).await;
    assert_eq!(v["hidden"], serde_json::json!([h(2), h(3), h(4)]));

    // GitHub issues reach the indexer from a new runner address each: they share one client budget
    let e = logo_env(crate::config::LogoReportsConfig { per_client_per_hour: 2, ..enabled() }, |_| {});
    let app = router(e.state.clone());
    let gh = |n: u8| format!("{{\"covenant_id\":\"{}\",\"reason\":\"other\",\"source\":\"github\",\"ref\":{n}}}", h(n));
    for n in 1..=2u8 {
        assert_eq!(post_from(&app, &gh(n), &format!("10.3.0.{n}")).await.0, StatusCode::OK);
    }
    assert_eq!(post_from(&app, &gh(3), "10.3.0.3").await.0, StatusCode::TOO_MANY_REQUESTS, "the GitHub budget is spent");
    assert_eq!(post_from(&app, &report_body(3, "other"), "10.3.0.3").await.0, StatusCode::OK, "the web app's budget is its own");
}

#[tokio::test]
async fn cors_allows_the_post_of_a_report() {
    let e = logo_env(enabled(), |c| c.cors_allow_origin = Some("https://kob.example".into()));
    let app = router(e.state.clone());
    let mut req = Request::builder().method("OPTIONS").uri("/v1/logo-reports").body(Body::empty()).unwrap();
    req.extensions_mut().insert(peer("127.0.0.1"));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(resp.headers().get("access-control-allow-methods").unwrap(), "GET, POST, OPTIONS");
    assert_eq!(resp.headers().get("access-control-expose-headers").unwrap(), "retry-after");
}

/// A hostile page cannot make its visitors' browsers hide logos, and random ids neither use the
/// day's quota nor grow the blocklist.
#[tokio::test]
async fn a_report_must_be_json_from_the_apps_origin_and_name_an_indexed_token() {
    let e =
        logo_env(crate::config::LogoReportsConfig { origins: vec!["https://kob.example".into()], max_per_day: 2, ..enabled() }, |c| {
            c.cors_allow_origin = Some("*".into())
        });
    let app = router(e.state.clone());
    // a `no-cors` fetch sends text/plain
    let mut req = Request::builder().method("POST").uri("/v1/logo-reports").header("content-type", "text/plain");
    req = req.header("origin", "https://kob.example");
    let mut req = req.body(Body::from(report_body(1, "other"))).unwrap();
    req.extensions_mut().insert(peer("10.1.1.1"));
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // another site's page, or a sandboxed one
    for o in ["https://evil.example", "null"] {
        let (s, _, v) = post_with(&app, &report_body(1, "other"), "10.1.1.1", &[("origin", o)]).await;
        assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::FORBIDDEN, Some("forbidden_origin")), "{o}");
    }
    // a token the indexer does not know
    let (s, _, v) = post_from(&app, &report_body(99, "other"), "10.1.1.1").await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("unknown_token")));
    // the app's page and a script (no Origin) are accepted; a token already hidden does not use the day's quota
    assert_eq!(
        post_with(&app, &report_body(1, "other"), "10.1.1.2", &[("origin", "https://kob.example")]).await.2["result"],
        "hidden"
    );
    assert_eq!(post_from(&app, &report_body(1, "illegal"), "10.1.1.3").await.2["result"], "hidden");
    assert_eq!(post_from(&app, &report_body(2, "other"), "10.1.1.4").await.0, StatusCode::OK);
    assert_eq!(post_from(&app, &report_body(3, "other"), "10.1.1.5").await.0, StatusCode::TOO_MANY_REQUESTS, "two new hides a day");
    assert_eq!(post_from(&app, &report_body(2, "other"), "10.1.1.6").await.0, StatusCode::OK, "a hidden token is still reported");
    let (_, _, v) = get_from(&app, "/v1/logo-blocklist", "127.0.0.1", &[]).await;
    assert_eq!(v["hidden"], serde_json::json!([h(1), h(2)]));
    // without `origins`, a single `cors_allow_origin` is the app's; `*` admits no browser
    let e = logo_env(enabled(), |c| c.cors_allow_origin = Some("https://kob.example".into()));
    let app = router(e.state.clone());
    assert_eq!(post_with(&app, &report_body(4, "other"), "10.1.1.1", &[("origin", "https://kob.example")]).await.0, StatusCode::OK);
    let e = logo_env(enabled(), |c| c.cors_allow_origin = Some("*".into()));
    let app = router(e.state.clone());
    assert_eq!(
        post_with(&app, &report_body(4, "other"), "10.1.1.1", &[("origin", "https://kob.example")]).await.0,
        StatusCode::FORBIDDEN
    );
}

// The KAS/USD price route (`api::price`): a mocked upstream, no network.

use crate::api::price::tests::{full, p_ok, set, t_ok, Mock, P, X, Y, Z};

fn price_env(m: &Mock) -> Env {
    let e = env(|_| {});
    let mut state = e.state.clone();
    state.price = Some(crate::api::price::UsdPrice::with_fetch(m.fetch(), set(), crate::api::price::Tuning::LIVE));
    Env { state, ..e }
}

#[tokio::test]
async fn the_price_route_is_absent_while_the_feature_is_off() {
    let e = env(|_| {});
    let (s, _) = get(&router(e.state.clone()), "/v1/price/kas-usd").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_price_route_serves_the_cached_quote_with_a_short_cache_header() {
    let m = full(Some("0.0576"));
    let app = router(price_env(&m).state.clone());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let (s, hd, v) = get_from(&app, "/v1/price/kas-usd", "127.0.0.1", &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((v["usd"].as_f64(), v["source"].as_str()), (Some(0.0576), Some("alpha")));
    assert!(v["at"].as_u64().is_some_and(|at| at >= now - 5 && at <= now + 5), "{v}");
    assert_eq!(hd.get("cache-control").unwrap(), "public, max-age=60, s-maxage=60");
    // 25 more clients: no further call to any upstream, the same `at`.
    for i in 0..25 {
        let (s, _, w) = get_from(&app, "/v1/price/kas-usd", &format!("10.0.0.{i}"), &[]).await;
        assert_eq!((s, w["at"].clone()), (StatusCode::OK, v["at"].clone()));
    }
    assert_eq!(m.calls(), 4, "one round: the primary and the three exchanges");
}

#[tokio::test]
async fn the_price_route_serves_the_exchange_average_and_names_the_exchanges_when_the_primary_failed() {
    let m = full(None).on(Z.url, vec![t_ok("0.0450", "5")]);
    let app = router(price_env(&m).state.clone());
    let (s, _, v) = get_from(&app, "/v1/price/kas-usd", "127.0.0.1", &[]).await;
    assert_eq!((s, v["source"].as_str()), (StatusCode::OK, Some("vwap:x,y")), "the outlier is not named");
    let usd = v["usd"].as_f64().unwrap();
    assert!((usd - (0.0300 * 100.0 + 0.0302 * 200.0) / 300.0).abs() < 1e-12, "{usd}");
}

#[tokio::test]
async fn the_price_route_answers_503_before_the_first_success_and_never_caches_it() {
    let m = Mock::default()
        .on(P.url, vec![Err("upstream down".into())])
        .on(X.url, vec![Err("down".into())])
        .on(Y.url, vec![Err("down".into())])
        .on(Z.url, vec![p_ok("0")]);
    let app = router(price_env(&m).state.clone());
    let (s, hd, v) = get_from(&app, "/v1/price/kas-usd", "127.0.0.1", &[]).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["error"]["code"], "price_unavailable");
    assert_eq!(hd.get("cache-control").unwrap(), "no-store");
    // Inside the period the failed upstreams are not asked again.
    assert_eq!(get(&app, "/v1/price/kas-usd").await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(m.calls(), 4, "one round");
}

/// `/v1/quotes`: the sampled top of the book as `[t, bid, ask]`, a bucket per change, with the
/// parameters and errors of the candles.
#[tokio::test]
async fn quotes_serve_the_sampled_top_of_the_book() {
    use crate::indexer::quotes::sample;
    let e = env(|_| {});
    let c = &e.w;
    let ctx = crate::indexer::reads::ReadCtx { node_daa: Some(1000), settle_depth_daa: 0, now_unix: Some(100) };
    let t0 = 1_790_000_100_000i64; // on a 5-minute boundary
    seed_order(c, 1, 1, 290_000, 1, "open", Some(10 * W), Some(10 * W), true, MAKER);
    sample(c, &ctx, t0).unwrap();
    seed_order(c, 2, 2, 210_000, 1, "open", Some(5 * W), Some(5 * W), true, MAKER);
    sample(c, &ctx, t0 + 60_000).unwrap();
    e.state.generation.bump();
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/quotes/{}?interval=1m", h(TOKEN))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["interval"].as_str(), v["price_basis"].as_str()), (Some("1m"), Some("1000")));
    assert_eq!(v["items"], serde_json::json!([[t0, null, "290000"], [t0 + 60_000, "210000", "290000"]]));
    // Both rows fall in one 5m bucket: the last one counts.
    let (_, v) = get(&app, &format!("/v1/quotes/{}?interval=5m", h(TOKEN))).await;
    let b = t0.div_euclid(300_000) * 300_000;
    assert_eq!(v["items"], serde_json::json!([[b, "210000", "290000"]]));
    // A window after the rows starts with the value in force.
    let (_, v) = get(&app, &format!("/v1/quotes/{}?interval=1m&from={}&to={}", h(TOKEN), t0 + 600_000, t0 + 660_000)).await;
    assert_eq!(v["items"], serde_json::json!([[t0 + 600_000, "210000", "290000"]]));
    let (_, v) = get(&app, &format!("/v1/quotes/{}", h(0x55))).await;
    assert_eq!(v["items"], serde_json::json!([]));
    for q in ["interval=2m", "interval=1m&from=10&to=5", "limit=0"] {
        let (s, _) = get(&app, &format!("/v1/quotes/{}?{q}", h(TOKEN))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{q}");
    }
}

/// `GET /v1/creator-locks?key=`: the declared creator locks of a key, verified against their genesis;
/// another key, and a declaration without a lock, list nothing.
#[tokio::test]
async fn creator_locks_are_listed_by_key() {
    use crate::indexer::kcc23::{apply, proof_tx, DeclSection};
    use crate::testkit::{kcc23_txid, kcc23_wire};
    use kob_protocol::creator_lock::CreatorLock;
    use kob_protocol::issue::{build_creation, FundingUtxo, Holder, IssueSpec};
    let e = env(|_| {});
    seed_all(&e.w);
    let key = kob_protocol::tx::pubkey_of(&[0x41; 32]).unwrap();
    let launch = |tag: u8, lock: Option<CreatorLock>| {
        let funding = FundingUtxo {
            outpoint: kaspa_consensus_core::tx::TransactionOutpoint {
                transaction_id: kaspa_consensus_core::tx::TransactionId::from_bytes([tag; 32]),
                index: 0,
            },
            amount: 500 * 100_000_000,
            owner_pubkey: key,
        };
        let mut holders = vec![Holder::new(key, 0, 800)];
        if let Some(l) = &lock {
            holders.push(Holder::new(l.authority(), 0x03, 200));
        }
        let total = holders.iter().map(|h| h.amount).sum();
        let mut spec = IssueSpec::new("Locked", "LOCK", 0, total, holders, vec![funding]);
        spec.lock = lock;
        build_creation(&spec).unwrap()
    };
    let lock = CreatorLock::new(1_900_000_000_000, key).unwrap();
    fn ptx(t: &kaspa_consensus_core::tx::Transaction) -> kob_protocol::kcc23::ProofTx {
        proof_tx(&kcc23_wire(t, false)).unwrap()
    }
    let mut covs = vec![];
    let mut gens = vec![];
    for (tag, l) in [(1u8, Some(lock)), (2, None)] {
        let plan = launch(tag, l);
        let (prep, gen) = (&plan.prep.tx, &plan.genesis.tx);
        apply(&e.w, 9, 990, &kcc23_txid(prep), &DeclSection { tx: ptx(prep), preparation: true, binds: vec![], refs: vec![] })
            .unwrap();
        let d = apply(
            &e.w,
            9,
            990,
            &kcc23_txid(gen),
            &DeclSection { tx: ptx(gen), preparation: false, binds: vec![ptx(prep)], refs: vec![] },
        )
        .unwrap();
        covs.push(d[0]);
        gens.push(gen.id().as_bytes());
    }
    // the genesis outputs as holdings (unspent), as the indexer records a KOB creation's
    let holding = |txid: [u8; 32], idx: i64, spent: bool| {
        intern(&e.w, &covs[0].0).unwrap();
        intern(&e.w, &[0x99; 32]).unwrap();
        crate::testkit::named_holdings_writable(&e.w);
        e.w.execute(
            "INSERT OR REPLACE INTO token_holdings_named (txid, idx, token_id, program, family, owner_id, owner_kind, amount, value, state, role, \
             created_block, created_daa, spent_block, spent_txid) VALUES (?1, ?2, (SELECT id FROM ids WHERE h = ?3), 'KCC20PublicMint', 1, \
             (SELECT id FROM ids WHERE h = ?4), 3, 200, 100000000, x'00', 'owned', 9, 990, ?5, ?6)",
            rusqlite::params![&txid[..], idx, &covs[0].0[..], &[0x99u8; 32][..], spent.then_some(10i64), spent.then_some(vec![0x98u8; 32])],
        )
        .unwrap();
    };
    for idx in 0..4 {
        holding(gens[0], idx, false);
    }
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/creator-locks?key={}", kob_protocol::json::to_hex(&key))).await;
    assert_eq!(s, StatusCode::OK);
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{v}");
    assert_eq!(items[0]["genesis_txid"], kob_protocol::json::to_hex(&gens[0]));
    // its locked outputs spent (unlocked): no longer listed
    let locked: Vec<i64> = items[0]["outputs"].as_array().unwrap().iter().map(|o| o["index"].as_i64().unwrap()).collect();
    assert!(!locked.is_empty());
    for idx in &locked {
        holding(gens[0], *idx, true);
    }
    let (_, gone) = get(&app, &format!("/v1/creator-locks?key={}", kob_protocol::json::to_hex(&key))).await;
    assert!(gone["items"].as_array().unwrap().is_empty(), "a spent lock is not listed: {gone}");
    for idx in &locked {
        holding(gens[0], *idx, false);
    }
    assert_eq!(items[0]["covenant_id"], covs[0].to_hex());
    assert_eq!((items[0]["until"].as_str(), items[0]["amount"].as_str()), (Some("1900000000000"), Some("200")));
    assert_eq!(items[0]["authority"], kob_protocol::json::to_hex(&lock.authority()));
    let other = kob_protocol::tx::pubkey_of(&[0x42; 32]).unwrap();
    let (_, v) = get(&app, &format!("/v1/creator-locks?key={}", kob_protocol::json::to_hex(&other))).await;
    assert!(v["items"].as_array().unwrap().is_empty());
    let (s, _) = get(&app, "/v1/creator-locks").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // The locks are read through an index by key, a page at a time, not by a scan of every
    // declaration. A second locked token, in a later block.
    let plan = launch(3, Some(lock));
    let (prep, gen) = (&plan.prep.tx, &plan.genesis.tx);
    apply(&e.w, 11, 1_100, &kcc23_txid(prep), &DeclSection { tx: ptx(prep), preparation: true, binds: vec![], refs: vec![] }).unwrap();
    let d = apply(
        &e.w,
        11,
        1_100,
        &kcc23_txid(gen),
        &DeclSection { tx: ptx(gen), preparation: false, binds: vec![ptx(prep)], refs: vec![] },
    )
    .unwrap();
    intern(&e.w, &d[0].0).unwrap();
    for idx in 0..4i64 {
        e.w.execute(
            "INSERT OR REPLACE INTO token_holdings_named (txid, idx, token_id, program, family, owner_id, owner_kind, amount, value, state, role, \
             created_block, created_daa, spent_block, spent_txid) VALUES (?1, ?2, (SELECT id FROM ids WHERE h = ?3), 'KCC20PublicMint', 1, \
             (SELECT id FROM ids WHERE h = ?4), 3, 200, 100000000, x'00', 'owned', 11, 1100, NULL, NULL)",
            rusqlite::params![&gen.id().as_bytes()[..], idx, &d[0].0[..], &[0x99u8; 32][..]],
        )
        .unwrap();
    }
    let index: Vec<(i64, Vec<u8>)> =
        e.w.prepare("SELECT genesis_block, covenant_id FROM kcc23_locks WHERE lock_key = ?1 ORDER BY genesis_block")
            .unwrap()
            .query_map([&key[..]], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
    assert_eq!(index, vec![(9, covs[0].0.to_vec()), (11, d[0].0.to_vec())], "only the declarations that name a lock, by key");
    let page = |q: &str| {
        let app = app.clone();
        let url = format!("/v1/creator-locks?key={}&limit=1{q}", kob_protocol::json::to_hex(&key));
        async move { get(&app, &url).await.1 }
    };
    let first = page("").await;
    assert_eq!(first["items"].as_array().unwrap().len(), 1, "{first}");
    assert_eq!(first["items"][0]["covenant_id"], covs[0].to_hex());
    let next = first["next_cursor"].as_str().expect("a cursor: there is more").to_string();
    assert_eq!(next, format!("9:{}", covs[0].to_hex()));
    let second = page(&format!("&cursor={next}")).await;
    assert_eq!(second["items"][0]["covenant_id"], d[0].to_hex());
    assert!(second["next_cursor"].is_null(), "{second}");
    assert_eq!(
        get(&app, &format!("/v1/creator-locks?key={}&cursor=x", kob_protocol::json::to_hex(&key))).await.0,
        StatusCode::BAD_REQUEST
    );
    // a revert of the genesis block takes its lock out of the index
    crate::indexer::kcc23::revert(&e.w, 11).unwrap();
    let n: i64 = e.w.query_row("SELECT COUNT(*) FROM kcc23_locks", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
    // a store whose declarations an earlier build wrote gets the index filled once
    e.w.execute_batch("DELETE FROM kcc23_locks; DELETE FROM meta WHERE k = 'kcc23_locks';").unwrap();
    assert_eq!(crate::indexer::kcc23::backfill_locks(&e.w).unwrap(), Some(1));
    assert_eq!(crate::indexer::kcc23::backfill_locks(&e.w).unwrap(), None);
    assert_eq!(page("").await["items"][0]["covenant_id"], covs[0].to_hex());
}

/// `GET /v1/creator-locks?due=`: the automatic creator locks due by then, for the keepers; a manual
/// lock, a lock not yet due and a released one are not listed.
#[tokio::test]
async fn automatic_creator_locks_are_listed_when_due() {
    use crate::indexer::kcc23::{apply, proof_tx, DeclSection};
    use crate::testkit::{kcc23_txid, kcc23_wire};
    use kob_protocol::creator_lock::{CreatorLock, LockKind};
    use kob_protocol::issue::{build_creation, FundingUtxo, Holder, IssueProgram, IssueSpec};
    use kob_protocol::lock_auto::AutoLock;
    let e = env(|_| {});
    seed_all(&e.w);
    let key = kob_protocol::tx::pubkey_of(&[0x41; 32]).unwrap();
    let until = 1_900_000_000_000u64;
    let lock = CreatorLock::new(until, key).unwrap();
    let launch = |tag: u8, kind: LockKind| {
        let funding = FundingUtxo {
            outpoint: kaspa_consensus_core::tx::TransactionOutpoint {
                transaction_id: kaspa_consensus_core::tx::TransactionId::from_bytes([tag; 32]),
                index: 0,
            },
            amount: 500 * 100_000_000,
            owner_pubkey: key,
        };
        let owner = match kind {
            LockKind::Auto => AutoLock::new(lock, IssueProgram::PublicMint.template_id()).unwrap().authority(),
            LockKind::Manual => lock.authority(),
        };
        let holders = vec![Holder::new(key, 0, 800), Holder::new(owner, 0x03, 200)];
        let mut spec = IssueSpec::new("Locked", "LOCK", 0, 1000, holders, vec![funding]);
        spec.lock = Some(lock);
        spec.lock_kind = kind;
        build_creation(&spec).unwrap()
    };
    fn ptx(t: &kaspa_consensus_core::tx::Transaction) -> kob_protocol::kcc23::ProofTx {
        proof_tx(&kcc23_wire(t, false)).unwrap()
    }
    let mut covs = vec![];
    let mut gens = vec![];
    for (tag, kind) in [(1u8, LockKind::Auto), (2, LockKind::Manual)] {
        let plan = launch(tag, kind);
        let (prep, gen) = (&plan.prep.tx, &plan.genesis.tx);
        apply(&e.w, 9, 990, &kcc23_txid(prep), &DeclSection { tx: ptx(prep), preparation: true, binds: vec![], refs: vec![] })
            .unwrap();
        let d = apply(
            &e.w,
            9,
            990,
            &kcc23_txid(gen),
            &DeclSection { tx: ptx(gen), preparation: false, binds: vec![ptx(prep)], refs: vec![] },
        )
        .unwrap();
        covs.push(d[0]);
        gens.push(gen.id().as_bytes());
    }
    let holding = |n: usize, idx: i64, spent: bool| {
        intern(&e.w, &covs[n].0).unwrap();
        intern(&e.w, &[0x99; 32]).unwrap();
        crate::testkit::named_holdings_writable(&e.w);
        e.w.execute(
            "INSERT OR REPLACE INTO token_holdings_named (txid, idx, token_id, program, family, owner_id, owner_kind, amount, value, state, role, \
             created_block, created_daa, spent_block, spent_txid) VALUES (?1, ?2, (SELECT id FROM ids WHERE h = ?3), 'KCC20PublicMint', 1, \
             (SELECT id FROM ids WHERE h = ?4), 3, 200, 100000000, x'00', 'owned', 9, 990, ?5, ?6)",
            rusqlite::params![&gens[n][..], idx, &covs[n].0[..], &[0x99u8; 32][..], spent.then_some(10i64), spent.then_some(vec![0x98u8; 32])],
        )
        .unwrap();
    };
    for n in 0..2 {
        for idx in 0..2 {
            holding(n, idx, false);
        }
    }
    let app = router(e.state.clone());
    let (s, v) = get(&app, &format!("/v1/creator-locks?due={}", until - 1)).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["items"].as_array().unwrap().is_empty(), "not due yet: {v}");
    let (_, v) = get(&app, &format!("/v1/creator-locks?due={until}")).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "the automatic lock only: {v}");
    assert_eq!(items[0]["covenant_id"], covs[0].to_hex());
    assert_eq!(items[0]["kind"], "auto");
    assert_eq!(items[0]["coin"]["index"], 2, "{v}");
    assert_eq!(items[0]["outputs"][0]["index"], 1);
    // the key's listing names both, each with its kind
    let (_, v) = get(&app, &format!("/v1/creator-locks?key={}", kob_protocol::json::to_hex(&key))).await;
    let kinds: Vec<&str> = v["items"].as_array().unwrap().iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds.len(), 2, "{v}");
    assert!(kinds.contains(&"auto") && kinds.contains(&"manual"));
    for bad in [format!("/v1/creator-locks?due={until}&key={}", kob_protocol::json::to_hex(&key)), "/v1/creator-locks?due=soon".into()]
    {
        assert_eq!(get(&app, &bad).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
    // released: its locked output spent
    holding(0, 1, true);
    let (_, v) = get(&app, &format!("/v1/creator-locks?due={until}")).await;
    assert!(v["items"].as_array().unwrap().is_empty(), "a released lock is not listed: {v}");
    holding(0, 1, false);
    // a store whose declarations an earlier build wrote gets the time index filled once; a revert takes it out
    e.w.execute_batch("DELETE FROM kcc23_auto_locks; DELETE FROM meta WHERE k = 'kcc23_auto_locks';").unwrap();
    assert_eq!(crate::indexer::kcc23::backfill_locks(&e.w).unwrap(), Some(2));
    let (_, v) = get(&app, &format!("/v1/creator-locks?due={until}")).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    crate::indexer::kcc23::revert(&e.w, 9).unwrap();
    let n: i64 = e.w.query_row("SELECT COUNT(*) FROM kcc23_auto_locks", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
}

// Logo votes.

/// 2026-11-20 12:00 UTC, the clock of the vote service in these tests.
const VOTE_NOW: i64 = 1_795_176_000_000;
const VOTE_DAY: &str = "2026-11-20";

async fn vote_post(app: &Router, body: &str, from: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder().method("POST").uri("/v1/logo-votes").header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req.body(Body::from(body.to_string())).unwrap();
    req.extensions_mut().insert(peer(from));
    let resp = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (parts.status, parts.headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn vote_json(b: &crate::logo_votes::Ballot) -> String {
    serde_json::json!({
        "covenant_id": b.covenant_id.to_hex(),
        "vote": b.vote.as_str(),
        "address": b.address,
        "day": b.day,
        "nonce": b.nonce,
        "signature": hex::encode(&b.signature),
    })
    .to_string()
}

/// A signed vote of account `n` (logo_votes::testing) on token `[id; 32]`, with 8 bits of work.
fn signed_vote(n: u8, id: u8, vote: crate::logo_votes::Vote) -> crate::logo_votes::Ballot {
    crate::logo_votes::testing::ballot(n, Hash32([id; 32]), vote, VOTE_DAY, 8)
}

fn votes_env(cfg: crate::config::LogoVotesConfig, tweak: impl FnOnce(&mut ApiConfig)) -> (Env, ApiState) {
    let e = env(tweak);
    let conn = crate::indexer::db::open_memory("testnet-10").unwrap();
    // tokens 1..=5 are indexed, created at DAA 10; accounts 1..=9 have eight days of KOB history from before them (the
    // vote rule: at least 7 days old and older than the token)
    for n in 1..=5u8 {
        conn.execute(
            "INSERT INTO kcc23_declarations (covenant_id, proof, preparation_txid, genesis_txid, genesis_block, genesis_daa) \
             VALUES (?1, 'x', zeroblob(32), zeroblob(32), 0, 10)",
            [&[n; 32][..]],
        )
        .unwrap();
    }
    for n in 1..=9u8 {
        crate::logo_votes::testing::give_history(&conn, &crate::logo_votes::testing::account(n).1, 0, 8 * 864_000, 0x40 + n);
    }
    let votes = Arc::new(crate::logo_votes::LogoVotes::with_connection(conn, "testnet-10", cfg, 10, 64, Box::new(|| VOTE_NOW)));
    let mut state = e.state.clone();
    state.votes = Some(votes);
    (e, state)
}

fn votes_on() -> crate::config::LogoVotesConfig {
    crate::config::LogoVotesConfig { enabled: true, pow_bits: 8, ..Default::default() }
}

#[tokio::test]
async fn vote_routes_are_absent_while_the_feature_is_off() {
    let e = env(|_| {});
    let app = router(e.state.clone());
    assert_eq!(get(&app, "/v1/logo-votes").await.0, StatusCode::NOT_FOUND);
    let b = signed_vote(1, 1, crate::logo_votes::Vote::Up);
    assert_eq!(vote_post(&app, &vote_json(&b), "10.0.0.1", &[]).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn votes_are_counted_and_the_totals_name_no_voter() {
    use crate::logo_votes::Vote::{Down, Up};
    let (_e, state) = votes_env(votes_on(), |_| {});
    let app = router(state);
    let (s, hd, v) = get_from(&app, "/v1/logo-votes", "127.0.0.1", &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(hd.get("cache-control").unwrap(), "public, max-age=5");
    assert_eq!((v["logos"].clone(), v["pow_bits"].as_i64(), v["min_voters"].as_i64()), (serde_json::json!([]), Some(8), Some(3)));
    let (s, _, v) = vote_post(&app, &vote_json(&signed_vote(1, 2, Down)), "10.0.0.1", &[]).await;
    assert_eq!((s, v), (StatusCode::OK, serde_json::json!({"result": "counted", "covenant_id": h(2), "up": 0, "down": 1})));
    vote_post(&app, &vote_json(&signed_vote(2, 2, Down)), "10.0.0.2", &[]).await;
    let (s, _, v) = vote_post(&app, &vote_json(&signed_vote(3, 2, Up)), "10.0.0.3", &[]).await;
    assert_eq!((s, v["up"].as_i64(), v["down"].as_i64()), (StatusCode::OK, Some(1), Some(2)));
    // the same vote again: unchanged
    let (s, _, v) = vote_post(&app, &vote_json(&signed_vote(3, 2, Up)), "10.0.0.3", &[]).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("unchanged")));
    // the vote dropped the cached totals: three voters, net -1, hidden by default
    let (_, _, v) = get_from(&app, "/v1/logo-votes", "127.0.0.1", &[]).await;
    assert_eq!(v["logos"], serde_json::json!([{"covenant_id": h(2), "up": 1, "down": 2}]));
    assert_eq!(v["hidden"], serde_json::json!([h(2)]));
    let text = v.to_string();
    for n in 1..=3 {
        assert!(!text.contains(&crate::logo_votes::testing::account(n).2), "no voter address in the totals");
    }
    // another logo the same day: too soon, with the wait
    let (s, hd, v) = vote_post(&app, &vote_json(&signed_vote(1, 3, Up)), "10.0.0.1", &[]).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("too_soon")));
    assert_eq!(hd.get("retry-after").unwrap(), "86400");
}

#[tokio::test]
async fn bad_votes_are_refused_with_their_reason() {
    use crate::logo_votes::Vote::Up;
    let (_e, state) = votes_env(crate::config::LogoVotesConfig { origins: vec!["https://kob.example".into()], ..votes_on() }, |_| {});
    let app = router(state);
    let code = |v: &Value| v["error"]["code"].as_str().unwrap_or("").to_string();
    let good = signed_vote(1, 1, Up);
    // a bad signature
    let mut b = good.clone();
    b.signature[5] ^= 1;
    let (s, _, v) = vote_post(&app, &vote_json(&b), "10.0.0.1", &[]).await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, "bad_signature".into()));
    // the signature presented for another address
    let mut b = good.clone();
    b.address = crate::logo_votes::testing::account(2).2;
    b.nonce = crate::logo_votes::testing::solve("testnet-10", &b.covenant_id, &b.address, VOTE_DAY, 8);
    assert_eq!(code(&vote_post(&app, &vote_json(&b), "10.0.0.1", &[]).await.2), "bad_signature");
    // no work
    let mut b = good.clone();
    b.nonce = (0u64..)
        .map(|n| n.to_string())
        .find(|n| !crate::logo_votes::pow_ok(&crate::logo_votes::pow_input("testnet-10", &b.covenant_id, &b.address, VOTE_DAY, n), 8))
        .unwrap();
    assert_eq!(code(&vote_post(&app, &vote_json(&b), "10.0.0.1", &[]).await.2), "bad_pow");
    // an address without history
    let (s, _, v) = vote_post(&app, &vote_json(&signed_vote(30, 1, Up)), "10.0.0.1", &[]).await;
    assert_eq!((s, code(&v)), (StatusCode::FORBIDDEN, "no_history".into()));
    // an unknown token
    assert_eq!(vote_post(&app, &vote_json(&signed_vote(1, 9, Up)), "10.0.0.1", &[]).await.0, StatusCode::NOT_FOUND);
    // a mainnet address on testnet
    let mut b = good.clone();
    b.address = kaspa_addresses::Address::new(
        kaspa_addresses::Prefix::Mainnet,
        kaspa_addresses::Version::PubKey,
        &crate::logo_votes::testing::account(1).1,
    )
    .to_string();
    assert_eq!(code(&vote_post(&app, &vote_json(&b), "10.0.0.1", &[]).await.2), "unsupported_address");
    // the body's shape, the media type and the origin
    assert_eq!(vote_post(&app, "{\"covenant_id\":1}", "10.0.0.1", &[]).await.0, StatusCode::BAD_REQUEST);
    let mut odd = serde_json::from_str::<Value>(&vote_json(&good)).unwrap();
    odd["extra"] = "x".into();
    assert_eq!(vote_post(&app, &odd.to_string(), "10.0.0.1", &[]).await.0, StatusCode::BAD_REQUEST);
    odd = serde_json::from_str::<Value>(&vote_json(&good)).unwrap();
    odd["nonce"] = "-1".into();
    assert_eq!(vote_post(&app, &odd.to_string(), "10.0.0.1", &[]).await.0, StatusCode::BAD_REQUEST);
    let mut req = Request::builder()
        .method("POST")
        .uri("/v1/logo-votes")
        .header("content-type", "text/plain")
        .body(Body::from(vote_json(&good)))
        .unwrap();
    req.extensions_mut().insert(peer("10.0.0.1"));
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (s, _, v) = vote_post(&app, &vote_json(&good), "10.0.0.1", &[("origin", "https://evil.example")]).await;
    assert_eq!((s, code(&v)), (StatusCode::FORBIDDEN, "forbidden_origin".into()));
    // nothing so far was counted; the good vote from the app's page is
    let (s, _, v) = vote_post(&app, &vote_json(&good), "10.0.0.1", &[("origin", "https://kob.example")]).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("counted")));
}

#[tokio::test]
async fn a_vote_costs_the_heavy_route_weight_and_the_client_hour_bounds_votes() {
    use crate::logo_votes::Vote::Up;
    let (_e, state) = votes_env(crate::config::LogoVotesConfig { per_client_per_hour: 1, ..votes_on() }, |c| {
        c.rate_limit.per_ip_burst = 10;
        c.rate_limit.per_ip_rps = 0.001;
        c.rate_limit.heavy_route_cost = 5;
    });
    let app = router(state);
    assert_eq!(vote_post(&app, &vote_json(&signed_vote(1, 1, Up)), "10.0.0.7", &[]).await.0, StatusCode::OK);
    // the second vote of this client in the hour is refused by the vote limit, and it spent the
    // last 5 tokens of the bucket
    let (s, _, v) = vote_post(&app, &vote_json(&signed_vote(2, 1, Up)), "10.0.0.7", &[]).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited")));
    // the bucket is empty: even a light read is refused now
    assert_eq!(get_from(&app, "/v1/health", "10.0.0.7", &[]).await.0, StatusCode::TOO_MANY_REQUESTS);
    // another client votes
    assert_eq!(vote_post(&app, &vote_json(&signed_vote(2, 1, Up)), "10.0.0.8", &[]).await.0, StatusCode::OK);
}

/// Holds every connection of the heavy lane with reads outside any client's scope, for `ms`.
fn hold_heavy_lane(pool: &ReadPool, conns: usize, ms: u64) -> Vec<tokio::task::JoinHandle<()>> {
    (0..conns)
        .map(|_| {
            let pool = pool.clone();
            tokio::spawn(async move {
                let _ = pool
                    .with(move |_| {
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                        Ok(())
                    })
                    .await;
            })
        })
        .collect()
}

/// Requests that wait for a lane hold every request permit of the server (finding R4C2-1). `/v1/health` (and `/ready`,
/// `/metrics`) still answer, because they take no permit; another read is refused with `503 overloaded`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn health_answers_while_every_request_permit_is_taken() {
    let e = env(|c| {
        c.max_concurrent_requests = 2;
        c.metrics = true;
    });
    let app = router(e.state.clone());
    let held = hold_heavy_lane(&e.state.pool, 2, 2_000);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // two clients' reads wait for the lane and hold both permits
    let waiting: Vec<_> = ["198.51.100.1", "198.51.100.2"]
        .into_iter()
        .map(|ip| {
            let app = app.clone();
            tokio::spawn(async move { get_from(&app, "/v1/strays", ip, &[]).await.0 })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let (s, _, v) = get_from(&app, "/v1/strays", "198.51.100.3", &[]).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("overloaded")));
    for uri in ["/v1/health", "/v1/health/ready", "/v1/metrics"] {
        let t0 = std::time::Instant::now();
        let (s, _, _) = get_from(&app, uri, "198.51.100.4", &[]).await;
        assert_eq!(s, StatusCode::OK, "{uri}");
        assert!(t0.elapsed() < std::time::Duration::from_millis(500), "{uri}: {:?}", t0.elapsed());
    }
    for w in waiting {
        assert_eq!(w.await.unwrap(), StatusCode::OK);
    }
    for h in held {
        h.await.unwrap();
    }
}

/// A read that waits for its own client's lane permit, held by that client's other reads, waits at most
/// `CLIENT_WAIT` and is refused with `503 overloaded`, to that client only, instead of holding a request permit of the
/// server until the request times out (finding R4C2-1). Another client is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_waiting_for_its_own_clients_permit_gives_up_after_the_client_wait() {
    let e = env(|c| {
        c.rate_limit.per_ip_rps = 1_000.0;
        c.rate_limit.per_ip_burst = 1_000;
    });
    let (app, state) = build(e.state.clone(), None);
    let lanes = client_lanes(&state, "198.51.100.7".parse().unwrap());
    let mine: Vec<_> = (0..crate::indexer::db::CLIENT_HEAVY_READS).map(|_| lanes.heavy.clone().try_acquire_owned().unwrap()).collect();
    let t0 = std::time::Instant::now();
    let (s, h, v) = get_from(&app, "/v1/strays", "198.51.100.7", &[]).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("overloaded")));
    assert_eq!(h.get("retry-after").unwrap(), "1");
    let waited = t0.elapsed();
    assert!(waited >= crate::indexer::db::CLIENT_WAIT && waited < crate::indexer::db::CLIENT_WAIT * 3, "{waited:?}");
    assert_eq!(get_from(&app, "/v1/strays", "198.51.100.8", &[]).await.0, StatusCode::OK, "another client is served");
    drop(mine);
    assert_eq!(get_from(&app, "/v1/strays", "198.51.100.7", &[]).await.0, StatusCode::OK);
}

/// A client whose own heavy reads hold its permits asks for a hot key first (finding R4C2-3). The computation that everyone of that
/// key shares does not wait for that client's queue: another client asking for the same URL right after is answered at
/// once, and the first one is refused after `CLIENT_WAIT`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_client_does_not_hold_up_a_shared_book_key() {
    let e = env(|c| {
        c.rate_limit.per_ip_rps = 1_000.0;
        c.rate_limit.per_ip_burst = 1_000;
    });
    seed_all(&e.w);
    let (app, state) = build(e.state.clone(), None);
    let busy = client_lanes(&state, "198.51.100.9".parse().unwrap());
    let held: Vec<_> = (0..crate::indexer::db::CLIENT_HEAVY_READS).map(|_| busy.heavy.clone().try_acquire_owned().unwrap()).collect();
    let uri = format!("/v1/books/{}?depth=20&aggregate=true", h(TOKEN));
    let first = {
        let (app, uri) = (app.clone(), uri.clone());
        tokio::spawn(async move { get_from(&app, &uri, "198.51.100.9", &[]).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    let t0 = std::time::Instant::now();
    let (s, _, v) = get_from(&app, &uri, "198.51.100.10", &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(t0.elapsed() < std::time::Duration::from_millis(400), "{:?}", t0.elapsed());
    assert!(!v["asks"].as_array().unwrap().is_empty());
    let (s, _, v) = first.await.unwrap();
    // The busy client either joined the computation the other started, or gave up waiting for its own permit.
    assert!(s == StatusCode::OK || v["error"]["code"] == "overloaded", "{s} {v}");
    drop(held);
}

/// The /64s of one IPv6 /48 site share `CLIENT_SITE_IN_FLIGHT` requests in flight and
/// `CLIENT_SITE_QUEUED` waiting for them, so rotating through the free /64s of one allocation does not multiply what it
/// may hold (findings R4C2-1, R5B-L1). Past both a request is refused at once. Another site is not affected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_64s_of_one_ipv6_site_share_its_requests_in_flight() {
    use crate::indexer::db::{CLIENT_SITE_IN_FLIGHT, CLIENT_SITE_QUEUED};
    let e = env(|c| {
        c.rate_limit.per_ip_rps = 1_000.0;
        c.rate_limit.per_ip_burst = 1_000;
        c.rate_limit.per_site_rps = 0.0;
    });
    let app = router(e.state.clone());
    let held = hold_heavy_lane(&e.state.pool, 2, 3_500);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let fire = |i: usize| {
        let app = app.clone();
        tokio::spawn(async move { get_from(&app, "/v1/strays", &format!("2001:db8:7:{i:x}::1"), &[]).await.0 })
    };
    let in_flight: Vec<_> = (0..CLIENT_SITE_IN_FLIGHT).map(fire).collect();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let queued: Vec<_> = (CLIENT_SITE_IN_FLIGHT..CLIENT_SITE_IN_FLIGHT + CLIENT_SITE_QUEUED).map(fire).collect();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let t0 = std::time::Instant::now();
    let (s, _, v) = get_from(&app, "/v1/strays", "2001:db8:7:ffff::1", &[]).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("overloaded")), "the site is full");
    assert!(t0.elapsed() < std::time::Duration::from_millis(500), "refused at once: {:?}", t0.elapsed());
    let other = {
        let app = app.clone();
        tokio::spawn(async move { get_from(&app, "/v1/strays", "2001:db8:8::1", &[]).await.0 })
    };
    assert_eq!(other.await.unwrap(), StatusCode::OK, "another site waits for the lane and is served");
    for w in in_flight {
        assert_eq!(w.await.unwrap(), StatusCode::OK);
    }
    // the lane is held longer than a request waits for its site's permits
    for w in queued {
        assert_eq!(w.await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
    }
    for h in held {
        h.await.unwrap();
    }
}

/// One honest page's burst, 20 reads at once from one client (14 heavy computations of distinct keys and 6 order
/// views on its single light permit), while the heavy lane is busy with other work for 300 ms: none is refused (finding R5B-L1).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_honest_pages_burst_is_served_whole() {
    let e = env(|c| {
        c.rate_limit.per_ip_rps = 1_000.0;
        c.rate_limit.per_ip_burst = 1_000;
    });
    seed_all(&e.w);
    let app = router(e.state.clone());
    let held = hold_heavy_lane(&e.state.pool, 4, 300);
    // 10 distinct book and depth computations (one per depth step, aggregate and dust flag), not joiners of one
    let mut uris: Vec<String> = [(1, true), (1, false), (30, true), (30, false), (60, true), (60, false), (150, true), (150, false)]
        .map(|(d, a)| format!("/v1/books/{}?depth={d}&aggregate={a}", h(TOKEN)))
        .to_vec();
    uris.extend([1, 150].map(|d| format!("/v1/depth/{}?levels={d}&include_dust=true", h(TOKEN))));
    uris.extend(["/v1/tokens".to_string(), format!("/v1/stats/{}", h(TOKEN)), "/v1/strays".to_string(), "/v1/pairs".to_string()]);
    uris.extend([1u8, 2, 3, 4, 6, 7].map(|o| format!("/v1/orders/{}", h(o))));
    assert_eq!(uris.len(), 20);
    let t0 = std::time::Instant::now();
    let all: Vec<_> = uris
        .into_iter()
        .map(|u| {
            let app = app.clone();
            tokio::spawn(async move { (get_from(&app, &u, "198.51.100.20", &[]).await, u) })
        })
        .collect();
    for r in all {
        let ((s, _, v), u) = r.await.unwrap();
        assert!(s.is_success(), "{u}: {s} {v}");
    }
    eprintln!("20 reads of one page: {:?}", t0.elapsed());
    for h in held {
        h.await.unwrap();
    }
}

/// However many requests one client sends, it holds at most `CLIENT_IN_FLIGHT` of the server's request permits;
/// `CLIENT_QUEUED` more wait without one, and past them it is refused at once (finding R5B-L1). Another client still gets a permit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_client_holds_at_most_its_in_flight_server_permits() {
    use crate::indexer::db::{CLIENT_IN_FLIGHT, CLIENT_QUEUED};
    let e = env(|c| {
        c.max_concurrent_requests = CLIENT_IN_FLIGHT + 1;
        c.rate_limit.per_ip_rps = 1_000.0;
        c.rate_limit.per_ip_burst = 1_000;
    });
    let app = router(e.state.clone());
    let held = hold_heavy_lane(&e.state.pool, 4, 1_500);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let mine: Vec<_> = (0..CLIENT_IN_FLIGHT + CLIENT_QUEUED)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move { get_from(&app, "/v1/strays", "198.51.100.30", &[]).await.0 })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let t0 = std::time::Instant::now();
    let (s, _, v) = get_from(&app, "/v1/strays", "198.51.100.30", &[]).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("overloaded")));
    assert!(t0.elapsed() < std::time::Duration::from_millis(500), "{:?}", t0.elapsed());
    // the server's last permit is free for another client, which waits for the lane and is served
    assert_eq!(get_from(&app, "/v1/strays", "198.51.100.31", &[]).await.0, StatusCode::OK);
    for w in mine {
        let s = w.await.unwrap();
        assert!(s == StatusCode::OK || s == StatusCode::SERVICE_UNAVAILABLE, "{s}");
    }
    for h in held {
        h.await.unwrap();
    }
}

/// A book, depth or pair-book read is computed at a fixed step of `depth` and cut: a request for fewer levels gets
/// exactly the first levels of a larger one, and the two share one computation.
#[tokio::test]
async fn a_book_of_a_small_depth_is_the_head_of_its_step() {
    let e = env(|_| {});
    seed_all(&e.w);
    let app = router(e.state.clone());
    for (route, param) in [("books", "depth"), ("depth", "levels")] {
        let (_, big) = get(&app, &format!("/v1/{route}/{}?{param}=20", h(TOKEN))).await;
        let (_, small) = get(&app, &format!("/v1/{route}/{}?{param}=1", h(TOKEN))).await;
        for side in ["asks", "bids"] {
            let b = big[side].as_array().unwrap();
            assert!(!b.is_empty(), "{route} {side}: {big}");
            assert_eq!(small[side].as_array().unwrap().as_slice(), &b[..1], "{route} {side}");
        }
    }
}

/// No public answer depends on a DAA score a node only claimed. The books, depth, statistics, a
/// pair book and an order view (its `confirmations` and `settled`, a decaying ask's quote now) are the same with the
/// node's `virtual_daa_score` 10^6 ahead of the store's cursor and 10^6 behind it; the present runs ahead of the cursor
/// by the wall clock since the cursor block, at most `PRESENT_AHEAD_MAX_SECS` of it.
#[tokio::test]
async fn a_node_claim_ahead_or_behind_changes_no_public_answer() {
    use kob_protocol::state::{AnyState, AskState};
    let e = env(|_| {});
    seed_pair(&e.w);
    let decaying = AskState {
        token_cov_id: [QUOTE; 32],
        slope: 1_000,
        price_end: 100_000_000,
        decay_step: 10,
        ..crate::testkit::ask(3, 130_000_000)
    };
    seed_live(&e.w, 0x43, &AnyState::KobAsk(decaying), 4, 10 * W);
    let app = router(e.state.clone());
    let paths = [
        format!("/v1/books/{}?aggregate=false&include_dust=true", h(QUOTE)),
        format!("/v1/books/{}", h(BASE)),
        format!("/v1/depth/{}", h(QUOTE)),
        format!("/v1/stats/{}", h(QUOTE)),
        format!("/v1/orders/{}", h(0x43)),
        format!("/v1/orders?token={}", h(QUOTE)),
        format!("/v1/pairs/{}/{}/book", h(BASE), h(QUOTE)),
    ];
    let read = || async {
        let mut out = vec![];
        for p in &paths {
            let (s, v) = get(&app, p).await;
            assert_eq!(s, StatusCode::OK, "{p}: {v}");
            // `ts` of the statistics is the newer of the newest event and the wall clock (in whole seconds): it is not a
            // DAA answer, and two reads a second apart differ in it
            let mut v = v;
            if let Some(o) = v.as_object_mut() {
                o.remove("ts");
            }
            out.push(v);
        }
        out
    };
    let honest = read().await;
    assert_eq!(honest[4]["confirmations"].as_i64(), Some(1000 - 400), "{}", honest[4]);
    for claim in [1_000 + 1_000_000, 0] {
        e.state.health.update(|h| h.node_daa = Some(claim));
        e.state.generation.bump();
        assert_eq!(read().await, honest, "a node claiming DAA {claim}");
    }
    // the present: the cursor, advanced by the wall clock since the cursor block, never more than the bound ahead
    use crate::indexer::reads::{present_daa, PRESENT_AHEAD_MAX_SECS};
    let now = 1_800_000_000_000u64;
    assert_eq!(present_daa(1_000, None, 10, now), Some(1_000));
    assert_eq!(present_daa(1_000, Some(now - 3_000), 10, now), Some(1_030));
    assert_eq!(present_daa(1_000, Some(now - 1_000_000_000), 10, now), Some(1_000 + PRESENT_AHEAD_MAX_SECS * 10));
    assert_eq!(present_daa(1_000, Some(now + 5_000), 10, now), Some(1_000), "a header from the future never moves it back");
    assert_eq!(present_daa(0, Some(now), 10, now), None);
}

/// Every public read runs under the read budget. On an absurd store (10^6 fills of one token, half of them its
/// maker's own takes, 10^6 junk orders, 10^6 strays of one order, 10^6 pair fills and 10^6 token events), every public
/// route answers within its budget: a bounded answer (200, 404) or `503 read_budget`, never an error or a timeout, in
/// well under the request timeout. With a budget below any real read, every route that reads the store is refused with
/// `read_budget`, a refused key is refused again at once without a new computation, and the refusals are counted by route.
#[tokio::test]
async fn every_public_read_ends_at_the_read_budget() {
    use kob_protocol::state::{AnyState, AskState};
    let mut e = env(|c| c.metrics = true);
    seed_pair(&e.w);
    let ask = AskState { token_cov_id: [TOKEN; 32], ..crate::testkit::ask(2, 130_000_000) };
    seed_live(&e.w, 0x51, &AnyState::KobAsk(ask), 4, 10 * W);
    let n: i64 = std::env::var("KOB_BUDGET_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000);
    let maker_spk = [&[0x00, 0x00, 0x20][..], &[MAKER; 32][..], &[0xac][..]].concat();
    e.w.execute("INSERT INTO scripts (id, spk) VALUES (77, ?1)", [maker_spk]).unwrap();
    let tok = "(SELECT id FROM ids WHERE h = ?2)";
    // the fills of the last day, so the 24 h statistics read them too
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let order = "(SELECT id FROM orders WHERE covenant_id = ?3)";
    e.w.execute_batch("BEGIN").unwrap();
    e.w.execute(
        &format!(
            "WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i + 1 < ?1) \
             INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, closes, detail, executor_id) \
             SELECT {order}, 9, 900, ?4 - 1 - i, CAST(printf('f%031d', i) AS BLOB), 0, 'fill', {tok}, 1, 1000, 130000000, 0, '{{}}', \
             CASE WHEN i % 2 = 0 THEN 77 END FROM k"
        ),
        params![n, cid(TOKEN), cid(0x51), now_ms],
    )
    .unwrap();
    e.w.execute(
        &format!(
            "WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i + 1 < ?1) \
             INSERT INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa) \
             SELECT CAST(printf('s%031d', i) AS BLOB), 0, {tok}, {order}, 1, 1000, 'stray', 9, 900 FROM k"
        ),
        params![n, cid(TOKEN), cid(0x51)],
    )
    .unwrap();
    e.w.execute(
        &format!(
            "WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i + 1 < ?1) \
             INSERT INTO orders (covenant_id, contract, template_id, family, side, maker_id, token_id, in_book, genesis_state, genesis_block, genesis_daa, listed) \
             SELECT CAST(printf('o%031d', i) AS BLOB), 'KobAsk', 1, 1, 1, (SELECT id FROM ids WHERE h = ?3), {tok}, 0, x'00', 8, 800, 0 FROM k"
        ),
        params![n, cid(TOKEN), cid(MAKER)],
    )
    .unwrap();
    e.w.execute(
        "WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i + 1 < ?1) \
         INSERT INTO pair_fills (block_seq, daa, ts, txid, tx_pos, order_id, contract, base_id, quote_id, side, amount_a, amount_b, a_scale, counterparty) \
         SELECT 9, 900, 1700000000000 + i, CAST(printf('p%031d', i) AS BLOB), 0, 1, 'KobPair', (SELECT id FROM ids WHERE h = ?2), \
         (SELECT id FROM ids WHERE h = ?3), 1, 1, 1, 1000, 'inventory' FROM k",
        params![n, cid(BASE), cid(QUOTE)],
    )
    .unwrap();
    e.w.execute(
        "WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i + 1 < ?1) \
         INSERT INTO token_events (token_cov_id, tpl_hash, ext_commit, kind, txid, block_seq, daa) \
         SELECT ?2, NULL, NULL, 'seen', CAST(printf('t%031d', i) AS BLOB), 9, 900 FROM k",
        params![n, cid(TOKEN)],
    )
    .unwrap();
    // The honest reads over junk aimed at them. The junk orders are the maker's, of the token, and cancelled, so
    // a status read of them runs in history order (`orders?maker&token&status=cancelled`); and the registry is open, with
    // 30,000 fake open tokens a strict program names (`/v1/tokens` reads its open list at its caps).
    e.w.execute(
        "WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i + 1 < ?1) \
         INSERT INTO order_state (order_id, status, filled_amount, remaining_amount, amount_exact, state_known, last_block, last_daa) \
         SELECT o.id, 'cancelled', 0, 0, 1, 1, 8, 800 FROM k JOIN orders o ON o.covenant_id = CAST(printf('o%031d', k.i) AS BLOB)",
        params![n],
    )
    .unwrap();
    let tpl = Hash32(kob_protocol::artifacts::token_template(kob_protocol::artifacts::TemplateId::Kcc20Ref).hash);
    e.w.execute(
        "WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i + 1 < 30000) \
         INSERT INTO token_events (token_cov_id, tpl_hash, ext_commit, kind, txid, block_seq, daa) \
         SELECT CAST(printf('x%031d', i) AS BLOB), ?1, NULL, 'seen', x'00', 9, 900 FROM k",
        params![tpl.0.to_vec()],
    )
    .unwrap();
    e.w.execute_batch("COMMIT").unwrap();
    let strict = crate::tokens::StrictTemplate { id: "kcc20-ref".into(), family: kob_protocol::Family::Kcc20, powers: vec![] };
    let entries = e.state.tokens.list().into_iter().cloned().collect::<Vec<_>>();
    e.state.tokens = Arc::new(TokenAllowlist::from_entries(entries).with_strict_templates([(tpl, strict)]));
    e.state.generation.bump();
    let t = h(TOKEN);
    let routes = [
        "/v1/tokens".to_string(),
        format!("/v1/books/{t}?depth=200"),
        format!("/v1/books/{t}?aggregate=false&depth=200&include_dust=true"),
        format!("/v1/depth/{t}?levels=200&include_dust=true"),
        format!("/v1/stats/{t}"),
        "/v1/stats?since=0".to_string(),
        format!("/v1/trades/{t}?limit=200"),
        format!("/v1/candles/{t}?interval=1m&from=0&limit=1500"),
        format!("/v1/candles/{t}?interval=1d&from=0&limit=1500"),
        format!("/v1/quotes/{t}?interval=1d&from=0&limit=1500"),
        format!("/v1/fills?token={t}&limit=200"),
        format!("/v1/orders?token={t}&status=cancelled&limit=200"),
        format!("/v1/orders?maker={}&status=active&limit=200", h(MAKER)),
        format!("/v1/orders?maker={}&token={t}&status=active&limit=200", h(MAKER)),
        format!("/v1/orders?maker={}&token={t}&status=cancelled&limit=200", h(MAKER)),
        format!("/v1/pairs/{}/{}/orders?limit=200", h(BASE), h(QUOTE)),
        format!("/v1/pairs/{}/{}/orders?maker={}&limit=200", h(BASE), h(QUOTE), h(MAKER)),
        format!("/v1/token-utxos?owner={}&token={t}&order=amount&limit=200", h(MAKER)),
        "/v1/tokens?limit=500".to_string(),
        format!("/v1/orders/{}", h(0x51)),
        format!("/v1/orders/{}/events?limit=200", h(0x51)),
        format!("/v1/strays?maker={}&limit=200", h(MAKER)),
        format!("/v1/token-utxos?token={t}&spent=true&limit=200"),
        format!("/v1/token-events?token={t}&limit=200"),
        "/v1/pairs".to_string(),
        format!("/v1/pairs/{}/{}/book", h(BASE), h(QUOTE)),
        format!("/v1/pairs/{}/{}/candles?interval=1m&from=0&limit=1500", h(BASE), h(QUOTE)),
        format!("/v1/pairs/{}/{}/fills?limit=200", h(BASE), h(QUOTE)),
        format!("/v1/tokens/{t}/declaration"),
        format!("/v1/tokens/{t}"),
        "/v1/creator-locks?due=1800000000000".to_string(),
    ];
    let app = router(e.state.clone());
    // the reads an honest flow needs (a ticket's book and depth, its own orders of the token, one order, the token list, a
    // pair's orders) answer whatever the junk aimed at their filters: the 10^6 junk orders are the maker's, of
    // the token
    let honest = |r: &str| {
        r == "/v1/tokens"
            || r == format!("/v1/tokens/{t}")
            || r.starts_with("/v1/books/")
            || r.starts_with("/v1/depth/")
            || r.contains("&token=")
            || r.ends_with(&h(0x51))
            || r.contains("/orders?limit")
            || r.contains("/orders?maker")
            || r.contains("order=amount")
            || r.starts_with("/v1/tokens?")
    };
    // the real budget: bounded answers or a refusal, quickly
    for r in &routes {
        let started = std::time::Instant::now();
        let (s, v) = get(&app, r).await;
        assert!(!honest(r) || s == StatusCode::OK, "an honest read is refused over the junk: {r}: {s} {v}");
        let ok = s == StatusCode::OK
            || s == StatusCode::NOT_FOUND
            || (s == StatusCode::SERVICE_UNAVAILABLE && v["error"]["code"] == "read_budget");
        assert!(ok, "{r}: {s} {v}");
        assert!(started.elapsed() < std::time::Duration::from_secs(9), "{r}: {:?}", started.elapsed());
    }
    // a budget below any real read: every route that reads the store is refused, at once
    e.state.pool.set_budget(2_000, std::time::Duration::from_secs(1));
    e.state.generation.bump();
    let mut answered = vec![];
    for r in &routes {
        let started = std::time::Instant::now();
        let (s, v) = get(&app, r).await;
        let refused = s == StatusCode::SERVICE_UNAVAILABLE && v["error"]["code"] == "read_budget";
        assert!(refused || s == StatusCode::OK || s == StatusCode::NOT_FOUND, "{r}: {s} {v}");
        if !refused {
            answered.push(r.clone());
        }
        // a refused read ends at once; the margin is for a loaded runner, far below the request timeout
        assert!(started.elapsed() < std::time::Duration::from_secs(8), "{r}: {:?}", started.elapsed());
    }
    // every route whose honest answer reads many of the 10^6 rows (the 24 h window, a trade page, a maker's strays among the
    // newest 10,000, the 24 h pair volume) is refused; the others are pages read by their index, within 2,000 steps
    for scan in ["/v1/stats/", "/v1/trades/", "/v1/strays?", "/fills?limit"] {
        assert!(!answered.iter().any(|r| r.contains(scan)), "{scan} answered under a 2,000-step budget: {answered:?}");
    }
    // the refused key is refused again without a computation
    let (s, v) = get(&app, &format!("/v1/stats/{t}")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("read_budget")));
    let (_, _, body) = raw(&app, "/v1/metrics", &[]).await;
    let metrics = String::from_utf8_lossy(&body).to_string();
    assert!(metrics.contains("kob_api_read_budget_refused_total{route=\"/v1/stats/{id}\"}"), "{metrics}");
}

/// `GET /v1/pairs` stays a bare array; a cut scan says so in `x-kob-truncated: 1`, read from the head of the
/// cached body.
#[test]
fn the_pair_list_body_splits_into_its_flag_and_its_array() {
    let page = |t: bool| {
        axum::body::Bytes::from(serde_json::to_vec(&crate::indexer::pairs::PairsPage { truncated: t, pairs: vec![] }).unwrap())
    };
    assert_eq!(super::rest::split_pairs_body(&page(true)), Some((true, axum::body::Bytes::from_static(b"[]"))));
    assert_eq!(super::rest::split_pairs_body(&page(false)), Some((false, axum::body::Bytes::from_static(b"[]"))));
}

/// A transaction in the fields its id commits to: one input spending `seed`, one output, `payload`.
fn proof_tx_of(seed: u8, payload: Vec<u8>) -> (Hash32, kob_protocol::kcc23::ProofTx) {
    use kob_protocol::kcc23::{ProofInput, ProofOutput, ProofSpk, ProofTx};
    let p = ProofTx {
        version: 1,
        inputs: vec![ProofInput { transaction_id: [seed; 32], index: 0, sequence: 0 }],
        outputs: vec![ProofOutput {
            value: 2_000_000,
            script_public_key: ProofSpk { version: 0, script: vec![0x20, seed, 0xac] },
            covenant: None,
        }],
        lock_time: 7,
        subnetwork_id: vec![0; 20],
        gas: 0,
        payload,
    };
    (crate::indexer::kcc23::proof_txid(&p).unwrap(), p)
}

/// `GET /v1/txs/{txid}`: a kept transaction is the `ProofTx` JSON a client reads with `prevOutput` (the id recomputes), cached
/// for a day; a missing one is a 404 that says why (no tracked output, created before the store kept transactions, every
/// output spent and final), never cached; a malformed id is a 400. CORS as every route.
#[tokio::test]
async fn one_transaction_is_served_as_the_fields_its_id_commits_to() {
    let e = env(|c| c.cors_allow_origin = Some("https://kob.example".into()));
    seed_all(&e.w);
    let (id, p) = proof_tx_of(1, b"KOB1 payload".to_vec());
    crate::indexer::prev_txs::keep(&e.w, &id, &p, 9).unwrap();
    // the custody of order 4 is spent in a block that left the window (the window starts at block 9)
    e.w.execute("UPDATE token_utxos SET spent_block = 5 WHERE txid = ?1", params![cid(104)]).unwrap();
    let app = router(e.state.clone());

    let (s, hd, body) = raw(&app, &format!("/v1/txs/{id}"), &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(hd.get("cache-control").unwrap(), "public, max-age=86400, s-maxage=86400");
    assert_eq!(hd.get("access-control-allow-origin").unwrap(), "https://kob.example");
    let text = String::from_utf8(body).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), serde_json::to_value(&p).unwrap());
    // what the web signer does with it
    let out = kob_protocol::prev_tx::prev_output_json(&text, 0).unwrap();
    assert_eq!((out.transaction_id, out.value, out.script_public_key), (id.0, 2_000_000, vec![0, 0, 0x20, 1, 0xac]));
    // upper case is the same id
    assert_eq!(get(&app, &format!("/v1/txs/{}", id.to_hex().to_uppercase())).await.0, StatusCode::OK);

    for (txid, code) in [(h(0x99), "not_found"), (h(101), "not_kept"), (h(104), "spent")] {
        let (s, hd, v) = get_from(&app, &format!("/v1/txs/{txid}"), "127.0.0.1", &[]).await;
        assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some(code)), "{txid}");
        assert!(v["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
        assert_eq!(hd.get("cache-control").unwrap(), "no-store");
    }
    let (s, v) = get(&app, "/v1/txs/zz").await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")));
}

/// `GET /v1/txs?ids=`: up to 64 distinct ids in one answer, the kept ones under `txs` and the others under `missing` with
/// their reason; duplicates count once; 65 ids, none, or a malformed one are a 400. Past the answer's size a kept one is
/// `deferred`. The batch costs what a scanning read does in the rate limit.
#[tokio::test]
async fn a_batch_of_transactions_is_bounded() {
    use crate::indexer::prev_txs::{keep, MAX_BATCH, MAX_BATCH_BYTES};
    let e = env(|_| {});
    seed_all(&e.w);
    let (a, pa) = proof_tx_of(1, vec![]);
    let (b, pb) = proof_tx_of(2, vec![0xab; 100]);
    keep(&e.w, &a, &pa, 9).unwrap();
    keep(&e.w, &b, &pb, 9).unwrap();
    let app = router(e.state.clone());
    let (s, hd, body) = raw(&app, &format!("/v1/txs?ids={a},{},{},{}", h(0x99), h(101), b.to_hex().to_uppercase()), &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(hd.get("cache-control").unwrap(), "public, max-age=1, s-maxage=1", "an id missing now may be kept later");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["txs"][a.to_hex()], serde_json::to_value(&pa).unwrap());
    assert_eq!(v["txs"][b.to_hex()], serde_json::to_value(&pb).unwrap());
    assert_eq!(v["missing"][h(0x99)]["code"], "not_found");
    assert_eq!(v["missing"][h(101)]["code"], "not_kept");
    assert_eq!((v["txs"].as_object().unwrap().len(), v["missing"].as_object().unwrap().len()), (2, 2));
    // each served transaction reads as the client reads it
    let back = serde_json::to_string(&v["txs"][b.to_hex()]).unwrap();
    assert_eq!(kob_protocol::prev_tx::prev_output_json(&back, 0).unwrap().transaction_id, b.0);

    // 64 distinct ids (with a duplicate) are one answer; 65 are refused
    let many: Vec<String> = (0..MAX_BATCH as u32)
        .map(|i| hex::encode(&[(i % 251) as u8; 31].iter().copied().chain([(i / 251) as u8]).collect::<Vec<_>>()))
        .collect();
    let (s, v) = get(&app, &format!("/v1/txs?ids={},{}", many.join(","), many[0])).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["missing"].as_object().unwrap().len(), MAX_BATCH);
    let (s, v) = get(&app, &format!("/v1/txs?ids={},{}", many.join(","), h(0x98))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")));
    for q in ["/v1/txs", "/v1/txs?ids=", "/v1/txs?ids=zz", "/v1/txs?ids=,"] {
        assert_eq!(get(&app, q).await.0, StatusCode::BAD_REQUEST, "{q}");
    }

    // past the answer's size the rest are deferred, the first is always served
    let (c1, p1) = proof_tx_of(3, vec![1; MAX_BATCH_BYTES]);
    let (c2, p2) = proof_tx_of(4, vec![2; 10]);
    keep(&e.w, &c1, &p1, 9).unwrap();
    keep(&e.w, &c2, &p2, 9).unwrap();
    let (s, v) = get(&app, &format!("/v1/txs?ids={c1},{c2}")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["txs"].as_object().unwrap().keys().cloned().collect::<Vec<_>>(), [c1.to_hex()]);
    assert_eq!(v["missing"][c2.to_hex()]["code"], "deferred");
    assert_eq!(get(&app, &format!("/v1/txs?ids={c2}")).await.1["txs"][c2.to_hex()], serde_json::to_value(&p2).unwrap());

    // a batch is a scanning read in the rate limit, one transaction a light one
    assert_eq!((route_cost("/v1/txs", 5), route_cost("/v1/txs/", 5), route_cost(&format!("/v1/txs/{a}"), 5)), (5, 5, 1));
}

/// `/v1/health` counts the kept transactions and their bytes; `/v1/metrics` has them as gauges.
#[tokio::test]
async fn health_counts_the_kept_transactions() {
    let e = env(|c| c.metrics = true);
    let (a, pa) = proof_tx_of(1, vec![5; 40]);
    let n = crate::indexer::prev_txs::keep(&e.w, &a, &pa, 9).unwrap();
    let app = router(e.state.clone());
    let (_, v) = get(&app, "/v1/health").await;
    assert_eq!((v["counters"]["prev_txs"].as_i64(), v["counters"]["prev_tx_bytes"].as_i64()), (Some(1), Some(n as i64)));
    let (_, _, body) = raw(&app, "/v1/metrics", &[]).await;
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("\nkob_indexer_prev_txs 1\n") && text.contains(&format!("\nkob_indexer_prev_tx_bytes {n}\n")), "{text}");
}
