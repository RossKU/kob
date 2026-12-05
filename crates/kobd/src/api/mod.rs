//! The read API, REST and WebSocket, over the indexer database.
//!
//! Everything is served from the database through the read pool. The hot market reads go
//! through a response cache kept per data generation of the store ([`cache`]). The node is never
//! contacted, so public load cannot reach it.
//!
//! Every route passes one guard middleware. It resolves the client address (proxy aware) and
//! applies the per-client and global rate limits, the concurrency cap and the request timeout.
//! It also adds CORS headers when configured. Below the guard, the transport bounds of [`conn`]
//! keep connections that never complete a request from holding sockets.
//!
//! # Routes
//!
//! All routes are `GET`, except `POST /v1/logo-reports` and `POST /v1/logo-votes`.
//! - `/v1/health`, `/v1/health/ready`
//! - `/v1/tokens` (a row carries `declaration: true` when the indexer holds a KCC-23
//!   declaration for the token), `/v1/tokens/{covenant_id}/declaration` (its KCC-23 launch
//!   proof, `kob-kcc23-proof/1`)
//! - `/v1/books/{token}?depth=&aggregate=` (KAS books, pair orders are in no KAS book)
//! - `/v1/pairs?token=`, `/v1/pairs/{base}/{quote}/book?depth=` (pair orders and the implied
//!   KAS-route quotes), `/v1/pairs/{base}/{quote}/candles?interval=&from=&to=&limit=` (derived
//!   from the two KAS series), `/v1/pairs/{base}/{quote}/fills?limit=&before=` (pair-order
//!   fills: volume and counterparty, never a price), `/v1/pairs/{base}/{quote}/orders?limit=&cursor=` (the live orders
//!   of the pair, newest first)
//! - `/v1/orders?maker=&token=&status=&limit=&cursor=`, `/v1/orders/{covenant_id}`,
//!   `/v1/orders/{covenant_id}/events`
//! - `/v1/fills?payer=&token=&side=&limit=&before=` (`payer`: the fills a key funded, a wallet's direct
//!   takes or an executor's matches)
//! - `/v1/trades/{token}`, `/v1/candles/{token}`, `/v1/quotes/{token}`, `/v1/depth/{token}`
//! - `/v1/strays`, `/v1/token-events`, `/v1/token-utxos`
//! - `/v1/stats?since=` (the activity totals: orders placed, traders, fees paid to fillers, KAS
//!   locked), `/v1/stats/{token}` (24 h statistics)
//! - `/v1/ws` (WebSocket, see [`ws`])
//! - `/v1/metrics`, with `[api] metrics`
//! - `/v1/price/kas-usd`, with `usd_price` (the KAS price in USD, fetched by the indexer,
//!   see [`price`])
//! - `POST /v1/logo-reports` and `GET /v1/logo-blocklist`, with `[logo_reports] enabled`
//!   ([`crate::logo_reports`])
//! - `POST /v1/logo-votes` and `GET /v1/logo-votes`, with `[logo_votes] enabled`
//!   ([`crate::logo_votes`])

pub mod cache;
pub mod client_ip;
pub mod conn;
pub mod edge_cache;
pub mod price;
pub mod ratelimit;
pub mod rest;
pub mod ws;

use crate::config::ApiConfig;
use crate::indexer::db::{DbError, ReadPool};
use crate::indexer::reads::ReadCtx;
use crate::indexer::status::{HealthState, IndexEvent};
use crate::tokens::TokenAllowlist;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use client_ip::{ClientIpResolver, TrustedProxies};
use ratelimit::{retry_after_secs, RateLimiter};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Semaphore};

/// Everything the API needs from the rest of the process.
#[derive(Clone)]
pub struct ApiState {
    /// Read connections to the indexer database.
    pub pool: ReadPool,
    /// The data generation of the store, which keys the response cache ([`cache`]).
    pub generation: crate::indexer::DataGeneration,
    /// Health of the indexer, as reported by `/v1/health`.
    pub health: Arc<HealthState>,
    /// The follower publishes one event per committed batch here.
    pub events: tokio::sync::broadcast::Sender<Arc<IndexEvent>>,
    /// The token allowlist.
    pub tokens: Arc<TokenAllowlist>,
    /// The API configuration.
    pub cfg: ApiConfig,
    /// DAA depth at which an order counts as settled.
    pub settle_depth_daa: u64,
    /// DAA scores per second of the network.
    pub daa_per_second: u64,
    /// Lag thresholds in hours at which the health report raises an alarm.
    pub lag_alarm_hours: Vec<u64>,
    /// The minimum order value of the executor in sompi (`ListingRules::min_order_value_sompi`).
    ///
    /// An order worth less is indexed but never listed. `/v1/health` reports the value so that a
    /// client can warn before an order is placed.
    pub min_order_value_sompi: i64,
    /// The token-logo blocklist (`[logo_reports]`, [`crate::logo_reports`]).
    ///
    /// `None` when it is off. Its two routes then answer 404.
    pub logo: Option<Arc<crate::logo_reports::LogoReports>>,
    /// The token-logo votes (`[logo_votes]`, [`crate::logo_votes`]).
    ///
    /// `None` when they are off. Their two routes then answer 404.
    pub votes: Option<Arc<crate::logo_votes::LogoVotes>>,
    /// The KAS/USD price (`[api] usd_price`, [`price`]).
    ///
    /// `None` when it is off. `GET /v1/price/kas-usd` then answers 404.
    pub price: Option<price::UsdPrice>,
}

impl ApiState {
    /// Checks the configuration up front.
    ///
    /// Invalid `trusted_proxies` entries would otherwise be ignored. That fails closed, but
    /// silently.
    pub fn validate(&self) -> Result<(), String> {
        TrustedProxies::parse(&self.cfg.trusted_proxies).map(|_| ()).map_err(|e| format!("api.trusted_proxies: {e}"))
    }
}

/// Shared per-server state behind every handler.
pub struct App {
    /// The state the handlers read from.
    pub state: ApiState,
    pub(crate) limiter: RateLimiter,
    resolver: ClientIpResolver,
    concurrency: Arc<Semaphore>,
    pub(crate) ws: ws::WsRegistry,
    pub(crate) shutdown: watch::Sender<bool>,
    /// The responses of the hot reads for the current data generation ([`cache`]).
    pub(crate) cache: cache::ResponseCache<ApiError>,
    /// The store counters `/v1/health` serves from memory (`rest::health_counters`).
    pub(crate) health_counters: std::sync::Mutex<rest::HealthCounters>,
    /// The reads refused for their budget, by route, served by `/v1/metrics`.
    pub(crate) read_budget_hits: std::sync::Mutex<std::collections::BTreeMap<String, u64>>,
    /// The cache keys whose computation ran past its budget, and when: they are refused for a second without a new
    /// computation.
    pub(crate) read_budget_refused: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// The lane permits and requests in flight of each client (`indexer::db::ClientLanes`).
    pub(crate) clients: std::sync::Mutex<std::collections::HashMap<IpAddr, Arc<crate::indexer::db::ClientLanes>>>,
    /// The requests in flight of each IPv6 site (`indexer::db::CLIENT_SITE_IN_FLIGHT`).
    pub(crate) sites: std::sync::Mutex<std::collections::HashMap<IpAddr, Arc<SiteGate>>>,
}

impl App {
    pub(crate) fn ctx(&self) -> ReadCtx {
        // The present of every public read: the store's verified cursor advanced by the wall clock, never the node's claim.
        let snap = self.state.health.snapshot();
        // the present of the whole second: the S-cached keys carry it, so honest readers of a key share one
        // computation a second, as when it was the node's 2 s refresh
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let now_ms = now_ms - now_ms % 1_000;
        ReadCtx {
            node_daa: crate::indexer::reads::present_daa(snap.cursor_daa, snap.cursor_time_unix_ms, self.state.daa_per_second, now_ms),
            settle_depth_daa: self.state.settle_depth_daa,
            now_unix: (now_ms > 0).then_some(now_ms / 1_000),
        }
    }
}

/// The client address a request is attributed to (set by the guard).
#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub IpAddr);

/// An API error. It is sent as the JSON body `{"error":{"code":..,"message":..}}`.
///
/// It is `Clone` because the requests that share one cached computation all get its error.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// HTTP status.
    pub status: StatusCode,
    /// Stable machine-readable code.
    pub code: &'static str,
    /// Human-readable message.
    pub message: String,
    /// Seconds for the `Retry-After` header, when the client should retry.
    pub retry_after: Option<u64>,
}

impl ApiError {
    /// An error with `status` and `code` and no `Retry-After`.
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        ApiError { status, code, message: message.into(), retry_after: None }
    }

    /// A 400 error with the code `bad_request`.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    /// A 503 error with the code `overloaded` and `Retry-After: 1`: this client has too many requests or reads in
    /// flight, or the server has.
    pub fn overloaded() -> Self {
        let mut e = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "overloaded", "too many requests in flight");
        e.retry_after = Some(1);
        e
    }

    /// A 503 error with the code `read_budget` and `Retry-After: 1`: the read ran past its budget of work
    /// (`db::READ_BUDGET_STEPS`) and was stopped.
    pub fn read_budget() -> Self {
        let mut e = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "read_budget", "the read ran past its budget of work");
        e.retry_after = Some(1);
        e
    }

    /// A 404 error with the code `not_found`.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }
}

impl From<DbError> for ApiError {
    fn from(e: DbError) -> Self {
        if matches!(e, DbError::Overloaded) {
            return ApiError::overloaded();
        }
        if matches!(e, DbError::ReadBudget) {
            return ApiError::read_budget();
        }
        let busy = matches!(&e, DbError::Sqlite(rusqlite::Error::SqliteFailure(f, _))
            if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked));
        if busy {
            let mut a = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "db_busy", "database busy, retry shortly");
            a.retry_after = Some(1);
            a
        } else {
            tracing::error!("api db error: {e}");
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "internal error")
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({"error": {"code": self.code, "message": self.message}});
        let mut resp = (self.status, Json(body)).into_response();
        if self.code == "read_budget" {
            resp.extensions_mut().insert(ReadBudgetHit);
        }
        if let Some(s) = self.retry_after {
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(s));
        }
        resp
    }
}

/// Marks a response refused for its read budget, so the guard counts it by route.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReadBudgetHit;

/// The route of a path for the refusal metric: 64-hex segments (ids, tokens) as `{id}`, so the labels are bounded.
fn route_label(path: &str) -> String {
    path.split('/')
        .map(|seg| if seg.len() == 64 && seg.bytes().all(|b| b.is_ascii_hexdigit()) { "{id}" } else { seg })
        .take(6)
        .collect::<Vec<_>>()
        .join("/")
}

/// Builds the router. Rate limiting uses the system clock.
pub fn router(state: ApiState) -> Router {
    build(state, None).0
}

pub(crate) fn build(state: ApiState, limiter: Option<RateLimiter>) -> (Router, Arc<App>) {
    let proxies = match TrustedProxies::parse(&state.cfg.trusted_proxies) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("ignoring api.trusted_proxies (client headers will not be trusted): {e}");
            TrustedProxies::default()
        }
    };
    let (shutdown, _) = watch::channel(false);
    let app = Arc::new(App {
        limiter: limiter.unwrap_or_else(|| RateLimiter::new(state.cfg.rate_limit.clone())),
        resolver: ClientIpResolver::new(proxies, &state.cfg.client_ip_header),
        concurrency: Arc::new(Semaphore::new(state.cfg.max_concurrent_requests.max(1))),
        ws: ws::WsRegistry::default(),
        shutdown,
        cache: cache::ResponseCache::default(),
        health_counters: Default::default(),
        read_budget_hits: Default::default(),
        read_budget_refused: Default::default(),
        clients: Default::default(),
        sites: Default::default(),
        state,
    });
    // The JSON reads are compressed. The WebSocket upgrade, the Prometheus text and the logo
    // routes are added after the layer, so they are not.
    let mut router = Router::new()
        .route("/v1/health", get(rest::health))
        .route("/v1/health/ready", get(rest::ready))
        .route("/v1/tokens", get(rest::tokens))
        .route("/v1/tokens/{covenant_id}", get(rest::token))
        .route("/v1/tokens/{covenant_id}/declaration", get(rest::token_declaration))
        .route("/v1/books/{token}", get(rest::book))
        .route("/v1/pairs", get(rest::pairs))
        .route("/v1/pairs/{base}/{quote}/book", get(rest::pair_book))
        .route("/v1/pairs/{base}/{quote}/candles", get(rest::pair_candles))
        .route("/v1/pairs/{base}/{quote}/fills", get(rest::pair_fills))
        .route("/v1/pairs/{base}/{quote}/orders", get(rest::pair_orders))
        .route("/v1/orders", get(rest::orders))
        .route("/v1/orders/{covenant_id}", get(rest::order))
        .route("/v1/orders/{covenant_id}/events", get(rest::order_events))
        .route("/v1/fills", get(rest::fills))
        .route("/v1/strays", get(rest::strays))
        .route("/v1/token-events", get(rest::token_events))
        .route("/v1/token-utxos", get(rest::token_utxos))
        .route("/v1/txs", get(rest::txs))
        .route("/v1/txs/{txid}", get(rest::tx))
        .route("/v1/creator-locks", get(rest::creator_locks))
        .route("/v1/trades/{token}", get(rest::trades))
        .route("/v1/candles/{token}", get(rest::candles))
        .route("/v1/quotes/{token}", get(rest::quotes))
        .route("/v1/stats", get(rest::activity))
        .route("/v1/stats/{token}", get(rest::stats))
        .route("/v1/depth/{token}", get(rest::depth))
        .layer(compression())
        .route("/v1/ws", get(ws::handler));
    if app.state.cfg.metrics {
        router = router.route("/v1/metrics", get(rest::metrics));
    }
    if app.state.price.is_some() {
        router = router.route("/v1/price/kas-usd", get(price::kas_usd));
    }
    if app.state.logo.is_some() {
        // The one write route of the API. A report is a few dozen bytes of JSON.
        router = router
            .route("/v1/logo-reports", post(rest::logo_report).layer(DefaultBodyLimit::max(rest::LOGO_REPORT_MAX_BYTES)))
            .route("/v1/logo-blocklist", get(rest::logo_blocklist));
    }
    if app.state.votes.is_some() {
        // A vote is a few hundred bytes of JSON: an address, a nonce and a signature.
        router = router.route(
            "/v1/logo-votes",
            post(rest::logo_vote).get(rest::logo_votes).layer(DefaultBodyLimit::max(rest::LOGO_VOTE_MAX_BYTES)),
        );
    }
    let router = router
        .fallback(|| async { ApiError::not_found("no such route") })
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app.clone());
    (router, app)
}

/// Bodies below this size are sent as they are. The gzip header and the CPU cost more than they
/// save.
const COMPRESS_MIN_BYTES: u64 = 512;

/// The gzip layer for the JSON answers.
///
/// A client that sends `Accept-Encoding: gzip` gets a compressed body. Any other client gets the
/// body as it is. The answers are tens of KB of repetitive JSON, and a public indexer sits
/// behind a tunnel. The fastest level gives nearly the same ratio on JSON for a fraction of the
/// CPU.
fn compression() -> tower_http::compression::CompressionLayer<JsonAboveMin> {
    tower_http::compression::CompressionLayer::new()
        .gzip(true)
        .no_br()
        .no_deflate()
        .no_zstd()
        .quality(tower_http::CompressionLevel::Fastest)
        .compress_when(JsonAboveMin)
}

/// Compresses a response only when it is JSON of at least [`COMPRESS_MIN_BYTES`].
///
/// A body of unknown length counts as large.
#[derive(Clone, Copy)]
pub struct JsonAboveMin;

impl tower_http::compression::predicate::Predicate for JsonAboveMin {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        let json = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim_start().to_ascii_lowercase().starts_with("application/json"));
        let size = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .or_else(|| response.body().size_hint().exact());
        json && size.is_none_or(|n| n >= COMPRESS_MIN_BYTES)
    }
}

/// Rate-limit weight of a route.
///
/// The queries that scan cost `heavy` tokens, and everything else costs one. The scanning routes
/// are the candles, quotes, stats, depth, trades, books, token UTXOs, strays, pairs, fills, token
/// events, the order list and a batch of transactions (up to 64 reads by id). One order and its
/// events, and one transaction, are a light read by id.
fn route_cost(path: &str, heavy: u32) -> u32 {
    const HEAVY: [&str; 12] = [
        "/v1/candles/",
        "/v1/quotes/",
        "/v1/stats",
        "/v1/depth/",
        "/v1/trades/",
        "/v1/books/",
        "/v1/token-utxos",
        "/v1/creator-locks",
        "/v1/strays",
        "/v1/pairs",
        "/v1/fills",
        "/v1/token-events",
    ];
    let exact = path.trim_end_matches('/');
    if exact == "/v1/orders" || exact == "/v1/txs" || HEAVY.iter().any(|p| path.starts_with(p)) {
        heavy.max(1)
    } else {
        1
    }
}

/// Client identity, rate limit, concurrency cap, timeout and CORS for every request.
async fn guard(State(app): State<Arc<App>>, mut req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let ip = app.resolver.resolve(peer, req.headers());
    req.extensions_mut().insert(ClientIp(ip));
    let cors = app.state.cfg.cors_allow_origin.clone();

    let (method, path, query) =
        (req.method().clone(), req.uri().path().to_string(), req.uri().query().unwrap_or_default().to_string());
    // A vote checks a proof of work and a signature and writes: it costs what a scanning read does.
    let cost = if method == Method::POST && path == "/v1/logo-votes" {
        app.state.cfg.rate_limit.heavy_route_cost.max(1)
    } else {
        route_cost(&path, app.state.cfg.rate_limit.heavy_route_cost)
    };
    let mut resp = if let Err(wait) = app.limiter.check_cost(ip, cost) {
        let mut e = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "rate limit exceeded");
        e.retry_after = Some(retry_after_secs(wait));
        e.into_response()
    } else if req.method() == Method::OPTIONS && cors.is_some() {
        StatusCode::NO_CONTENT.into_response()
    } else if matches!(path.as_str(), "/v1/health" | "/v1/health/ready" | "/v1/metrics") {
        // These read only memory (`rest::health_counters`), so they take no permit: clients that hold every request
        // permit cannot make the indexer look down (finding R4C2-1). The rate limit above still applies.
        let limit = Duration::from_millis(app.state.cfg.request_timeout_ms.max(1));
        match tokio::time::timeout(limit, next.run(req)).await {
            Ok(r) => r,
            Err(_) => ApiError::new(StatusCode::GATEWAY_TIMEOUT, "timeout", "request timed out").into_response(),
        }
    } else {
        // Per client while the per-client rate limit is on: its requests in flight (and its IPv6 site's) and its reads
        // on each lane (`db::ClientLanes`; findings R3C2-1, R4C2-1).
        let lanes = (app.state.cfg.rate_limit.per_ip_rps > 0.0).then(|| client_lanes(&app, ip));
        // A request past its client's (or site's) in-flight permits waits for one of them, at most `CLIENT_QUEUE_WAIT` and
        // with at most `CLIENT_QUEUED` others, holding no server permit while it waits (finding R5B-L1). Only then does it take
        // one of the server's request permits, at once or `503 overloaded`.
        use crate::indexer::db::{queued_permit, CLIENT_QUEUED, CLIENT_SITE_QUEUED};
        let mine = match &lanes {
            Some(l) => queued_permit(&l.in_flight, &l.queued, CLIENT_QUEUED).await.ok_or(()).map(Some),
            None => Ok(None),
        };
        let site = match (&mine, lanes.as_ref().and_then(|_| site_in_flight(&app, ip))) {
            (Ok(_), Some(s)) => queued_permit(&s.permits, &s.queued, CLIENT_SITE_QUEUED).await.ok_or(()).map(Some),
            _ => Ok(None),
        };
        let server = match (&mine, &site) {
            (Ok(_), Ok(_)) => app.concurrency.clone().try_acquire_owned().map_err(|_| ()),
            _ => Err(()),
        };
        match (mine, site, server) {
            (Err(_), _, _) | (_, Err(_), _) | (_, _, Err(_)) => ApiError::overloaded().into_response(),
            (Ok(_mine), Ok(_site), Ok(_permit)) => {
                let limit = Duration::from_millis(app.state.cfg.request_timeout_ms.max(1));
                // Every read of the request runs under one budget of work.
                let budget = crate::indexer::db::ReadBudget::new();
                let run = crate::indexer::db::READ_BUDGET.scope(budget, async {
                    match lanes {
                        Some(l) => crate::indexer::db::CLIENT_LANES.scope(l, next.run(req)).await,
                        None => next.run(req).await,
                    }
                });
                match tokio::time::timeout(limit, run).await {
                    Ok(r) => r,
                    Err(_) => ApiError::new(StatusCode::GATEWAY_TIMEOUT, "timeout", "request timed out").into_response(),
                }
            }
        }
    };
    if resp.extensions().get::<ReadBudgetHit>().is_some() {
        let mut m = app.read_budget_hits.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() < 256 || m.contains_key(&route_label(&path)) {
            *m.entry(route_label(&path)).or_default() += 1;
        }
    }
    // What a CDN may keep of the answer, and for how long, see `edge_cache`.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    edge_cache::apply(&mut resp, &method, &path, &query, now_ms, || {
        let h = app.state.health.snapshot();
        h.caught_up() && !h.stale(u64::try_from(now_ms).unwrap_or(0))
    });
    // No content sniffing of an answer.
    resp.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Some(origin) = cors {
        if let Ok(v) = HeaderValue::from_str(&origin) {
            let h = resp.headers_mut();
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
            h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, OPTIONS"));
            h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("content-type"));
            // A browser may read the wait of a 429. The logo report form tells the viewer when to
            // try again.
            h.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static("retry-after"));
        }
    }
    resp
}

/// Clients whose lane permits are kept before the ones no request holds are dropped.
const CLIENTS_KEPT: usize = 4_096;

/// The lane permits of the client `ip` (its rate-limit key).
fn client_lanes(app: &App, ip: IpAddr) -> Arc<crate::indexer::db::ClientLanes> {
    let key = client_ip::rate_key(ip, app.state.cfg.rate_limit.ipv6_prefix_bits);
    let mut m = app.clients.lock().unwrap_or_else(|e| e.into_inner());
    if m.len() >= CLIENTS_KEPT && !m.contains_key(&key) {
        // Only a request in flight holds one: the others are idle clients.
        m.retain(|_, l| Arc::strong_count(l) > 1);
    }
    m.entry(key).or_default().clone()
}

/// The in-flight permits of one IPv6 site and the requests waiting for them.
pub(crate) struct SiteGate {
    permits: Arc<Semaphore>,
    queued: std::sync::atomic::AtomicUsize,
}

/// The in-flight permits of the IPv6 site of `ip` (`ipv6_site_prefix_bits`), `None` for IPv4 or without sites.
fn site_in_flight(app: &App, ip: IpAddr) -> Option<Arc<SiteGate>> {
    let bits = app.state.cfg.rate_limit.ipv6_site_prefix_bits;
    if bits == 0 || !client_ip::unmap(ip).is_ipv6() {
        return None;
    }
    let key = client_ip::rate_key(ip, bits);
    let mut m = app.sites.lock().unwrap_or_else(|e| e.into_inner());
    if m.len() >= CLIENTS_KEPT && !m.contains_key(&key) {
        m.retain(|_, s| Arc::strong_count(s) > 1);
    }
    Some(
        m.entry(key)
            .or_insert_with(|| {
                Arc::new(SiteGate {
                    permits: Arc::new(Semaphore::new(crate::indexer::db::CLIENT_SITE_IN_FLIGHT)),
                    queued: Default::default(),
                })
            })
            .clone(),
    )
}

/// Binds `cfg.listen` and serves until `shutdown` resolves.
pub async fn serve(state: ApiState, shutdown: impl Future<Output = ()> + Send + 'static) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(state.cfg.listen).await?;
    tracing::info!("read API listening on {}", listener.local_addr()?);
    serve_listener(listener, state, shutdown).await
}

/// Serves on an already bound listener. Tests bind port 0.
pub async fn serve_listener(
    listener: tokio::net::TcpListener,
    state: ApiState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let limits = conn_limits(&state.cfg);
    let (router, app) = build(state, None);
    let signal = app.shutdown.clone();
    conn::serve(listener, router, limits, "read API", async move {
        shutdown.await;
        // Upgraded WebSocket connections are not tracked by graceful shutdown; tell them to close.
        let _ = signal.send(true);
    })
    .await
}

/// Transport bounds of the read API: header and write deadlines and the connection caps.
fn conn_limits(cfg: &ApiConfig) -> conn::ConnLimits {
    conn::ConnLimits {
        header_timeout: Duration::from_millis(cfg.header_timeout_ms.max(1)),
        write_timeout: Duration::from_millis(cfg.write_timeout_ms),
        max_connections: cfg.max_connections.max(1),
        max_per_ip: cfg.max_connections_per_ip,
        ipv6_prefix_bits: cfg.rate_limit.ipv6_prefix_bits,
        max_per_site: cfg.max_connections_per_site,
        ipv6_site_prefix_bits: cfg.rate_limit.ipv6_site_prefix_bits,
        exempt: TrustedProxies::parse(&cfg.trusted_proxies).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cost_tests {
    use super::route_cost;

    #[test]
    fn scanning_routes_cost_the_heavy_weight() {
        for p in [
            "/v1/candles/ab",
            "/v1/quotes/ab",
            "/v1/stats",
            "/v1/stats/ab",
            "/v1/depth/ab",
            "/v1/trades/ab",
            "/v1/books/ab",
            "/v1/strays",
            "/v1/token-utxos",
            "/v1/pairs",
            "/v1/pairs/ab/cd/book",
            "/v1/pairs/ab/cd/candles",
            "/v1/pairs/ab/cd/fills",
            "/v1/orders",
            "/v1/fills",
            "/v1/token-events",
        ] {
            assert_eq!(route_cost(p, 5), 5, "{p}");
        }
        for p in ["/v1/health", "/v1/tokens", "/v1/orders/ab", "/v1/orders/ab/events", "/v1/ws"] {
            assert_eq!(route_cost(p, 5), 1, "{p}");
        }
        assert_eq!(route_cost("/v1/stats/ab", 0), 1, "a zero weight still costs one");
    }
}
