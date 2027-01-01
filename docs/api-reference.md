# KOB read API reference

The details behind [api.md](api.md): every route, query parameter, response field and WebSocket frame, the errors and
limits, and the `[api]` configuration. It matches the code of `crates/kobd/src/api/`, `config.rs` and the response
types in `indexer/` (`reads.rs`, `market.rs`, `pairs.rs`, `status.rs`) at the time of writing.

KOB is in **open review** (no external audit). Paths, field names and shapes are a pre-release interface and can still change.

Related: running an indexer, sizing and runbooks are in [ops/indexer.md](ops/indexer.md) (Part B, section 5 for the read
API); a public read server behind Cloudflare Tunnel is [ops/chart-server.md](ops/chart-server.md). The `KOB1` payload that
makes orders visible is [spec/kob1-payload.md](spec/kob1-payload.md); order kinds and terms are
[spec/order-types.md](spec/order-types.md); what a matcher may fill is [spec/matcher.md](spec/matcher.md).

Contents: [1 Overview](#1-overview) | [2 Conventions](#2-conventions) | [3 Endpoints](#3-endpoints) |
[4 WebSocket](#4-websocket) | [5 Errors and limits](#5-errors-and-limits) | [6 The `[api]` configuration](#6-the-api-configuration) |
[7 Compatibility](#7-compatibility)

## 1. Overview

* **Base path** `/v1`. **GET only**, except the two write routes `POST /v1/logo-reports` (section 3.19, off unless `[logo_reports] enabled`) and `POST /v1/logo-votes` (section 3.19b, off unless `[logo_votes] enabled`).
  Any other method on a known path gets `405` from the router (the framework's default answer, with an empty body). `OPTIONS` is answered `204` on every path when `cors_allow_origin` is set (it is handled before
  routing), otherwise it is a `405` like any other method. An unknown path is `404` with the error envelope
  (`not_found`, "no such route").
* **JSON** (`application/json`) for every route except `GET /v1/metrics` (Prometheus text, `text/plain; version=0.0.4`) and the
  WebSocket. Errors use one envelope (section 5).
* **Compression.** A JSON answer of 512 bytes or more is sent gzip-compressed (`Content-Encoding: gzip`, `Vary: Accept-Encoding`) to a client whose
  `Accept-Encoding` lists `gzip`, and as it is to any other (`/v1/tokens`: 29 KB, 2.8 KB compressed). Small answers, `GET /v1/metrics`, the price route, the logo routes and the
  WebSocket are never compressed. The compressed body is the same document: the response cache (section 5.6) keeps the plain one.
* **Plain HTTP/1.1.** The executor terminates no TLS; put a reverse proxy or CDN in front of a public listener
  ([ops/chart-server.md](ops/chart-server.md)).
* **Default listen address** `127.0.0.1:8090` (loopback). Change it with `[api] listen` or `--listen`; `--no-api` (or
  `[api] enabled = false`) turns the API off.
* **No authentication, no keys, no cookies.** Every route is public to whoever can reach the listener.
* **CORS.** No CORS header is sent unless `[api] cors_allow_origin` is set. When it is, every response (including errors and the
  `204` preflight) carries `Access-Control-Allow-Origin: <that value>`, `Access-Control-Allow-Methods: GET, POST, OPTIONS` and
  `Access-Control-Allow-Headers: content-type` and `Access-Control-Expose-Headers: retry-after`. The value is sent as configured (use `*` for a public server). The WebSocket
  upgrade checks no `Origin`.
* **`Cache-Control` by route class** (section 5.7): a successful read says how long a CDN or a browser may keep it (1 s for the books, orders and fills up to 1 h for a closed
  range of candles); health, metrics, the WebSocket, every error and every request with the `_nc` parameter say `no-store`. The API also keeps its own server-side response cache for a few
  hot reads (section 5.6). The headers it adds itself are `Content-Type`, `Cache-Control`, `Content-Encoding` and `Vary` on a compressed answer, `Retry-After` on some errors, and the CORS headers
  when configured.
* **Staleness.** Answers reflect the indexer's store, which follows the chain a few blocks behind the node (`GET /v1/health`
  says how far). The mempool is not served: an order or fill appears once its transaction is in a chain block the indexer
  applied. Every view derived from a chain position carries `confirmations` and `settled` (section 2.6).

### Routes

The list below is the router (`api/mod.rs`, `build()`), in registration order: 27 routes (1-23, 4b, 9b, 31 and 32), plus `GET /v1/metrics` as the 24th
only when `[api] metrics = true` (the default), the KAS price route (25) only when `[api] usd_price = true` (default false), the two logo routes (26, 27) only when `[logo_reports] enabled = true` (default false), and the two vote routes (29, 30) only when `[logo_votes] enabled = true` (default false). "Cost" is the rate-limit weight (section 5.2): `1` light, `H` heavy
(`heavy_route_cost`, default 5). "Cached" marks the reads kept in the response cache (section 5.6).

| # | Route | Section | Cost | Cached |
|---|---|---|---|---|
| 1 | `GET /v1/health` | [3.1](#31-get-v1health) | 1 | no |
| 2 | `GET /v1/health/ready` | [3.2](#32-get-v1healthready) | 1 | no |
| 3 | `GET /v1/tokens` | [3.4](#34-get-v1tokens) | 1 | yes |
| 4b | `GET /v1/tokens/{covenant_id}` | [3.4](#34-get-v1tokens) | 1 | no |
| 4 | `GET /v1/tokens/{covenant_id}/declaration` | [3.5](#35-get-v1tokenscovenant_iddeclaration) | 1 | no |
| 5 | `GET /v1/books/{token}` | [3.6](#36-get-v1bookstoken) | H | yes |
| 6 | `GET /v1/pairs` | [3.7](#37-pairs) | H | yes |
| 7 | `GET /v1/pairs/{base}/{quote}/book` | [3.7](#37-pairs) | H | yes |
| 8 | `GET /v1/pairs/{base}/{quote}/candles` | [3.7](#37-pairs) | H | yes |
| 9 | `GET /v1/pairs/{base}/{quote}/fills` | [3.7](#37-pairs) | H | no |
| 9b | `GET /v1/pairs/{base}/{quote}/orders` | [3.7](#37-pairs) | H | yes |
| 10 | `GET /v1/orders` | [3.8](#38-get-v1orders) | H | yes |
| 11 | `GET /v1/orders/{covenant_id}` | [3.9](#39-get-v1orderscovenant_id) | 1 | no |
| 12 | `GET /v1/orders/{covenant_id}/events` | [3.10](#310-get-v1orderscovenant_idevents) | 1 | no |
| 13 | `GET /v1/fills` | [3.11](#311-get-v1fills) | H | yes |
| 14 | `GET /v1/strays` | [3.12](#312-get-v1strays) | H | no |
| 15 | `GET /v1/token-events` | [3.13](#313-get-v1token-events) | H | no |
| 16 | `GET /v1/token-utxos` | [3.14](#314-get-v1token-utxos) | H | no |
| 17 | `GET /v1/trades/{token}` | [3.15](#315-get-v1tradestoken) | H | no |
| 18 | `GET /v1/candles/{token}` | [3.16](#316-get-v1candlestoken) | H | yes |
| 19 | `GET /v1/quotes/{token}` | [3.23](#323-get-v1quotestoken) | H | yes |
| 20 | `GET /v1/stats` | [3.21](#321-get-v1stats) | H | yes |
| 21 | `GET /v1/stats/{token}` | [3.17](#317-get-v1statstoken) | H | yes |
| 22 | `GET /v1/depth/{token}` | [3.18](#318-get-v1depthtoken) | H | yes |
| 23 | `GET /v1/ws` | [4](#4-websocket) | 1 (upgrade) | no |
| 24 | `GET /v1/metrics` (only with `metrics = true`) | [3.3](#33-get-v1metrics) | 1 | no |
| 25 | `GET /v1/price/kas-usd` (only with `[api] usd_price`) | [3.22](#322-get-v1pricekas-usd) | 1 | no (own cache) |
| 26 | `POST /v1/logo-reports` (only with `[logo_reports] enabled`) | [3.19](#319-post-v1logo-reports) | 1 | no |
| 27 | `GET /v1/logo-blocklist` (only with `[logo_reports] enabled`) | [3.20](#320-get-v1logo-blocklist) | 1 | no |
| 28 | `GET /v1/creator-locks?key=`, `?due=` | [3.24](#324-get-v1creator-lockskey) | H | no |
| 29 | `POST /v1/logo-votes` (only with `[logo_votes] enabled`) | [3.19b](#319b-post-and-get-v1logo-votes) | H | no |
| 30 | `GET /v1/logo-votes` (only with `[logo_votes] enabled`) | [3.19b](#319b-post-and-get-v1logo-votes) | 1 | no (own cache) |
| 31 | `GET /v1/txs/{txid}` | [3.25](#325-get-v1txstxid-and-get-v1txsids) | 1 | no |
| 32 | `GET /v1/txs?ids=` | [3.25](#325-get-v1txstxid-and-get-v1txsids) | H | no |

## 2. Conventions

### 2.1 Numbers and strings

Amounts do not fit a JavaScript number (a token supply can reach 2.9e18 base units), so **every sompi amount, price and every
token base-unit quantity is a decimal string**. Counts, scales, DAA scores, ids and timestamps are JSON numbers.

| Spelled as a decimal string | Fields (wherever they appear) |
|---|---|
| sompi | `value`, `cur_value`, `payout`, `price`, `quote`, `tip`, `budget_rate`, `reserve`, `start_price`, `end_price`, `current_price`, `quote_volume`, `quote_volume_24h`, `cum_quote`, `tip_kas`, `prefund`, `delivery_carrier`, the prices of candles/stats/depth/trades (`o`, `h`, `l`, `c`, `last`, `open_24h`, `high_24h`, `low_24h`, `best_bid`, `best_ask`, `mid`), `depth_2pct_quote`, `depth_2pct_bid_sompi`, `depth_2pct_ask_sompi`, `fees_paid`, `tips_paid`, `executor_income`, `miner_fees`, `executor_net`, `kas_locked` |
| token base units | `amount`, `amount_left`, `filled_amount`, `initial_amount`, `min_fill`, `volume`, `volume_24h`, `cum_amount`, `amount_a`, `amount_b`, `expected_amount`, `rpt_amount`, `rearm_amount`, `price_basis`, `quote_price_basis` (a count of base units) |
| pair price fractions | `price_num`, `price_den`, and `value`/`num`/`den` of a pair candle rate |
| order state | the 64-bit fields inside `state` / `placed_state` (the contract's own field names, e.g. `minFill`, `amountLeft`, `price`) |
| WebSocket `fill` frames | `price`, `amount`, `payout` (decimal strings; `price` and `payout` may be `null`) |

| Spelled as a JSON number | Fields |
|---|---|
| scales and decimals | `scale`, `market_scale`, `base_scale`, `quote_scale`, `a_scale`, `decimals`, `quote_decimals` |
| counts | `orders`, `open_asks`, `open_bids`, `trades`, `trades_24h`, `fills`, `pair_fills`, `spread_bps`, `change_24h_bps`, ... |
| chain positions | every `*_daa` field (`genesis.daa`, `current_daa`, `expiry_daa`, `created_daa`, `daa`, `node_daa`, `cursor_daa`, `daa_score`), `block_seq`, `last_block`, `index`, `out`, `confirmations` |
| ids and times | event/fill/trade `id`, `ts` and candle `t` (chain block time, unix **milliseconds**), `deadline` (unix **seconds**), `*_unix_ms`, `*_unix` |
| small codes | order `side` (1 sells the token, 2 buys it), `tif` (0 GTC/GTD, 1 IOC, 2 FOK), order `family` (a code), `owner_kind` |

**Prices are sompi per whole token** (`scale` base units of the order's token; a pair order's price is token B base units per
whole A). `scale` is `10^decimals` of the token, at most `10^9`. Market views (trades, candles, stats, depth) report prices per
`price_basis` base units, which is the token's standard scale when its decimals are known, else the scale of its first order; they
also carry `decimals` (`null` when unknown). The decimals of a token are, in this order: its verified KCC-23 declaration, its
registry entry, the default of its token program (a launchpad's convention: KaspaRocket 3, KForge 0; `default_decimals` of the program
profile), the same order the web app and `kob` (the command line) use. `GET /v1/tokens` names the source (`decimals_source`).

Fields marked "may be null" are present with value `null`; fields marked "omitted" are absent when they do not apply (section 7
lists the omitted ones).

### 2.2 Hex ids and keys

* Responses spell every id, hash and key as **lowercase hex**: covenant ids (also called token ids and order ids), template
  hashes, transaction ids, block hashes, the extension commitment, x-only public keys. Covenant ids, template hashes, txids and
  `cursor_hash` are 32 bytes (64 hex characters).
* Path and query parameters that name one of those (`{covenant_id}`, `{token}`, `{base}`, `{quote}`, `token=`) must be **exactly
  32 bytes of hex**; otherwise the answer is `400 bad_request` ("`<name>` must be 32 bytes of hex"). Upper or lower case and an
  optional `0x` prefix are accepted; the response is always lowercase.
* **`maker`** (`/v1/orders`, `/v1/strays`) is a maker's **64-hex x-only public key** (the `maker` field of an order). The code
  checks only that the value is non-empty, even-length hex: a shorter hex string is not rejected, it simply matches no order.
  A Kaspa address (`kaspa:...`, `kaspatest:...`) is not hex and gives `400` ("maker must be hex"); convert the address to its
  32-byte key first.
* **`owner`** of `/v1/token-utxos` is more permissive: 32-byte hex (a key or a covenant id) **or** a Kaspa P2PK address
  (section 3.14).

### 2.3 Paging

* `limit` is a positive integer. Omitted: the endpoint's default. Larger than the cap: **silently clamped** to the cap. Zero,
  negative or not an integer: `400` ("limit must be a positive integer"; for `/v1/depth` the parameter is `levels`, for
  `/v1/books` and `/v1/pairs/.../book` it is `depth`). The cap is `[api] max_page_size` (default 200) everywhere except
  `/v1/candles` and `/v1/pairs/.../candles`, whose `limit` is capped at 1500.
* Pages come back as `{"items": [...], "next_cursor": ...}` where `next_cursor` is `null` on the last page. A cursor is **opaque
  to clients**; the shapes below are descriptive.
* Unknown query parameters are ignored.

| Endpoint | Order | Continue with | `next_cursor` is |
|---|---|---|---|
| `/v1/orders` | newest first | `cursor=` | `<genesis block seq>:<covenant id>` of the last item (a short page of a status read: of the last order read) |
| `/v1/orders/{id}/events` | oldest first | `after=` (an event id) | id of the last event |
| `/v1/fills` | newest first (with `payer`: by block, then id) | `before=` (an event id; with `payer` `<block_seq>:<id>`) | id of the last fill; with `payer` `<block_seq>:<id>` of the last fill (a short page: of the last fill read) |
| `/v1/trades/{token}` | newest first | `before=` (a trade id) | id of the last trade |
| `/v1/pairs/{base}/{quote}/fills` | newest first | `before=` (a fill id) | id of the last fill |
| `/v1/pairs/{base}/{quote}/orders` | newest first | `cursor=` | `<genesis block seq>:<covenant id>` of the last item |
| `/v1/token-utxos` | oldest first | `cursor=` | `<created block seq>:<txid>:<index>` of the last item |
| `/v1/creator-locks` | oldest genesis first | `cursor=` | `<genesis block seq>:<covenant id>` of the last declaration read |
| `/v1/strays`, `/v1/token-events` | newest / oldest first | none: `{"items": [...]}` only | (no cursor; `limit` is the only control) |

`before=` and `after=` parse as 64-bit integers (`400` "before must be an integer").

### 2.4 Order status

`status` of an order (`OrderView.status`, and the `status=` filter of `/v1/orders`):

| Value | Meaning |
|---|---|
| `open` | Live, nothing filled yet. |
| `partial` | Live, something filled (a repeating entry that sold out stays `partial` with `amount_left` `"0"` until refunded or cancelled). |
| `filled` | Ended by a fill. |
| `cancelled` | Ended by a cancel. |
| `refunded` | Ended by a refund (soft expiry, idle, or a keeper). |
| `killed` | IOC / FOK: the unfilled rest was returned (by the same transaction or by a keeper). |
| `closed` | Ended by something the indexer could not classify, or closed by gap reconciliation; also a bid that an older covenant let a fill below its minimum end while it could still buy (closed, partly filled: the rest went back to the maker; the fill event's `detail.ended_short` is `true`). |
| `active` | **Filter only**: `open` or `partial`. Never a stored status. |

A filter value outside this list is `400` ("status must be one of open, partial, filled, cancelled, refunded, killed, closed,
active"). An order view whose state row does not exist reports `status: "unknown"`; that value is not filterable. `expired: true`
marks a live order past `expiry_daa` whose refund is pending.

### 2.5 Candle intervals

`interval` is one of `1m`, `5m`, `1h`, `1d` (default `5m`); anything else is `400` ("interval must be one of 1m, 5m, 1h, 1d").
A bucket starts at `floor(ts / interval) * interval` in UTC milliseconds. `from` and `to` are unix **milliseconds**, the window
is `[from, to)`, and `to` must be greater than `from`.

### 2.6 Confirmations and settlement

Orders, events, fills, trades, holdings and pair fills carry `confirmations` (the present DAA score minus the DAA of the chain
block, never negative) and `settled` (`confirmations >= settle_depth_daa`; `settle_depth_daa` is a top-level executor setting,
default 100, reported by `/v1/health`). Both are `null` / `false` while the store has no cursor. The present of every public
read (these, an auction's quote now, which orders a book takes as fillable or expired) is the store's own verified cursor
advanced by the wall clock since the cursor block's header at the network's DAA rate, at most 90 s of it ahead
(`reads::present_daa`, `PRESENT_AHEAD_MAX_SECS`): never the node's `virtual_daa_score`, which is a claim nothing verifies.
The `node_daa` of a book answer is that present. Consumers choose their
tier: tentative (any accepted event, may still reorg) or settled. Facilitators should default to settled
([ops/indexer.md](ops/indexer.md), section 5).

## 3. Endpoints

All examples use `$API` for the base URL (`https://kob-api-tn10.kaspa.ag` for the public testnet-10 server, `https://kob-api.kaspa.ag` for the public mainnet server, `http://127.0.0.1:8090` for your own) and `$TOKEN` / `$ORDER` for a 64-hex covenant id.
Hex values in the example responses are shown as `<hex32>` or `<hex>`; ids, DAA scores and amounts are illustrative.
"Abridged" means fields are left out for brevity; the field tables list what the code serialises.

### 3.1 `GET /v1/health`

The indexer's status. Always `200` while the process serves (including `ok: false`, `state: "gap"`); poll it, and use
`/v1/health/ready` for load balancers. No parameters. The counters are read on the light lane (never behind heavy reads).

```
curl -s $API/v1/health
```

```json
{
  "state": "following",
  "network": "testnet-10",
  "node_version": "<string>",
  "cursor_hash": "<hex32>",
  "cursor_daa": 123456789,
  "cursor_time_unix_ms": 1789999999800,
  "node_daa": 123456791,
  "last_error": null,
  "gap_reason": null,
  "last_poll_unix_ms": 1790000000000,
  "last_progress_unix_ms": 1790000000000,
  "reorgs_total": 3,
  "reverted_blocks_total": 5,
  "blocks_applied_total": 812345,
  "relevant_txs_total": 4210,
  "orders_total": 295,
  "records_next_n": 4210,
  "lag_blue": 0,
  "batch_window_blue": 600,
  "last_batch_blocks": 1,
  "last_batch_txs": 2,
  "last_batch_bytes": 1800,
  "last_fetch_ms": 12,
  "wire_bytes_total": 91000000,
  "txs_fetched_total": 100000,
  "vspc_timeouts_total": 0,
  "consecutive_failures": 0,
  "prefetch_windows": 0, "prefetch_in_flight": 0, "prefetch_bytes": 0, "prefetch_bytes_peak": 0,
  "prefetch_window_blocks": 0, "prefetch_discards_total": 0, "prefetch_oversize_total": 0,
  "lag_tolerance_daa": 300,
  "untrusted_windows_total": 0, "untrusted_blocks_total": 0, "confirmed_blocks_total": 0, "lies_total": 0,
  "authority_replaced_total": 0,
  "cross_checked": true,
  "chain_proof": { "enabled": true, "blocks_total": 0, "lane_proofs_total": 0, "merged_blocks_total": 0, "refused_total": 0, "cpu_us_per_block": 0.0 },
  "book_complete": true,
  "lean": false, "lean_orders_pruned_total": 0, "lean_rows_pruned_total": 0, "history_from": null,
  "roles": ["indexer"],
  "ok": true,
  "caught_up": true,
  "within_lag_tolerance": true,
  "lag_daa": 2,
  "lag_seconds": 0,
  "bytes_per_tx": 910,
  "alarms": [],
  "settle_depth_daa": 100,
  "min_order_value_sompi": "100000000",
  "counters": { "orders_total": 295, "orders_listed": 240, "orders_by_status": { "open": 12, "filled": 200, "cancelled": 83 },
                "rejects_total": 7, "fills_total": 270, "last_block_seq": 812345, "last_block_daa": 123456789,
                "first_event_ms": 1764547200000 },
  "version": "0.1.0",
  "commit": null,
  "payload_version": 4
}
```

The example is a store that follows a single node, with values made up for illustration (a store with several nodes also has
`nodes`; a catching-up or partial one has the omitted keys listed below).

Every key the handler returns:

**The build that answers**

| Key | Type | Meaning |
|---|---|---|
| `version` | string | The crate version of the running build, the release tag without the `v` (`0.1.0` is the first release; a build of an earlier commit says `0.0.0`; [ops/release.md](ops/release.md), section 7). |
| `commit` | string or `null` | The git commit the build was made from; `null` when the build did not set `KOB_GIT_COMMIT` (a plain `cargo build`). |
| `payload_version` | number | The `KOB1` payload version this build reads and writes ([spec/kob1-payload.md](spec/kob1-payload.md)); currently 4. |
| `template_generation` | string | The build's template generation: the first 16 hex digits of the blake3 hash of the template hashes of the order templates it pins, in order, followed by the hash of the automatic creator-lock template (KobLockAuto; since 2026-11-23). Two builds with the same generation fill the same orders and release the same locks; an executor whose generation differs from the release's misses the other's orders ([ops/release.md](ops/release.md), section 7). |
| `cancel_only_generations` | array of strings | The commits that retired the templates this build still serves in their cancel-only role, each once ([spec/template-retirement.md](spec/template-retirement.md)). |
| `newer_release_seen` | object or `null` | A KOB release newer than this build in use on chain: `{"version": "0.1.1", "first_seen_daa": number}`, reported once seen on at least 3 placements (distinct transactions) of at least 2 makers. Informational; anyone can raise it with such placements, so check a release against its tag and checksums. `null` when there is none. |

**Follower state**

| Key | Type | Meaning |
|---|---|---|
| `state` | string | `starting` (opening the database, connecting to the node), `catching_up` (applying batches: the window ended, or the cursor block is more than 10 s old by its verified time; the node's claimed position is not used), `following` (at the tip: the cursor block at most 10 s old, polling), `node_unavailable` (the node is unreachable, not synced or in a transitional IBD state; the cursor does not advance), `gap` (the stored chain cannot be continued from the node: downtime beyond the node's pruning; operator action needed; a node on another network is `node_unavailable`, [ops/indexer.md](ops/indexer.md) Part B 7.4; a lane proof out of the nodes' reach at a cursor older than the pruning depth is shown as `gap` too, asked again, and left by itself once a node serves it), `stopped` (halted, for example a record-log write failed or the chain authority lacks a call the indexer needs; `halt_reason` says why), `storage_error` (the database cannot be written or is corrupt; `last_error` says what to do). |
| `halt_reason` | string, **omitted** while it runs | Why the follower is halted or cannot write, as an alarm shows it; set in the states `stopped`, `gap` and `storage_error`. |
| `api_error` | string, **omitted** while it serves | Why the read API stopped serving (it could not keep its listener); `kobd --executor` exits on it. |
| `network` | string | The configured network (for example `testnet-10`). |
| `node_version` | string or `null` | The node's server version; `null` until the first successful contact. |
| `cursor_hash` | hex or `null` | The last applied chain block. |
| `cursor_daa` | number | DAA score of the cursor. |
| `cursor_time_unix_ms` | number or `null` | Header time (Unix ms) of the cursor's chain block, set by its miner, as verified: the proven header's, or with chain proofs off one that hashes to its block; `null` until a batch applied it or its header was read after a start. |
| `authority_pace` | object, **omitted** before the follower's first step | Whether the chain authority keeps up with real time, judged every second from the cursor block's header time and the local wall clock alone, during a step as well as after it (docs/ops/executor.md Part C, *Whether the chain authority keeps up*): `state` (`keeping_up`: the cursor block at most `tolerance_ms`, 90 s, old; `gaining`: older, and no period of 180 s (of the time the follower waits on the authority) has ended without the lag falling by 90 s; `failing`: one has, or after keeping up the authority spent more than 300 s of an hour above the tolerance, and the lag has not come within the tolerance since: the authority is handed over where there is another node; `unknown`: the cursor block's time is not known yet), `lag_ms` (the cursor block's age by the local wall clock when judged, negative when it is stamped ahead; `null` when unknown), `tolerance_ms`, `at_unix_ms` (when it was judged). |
| `chain_proofs_off` | bool | Chain proofs are off (`[chain_proof] enabled = false`): no batch is proven, and the cursor block's time is the node's word, checked only against the block's hash. |
| `node_daa` | number or `null` | The node's virtual DAA score at the last successful poll; `null` until known. |
| `last_error` | string or `null` | The last follower error (set while `node_unavailable`, cleared on progress). |
| `gap_reason` | string or `null` | Why the chain cannot be continued (set with `state = gap`). |
| `last_poll_unix_ms` | number | Wall time of the last poll. |
| `last_progress_unix_ms` | number | The last moment (judged every second) whose `authority_pace` was `keeping_up` or `gaining`. What the node says of its own position plays no part (`docs/ops/executor.md`, Part C). |
| `ok` | bool | `state` is `following` or `catching_up`, `stale` is false, `alarms` is empty **and** `authority_pace.state` is not `failing`. Note a catching-up store can be `ok` (`gaining`); read `lag_seconds` for how far behind it is. |
| `stale` | bool | `following` or `catching_up`, but no progress (`last_progress_unix_ms`) for 10 minutes: the follower hangs, or its chain authority has been `failing` that long (a lone node that holds the chain back, or a network that stands still: then about 14.5 minutes after its last chain block). A follower task that died is `stopped`, with `halt_reason`, and the process exits so that its supervisor restarts it. |
| `caught_up` | bool | `state = following` (the follower's last batch left its cursor block at most `caught_up_daa` / 10 s old by its verified time), the cursor block's time known, not `stale`, and `authority_pace` said `keeping_up` within the last 90 s (the cursor block at most 90 s old by the local clock, whatever the node says of its position). The matcher and keepers plan only against a caught-up store (or within the tolerance below). |
| `within_lag_tolerance` | bool | `caught_up`, or `following` / `catching_up` with the cursor block at most `lag_tolerance_daa` / 10 seconds old by its verified time (when the tolerance is above 0; the node's `node_daa` is not used), not `stale`, and the cursor block within 90 s by the local clock as for `caught_up`. What the matcher, keepers and maintenance gate on. |
| `lag_tolerance_daa` | number | The tolerance in DAA: `max_lag_secs` (default 30) times `daa_per_second` (10) = 300; 0 means strict (only `following`). |
| `lag_daa` | number or `null` | `node_daa` minus `cursor_daa` (not below 0); `null` while `node_daa` is unknown. The node's position is its own unverified claim: shown for information, it decides none of `ok`, `ready`, `stale`, `alarms` or `lag_seconds`. |
| `lag_seconds` | number or `null` | The age in seconds of the cursor's chain block by the local clock (`cursor_time_unix_ms`, the block's verified header time): the quantity the follower's progress rule judges. No node's claim enters it, so a node can neither hide the lag (a position just ahead of an old cursor) nor feign it (a position far ahead of a current cursor). `null` while the cursor block's time is unknown. A host clock that runs ahead shows that much lag. |
| `lag_blue` | number or `null` | Blue score between the cursor and the node's sink at the last request; `null` before it is measured. |
| `alarms` | array | One entry `{"lag_hours_at_least": h, "lag_seconds": s}` per configured threshold the lag has reached. Thresholds are the top-level `lag_alarm_hours` (default `[1, 6, 12, 24]`). Empty while `lag_seconds` is unknown. |
| `settle_depth_daa` | number | The depth (in DAA) at which a view counts as `settled`; default 100. |
| `min_order_value_sompi` | string | The smallest order this executor lists, in sompi as a decimal string (`[rules] min_order_value_sompi` of its config; default `"100000000"`, 1 KAS): the order's amount at its quote, a bid's escrow. A smaller order is indexed (status, cancel) but never listed (`unlisted_reason: "order_value_below_minimum"`), so it is in no book and never fills. The web app and the CLI (`kob place`, `kob replace`: `ORDER_VALUE_BELOW_MINIMUM`) warn below it. |
| `open_node_connections` | number | Connections this process holds open to Kaspa nodes now, of every client (the indexer's, the matcher's, the x402 facilitator's); one unused for 60 s is closed. Per node: `nodes[].open_connections`. Metric `kob_open_node_connections`. |

**Counters and totals** (all numbers)

| Key | Meaning |
|---|---|
| `reorgs_total`, `reverted_blocks_total`, `blocks_applied_total` | Chain reorganisations, reverted blocks and applied chain blocks since the process started. |
| `relevant_txs_total` | Transactions KOB cares about that were applied (they go to the record log). |
| `orders_total` | Orders indexed (the same figure as `counters.orders_total`). |
| `records_next_n` | Position of the next record-log entry; not advancing while `relevant_txs_total` grows means a record-log write failure. |
| `batch_window_blue` | The current batch window in blue score; `null` until measured. |
| `last_batch_blocks`, `last_batch_txs`, `last_batch_bytes`, `last_fetch_ms` | The last batch: chain blocks, accepted transactions, bytes on the wire, fetch time. |
| `wire_bytes_total`, `txs_fetched_total` | Bytes and accepted transactions fetched since the start. |
| `bytes_per_tx` | `wire_bytes_total / txs_fetched_total` (integer); `null` until a transaction was fetched. |
| `vspc_timeouts_total` | Chain-fetch requests that timed out (each split the batch). |
| `consecutive_failures` | Failed polls in a row; 0 after any progress. |
| `prefetch_windows`, `prefetch_in_flight`, `prefetch_bytes`, `prefetch_bytes_peak`, `prefetch_window_blocks`, `prefetch_discards_total`, `prefetch_oversize_total` | Parallel fetch: windows queued ahead of the cursor and in flight, their bytes now and at most, the current window in chain blocks, plans dropped because the chain moved, windows refused as oversize. |
| `untrusted_windows_total`, `untrusted_blocks_total`, `confirmed_blocks_total`, `lies_total` | Several nodes: windows and chain blocks fetched from a node other than the primary, how many were compared with the primary's copy before applying, and contradictions found. |
| `authority_replaced_total` | Chain authorities given up for a finding since the start: a public one (a resolver entry) judged useless, a disagreement that did not settle, or an answer that contradicted the store; and any authority whose chain requests kept failing while the cursor stalled (a named one hands its role to another node: `nodes[].promoted`). Not a lost connection. Metric `kob_indexer_authority_replaced_total`. |
| `cross_checked`, `cross_check_reason` | Whether a second node (a resolver pair) vouched for the last answer of the chain authority that was applied. `false` with the reason for a single node, and while no cross-checking node answers (the answers wait for one, then go on alone with the chain proofs). |
| `cross_check_alone` | bool: a cross-checking node is configured, but none answered for `cross_check.single_node_after_secs`, so the chain authority goes on alone, with the chain proofs only. Also `true` (with `cross_checked: true` and the reason) while the cross-checking node vouches for the ids but gave no copies of KOB transactions for that long: those copies apply on the chain proofs alone. It is also a node alarm. |
| `cross_check_alone_secs_total` | number | Seconds the chain authority went on alone (`cross_check_alone`) since the start (`kob_indexer_cross_check_alone_seconds_total`). |
| `chain_proof` | The chain proofs of every batch (`[chain_proof]`, docs/ops/executor.md Part C, *Node*): `enabled`, `blocks_total` (chain blocks that passed), `lane_proofs_total`, `merged_blocks_total` (fetched for signature scripts), `refused_total` and the last reason (`last_refusal`, omitted while none), `cpu_us_per_block` (the CPU time of the local checks per chain block, mean since the start), and `floor_headers` (the headers the difficulty floor's median is taken over now; 0 means the fixed network minimum only). Lane load (finding R9C1-H1; executor.md, *Lane load*): `lane_proofs_answered` and `lane_proof_failures` (lane-proof calls answered, and failed or timed out), `lane_budget` (the lanes one piece of a window takes now, from the measured call time, 64 to 4,096), `lanes_pending` (lane proofs still to fetch for the piece in progress; 0 when none), `user_lanes_proven_total` (user lanes proven because the window spent a tracked output on them; others are not proven, `docs/spec/indexer-lanes.md`), `impossible_user_lane_spends_total` (user-lane transactions ignored since the start because they cannot exist on chain: 0 on an honest node). Absent when off. |
| `lean`, `lean_orders_pruned_total`, `lean_rows_pruned_total` | Lean storage: whether it is on, and the closed orders / rows it deleted since the start. |
| `lean_over_cap`, `lean_prune_failures_total` | Whether a lean store was above its size cap (`lean_max_db_mb`) at the last pruning, and the lean pruning failures since the start. |
| `deep_reorgs_total` | Reorgs that removed chain blocks the store no longer holds (deeper than its reorg window), so their rows were not reverted. |
| `data_dir_free_bytes`, `db_bytes` | Free bytes on the data directory's file system and the size of the database (file and write-ahead log), measured about once a minute; **omitted** until measured or when the platform cannot tell. |
| `history_from` | number or null | A lean store's trade history is complete from this time (unix ms): the last event of the oldest closed order the store still holds that its pruning could delete (one without a live exit), else its oldest event; `null` for a full store (and an empty one). The pruning deletes closed orders oldest last activity first, with their fills, so trades, candles, 24 h figures and totals are whole from it on; before it, closed orders may be gone (live orders keep their own older events). A client labels older history as partial. |
| `roles` | What the process does, from `executor` (the matcher and the keepers of `kobd --executor` work on this store) and `indexer` (the store keeps the history and this API serves it): `["indexer"]` for `kobd --indexer`, `["executor"]` for `kobd --executor` (a lean store, `lean: true`), `["executor", "indexer"]` for `kobd --executor --indexer` (a full store). The metrics carry `kob_role{role="executor"|"indexer"}`. |
| `counters` | Object or `null` (`null` when the counter read failed; health never turns into an error for it): `orders_total`, `orders_listed`, `orders_by_status` (object status to count, statuses with 0 omitted), `rejects_total` (KOB1 payloads that produced no order), `fills_total`, `last_block_seq`, `last_block_daa`, `first_event_ms` (the block time of the oldest order event the store read from the chain, unix ms, `null` when it has read none: how far back its history goes), `prev_txs` and `prev_tx_bytes` (the transactions kept for `GET /v1/txs`, 3.25, and the bytes of their stored form; 0 on a lean store), `prev_txs_refused_total` (transactions not kept since the start because their fields did not hash to their id; 0 on an honest node). |

**History and gaps**

| Key | Type | Meaning |
|---|---|---|
| `book_complete` | bool | The store holds every order its node's history still showed when the store began. It does not say how far back that is: a store that began at a pruned node's pruning point is `true` and lacks everything older, open orders and token declarations included; compare `counters.first_event_ms`. `false` during a fast start (the history is being indexed into a second store; see `backfill`) and for good in a store that began after the oldest history (`start = "sink"` or a block hash, or a rebase past unread chain). |
| `history_from_daa` | number, **omitted** | Where this store's history begins when it does not begin at the node's pruning point; `0` when the start block's score was not known yet. Orders created before it are not in this store. Absent for a store that read the node's whole retained history. |
| `catch_up` | object, **omitted** | While `catching_up`: `{"rate_daa_per_sec": number, "eta_seconds": number or null}`, the pace over the last minute (chain moves at about 10 DAA per second) and the seconds until caught up (`null` while the lag does not shrink). Absent once following, and until two samples a second apart exist. |
| `backfill` | object, **omitted** | The fast start's full store, absent once the book is complete: `state` (follower state of the full store), `cursor_daa`, `lag_daa` / `lag_seconds` (or `null`), `rate_daa_per_sec` (or `null`), `eta_seconds` (or `null`), `tip_since_unix` (when the fast store started following), `gaps` (omitted when empty). |
| `gaps` | array, **omitted** when empty | Stretches of chain the store skipped on purpose since the start (the node pruned history before it was read), oldest first: `from_daa`, `to_daa`, `to_hash`, `at_unix`, `orders_closed` (outputs closed with reason `gap`), `orders_adopted`. Orders created inside a skipped stretch and still open are not in the store until their maker imports them ([ops/indexer.md](ops/indexer.md) 7.4, 7.5). |

**Nodes**

| Key | Type | Meaning |
|---|---|---|
| `nodes` | array, **omitted** with a single node | Per node: `url`, `node` (the host a resolver entry uses now; omitted otherwise), `replaced`, `promoted` (times it was made the chain authority because the authority's chain requests kept failing), `disagreements`, `tip_differs`, `role` (`primary`: the chain authority now, or `secondary`), `state` (`ok`, `backoff`, `benched` (no windows of transaction bodies for `bench_secs`: slow or failing; it still cross-checks and takes submissions), `dropped`, `cut`, `idle`), `fetch`, `submit`, `cross_check` (true for the node that has to confirm the authority's chain answers; false for the authority's own entry and for an `--extra-node`), `connections`, `open_connections` (connections of this process to that node open now, of every client: indexer, matcher, x402; `kob_indexer_node_open_connections`), `in_flight`, `windows_ok`, `windows_failed`, `blocks`, `txs`, `bytes`, `bytes_per_sec` (or `null`), `last_fetch_ms`, `timeouts`, `out_of_sync`, `lies`, `dropped_reason` (or `null`), `backoff_secs`, `last_error` (or `null`), `hedged` (its windows another node delivered first after it was late), `benched` (times benched), `bench_secs`, `bench_reason` (or `null`), `submits_ok`, `submits_failed`. Node host names are visible here and in `/v1/metrics`. |
| `node_source` | object, **omitted** without `[failover]` | The Indexer's node failover (`docs/ops/executor.md`, Part C, *Node failover*): `active` (`primary`: the configured node, `fallback`: the public pair), `primary` (scheme, host and port), `fallback` (`resolver`), `switches`, `last_switch_unix_ms` and `last_switch_reason` (omitted before the first switch), `settling` (the new source has not yet shown that its chain continues the cursor), `consecutive_failures`, `primary_probes_ok`, `refused` (answers refused right after a switch: a deep reorg or an unknown cursor), `last_refusal` (omitted while none). `nodes` then lists the nodes of the active source. |
| `node_alarms` | array of strings, **omitted** when empty | One `node: problem` string per alarm of a node named in the configuration: another network, no UTXO index, not synced for long, hanging, behind the other node, contradicting it, chain requests that keep failing, or a call the indexer needs that it lacks (docs/ops/executor.md Part C, *Node*). A public node is replaced instead (`nodes[].cut_reason`). |

**Executor**

| Key | Type | Meaning |
|---|---|---|
| `executor` | object, **omitted** for `kobd --indexer` | The Executor of this process (`kobd --executor`), written after each step; amounts are decimal strings of sompi: `funds_sompi` and `spendable_sompi` (or `null`: not read yet, or hidden), `funds_hidden` (omitted when false; true when the API is reachable from other hosts and `api.executor_funds` is off, the default), `low_funds`, `low_funds_threshold_sompi` (`--low-funds-kas`), `paused`, `dry_run`, `pending`, `oldest_pending_seconds`, `submitted_total`, `finalized_total`, `dropped_total` (refused at a check, or lost a race), `rejected_total`, `held_coins` (funding coins a mempool transaction this process does not track spends), `last_submit_unix` (or `null`), `last_step_unix`, `last_tick_error` (or `null`), `clock_skew_seconds` (local minus the newest chain block's timestamp, or `null`), `clock_alarm` (skew beyond 30 s: day orders near their deadline are not filled), `restarts`, `journal_entries` (transactions a restart resends). Visible to whoever can reach this API. |

Fields that can be `null`: `node_version`, `cursor_hash`, `node_daa`, `last_error`, `gap_reason`, `lag_daa`, `lag_seconds`,
`lag_blue`, `batch_window_blue`, `bytes_per_tx`, `commit`, `counters`, `newer_release_seen`. Fields that are omitted when not applicable:
`history_from_daa`, `catch_up`, `backfill`, `gaps`, `nodes`, `cross_check_reason`, `chain_proof`, `node_source`, `node_alarms`,
`halt_reason`, `api_error`, `data_dir_free_bytes`, `db_bytes`, `executor`.

### 3.2 `GET /v1/health/ready`

A load-balancer probe. No parameters. Body: `{"ready": bool, "reason": string, "state": string, "lag_seconds": number or null}`.

| Status | `reason` | When |
|---|---|---|
| `200` | `ok` | `state` is `following` or `catching_up`, `lag_seconds` is known, and the lag is below the smallest `lag_alarm_hours` threshold (default 1 hour; with no thresholds configured the lag check is skipped). |
| `503` | `no progress for 10 minutes` | `following` / `catching_up` but `stale`. |
| `503` | `the chain authority does not keep up with real time` | `following` / `catching_up` but `authority_pace.state` is `failing`. |
| `503` | `the cursor block's time is not known yet` | `following` / `catching_up` but `lag_seconds` is `null` (the cursor block's time is learnt at the first step). |
| `503` | `indexer lag above the first alarm threshold` | `following` / `catching_up` with `lag_seconds` at or above the smallest threshold times 3600. |
| `503` | `indexer is not following the chain` | any other state (`starting`, `node_unavailable`, `gap`, `stopped`). |

`200` is not "caught up": a store that is catching up with under an hour of lag is `ready`. For "caught up" read
`caught_up` / `state = following` of `/v1/health`.

### 3.3 `GET /v1/metrics`

Registered only when `[api] metrics = true` (the default); with `metrics = false` the path is an ordinary `404 not_found`. The
follower's state in the Prometheus text format (`# HELP` / `# TYPE` / sample lines, `kob_indexer_*` names such as
`kob_indexer_caught_up`, `kob_indexer_lag_daa`, `kob_indexer_book_complete`), with the same numbers as `/v1/health`; the
store counters `kob_indexer_prev_txs` and `kob_indexer_prev_tx_bytes` (3.25) are the `counters` of `/v1/health`. With several
nodes it adds per-node series labelled by node URL and role. The route is public like the rest of `/v1/`; set `metrics = false`
on a listener the public reaches ([ops/chart-server.md](ops/chart-server.md), section 2). The public servers
`https://kob-api-tn10.kaspa.ag` and `https://kob-api.kaspa.ag` block it by design (`404`).

### 3.4 `GET /v1/tokens`

Tokens the indexer lists: the registry/allowlist entries plus, when a program allowlist is loaded, every token of a supported
program that an order placement named, **paged**. Cached per page. Response `{"tokens": [TokenView], "truncated": bool,
"next_cursor": string | null}`.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `cursor` | string | none | The previous `next_cursor` (opaque). `400` "invalid cursor" if malformed. |
| `limit` | integer | 2000 | Open tokens a page holds, at most 2000 (the registry's tokens come on the first page besides). |

The first page has the registry's tokens, then the open tokens in four runs: the tokens the chain proves (a holding of the
token exists) that have market presence, the most first (the KAS of their fillable fixed-price bids: what anyone holding the
token can take now); the other tokens the chain proves, oldest first; the tokens only placements name, by covenant id; the
tokens only listed orders name (imported history). A page ends at `limit` tokens or at its budget of work, and then carries
`next_cursor` (`truncated` is true exactly then): following it reads every token, each once, so a cut is never a dead end.
A token not in the list yet (just created, with no presence, behind other tokens) is read by its id below.

**`GET /v1/tokens/{covenant_id}`**: the one token's `TokenView`, as the list gives it, whether or not the list's cut reaches
it (a registry token, or an open token the chain proves or placements name). `404 not_found` ("unknown token") for a token
the list would never hold, `400` for an id that is not 32 bytes of hex. A few index seeks on the light lane, uncached. It is
the route for a token that is not in the list yet: a token just created, which its creator and anyone with the id read here.

```
curl -s $API/v1/tokens
```

```json
{ "tokens": [ {
    "ticker": "KRON", "covenant_id": "<hex32>", "template_hash": "<hex32>", "extension_commitment": "<hex32>",
    "family": "kcc20", "decimals": 3, "decimals_source": "registry", "scale": 1000, "market_scale": null,
    "registry": { "source": "file:tokens.json", "sha256": "<hex32>" },
    "genesis_verified": null, "warnings": ["genesis_unverified"], "powers": [], "template_id": "kcc20-ref-3x3",
    "open_asks": 4, "open_bids": 3, "declaration": true
} ], "truncated": false }
```

| Field | Type | Meaning |
|---|---|---|
| `ticker` | string | The registry ticker; empty string for a token without a registry entry (identify tokens by covenant id plus template hash; tickers collide). |
| `covenant_id` | hex | The token's covenant id (its identity). |
| `template_hash`, `template_id` | hex / string, may be null | The token program's hash and registry id. |
| `extension_commitment` | hex, may be null | KCC-20 extension commitment. Without an entry: the one the token's holdings prove, else the one commitment its order placements named; `null` when they named several or none. A KCC-20 order that names another commitment than the proven one is not listed (`extension_not_proven`): no holder could deliver to it. |
| `family` | `"kcc20"`, `"kron"` or null | The token's program family. |
| `decimals` | number or null | The token's decimals: its verified KCC-23 declaration, else its registry entry, else the default of its token program (KaspaRocket 3); `null` when none of them says. |
| `decimals_source` | `"declaration"`, `"registry"`, `"program"`, **omitted** | Where `decimals` come from; omitted with `decimals: null`. |
| `scale` | number or null | The standard scale `10^decimals` (at most `10^9`) of a registry entry that has `decimals`; `null` otherwise. A token whose decimals are derived (a declaration, a program default) lists only orders at `10^min(decimals, 9)` too (reason `non_standard_scale` otherwise), so its market scale is that one. |
| `market_scale` | number or null | Only for a token without any `decimals`: the scale of its earliest listed order (among its 16 oldest orders; the earliest order when none of them was listed), which stays the market's scale; `null` otherwise (a token with `decimals` has its scale from them). |
| `program_ambiguous`, `candidate_templates` | `true`, array of hex; **omitted** | Present only when order placements name more than one strict-list program for the covenant id. The indexer holds no token output to tell which is the token's, so it names none: `template_hash`, `template_id`, `family` and `extension_commitment` are `null` and `candidate_templates` lists the claims. A client proves the program from a token output the node confirms, or does not trade the token. |
| `registry` | object or null | The registry document the facts come from: `source` (`file:<file name>` without its directories, or `embedded:registry/tokens.json`) and `sha256` of its exact bytes. The operator's copy, not chain data. |
| `genesis_verified` | bool or null | The registry's fact: every genesis output was checked against the pinned program; `null` when it does not say. |
| `warnings` | array of string | Derived from facts: `genesis_unverified` (unless `genesis_verified` is true), `live_mint_authority` (a genesis record lists a live mint authority; supply can still grow). Show them. |
| `powers` | array of string | Capabilities of the program that reach balances or supply (`freeze`, `seize`, `blacklist`, `mint-authority`, ...). |
| `open_asks`, `open_bids` | number | Listed live asks / bids that the KAS book shows by default (section 3.6: no dust), at most 1,400 (its bounds). |
| `declaration` | `true`, **omitted** | Present only when the indexer holds a verified KCC-23 declaration for the token. |

KOB makes no per-token judgement: there is no standing or "official" flag.

### 3.5 `GET /v1/tokens/{covenant_id}/declaration`

The token's KCC-23 launch proof (`kob-kcc23-proof/1`): the preparation and genesis transactions in the fields their ids commit
to. The indexer keeps a proof only after verifying it, and a client verifies it again: an indexer can withhold a declaration,
never forge one. The stored JSON is served as it is (`application/json`). Up to two primary-key lookups on the light lane. Field detail
and capture rules: [ops/indexer.md](ops/indexer.md), section 5 (table row for this route) and
[spec/token-metadata.md](spec/token-metadata.md).

| Status | When |
|---|---|
| `200` | the indexer holds a declaration for the id |
| `400` | `covenant_id` is not 32 bytes of hex ("covenant_id must be 32 bytes of hex") |
| `404` | none held ("no KCC-23 declaration for this covenant id") |

```
curl -s $API/v1/tokens/$TOKEN/declaration
```

```json
{ "format": "kob-kcc23-proof/1", "covenantId": "<hex32>", "preparation": { "...": "..." }, "genesis": { "...": "..." } }
```

### 3.6 `GET /v1/books/{token}`

The KAS book of a token (pair orders are in no KAS book). Asks ascending, bids descending by **price per base unit**
(`price / scale`). Only orders a conforming matcher may fill now are listed: live (`open`/`partial`), listed, with their exact
custody for asks, not flagged `possibly_frozen`, and active at the node's DAA score (not before `activeFrom`, not past the soft
expiry, not idle 90 days, a day order not past its deadline). The book is **resting liquidity**, as the pair books are: an IOC /
FOK order (`tif` 1 / 2: market, IOC and FOK takers) is a taker in flight, filled or killed, and never in it; a TWAP / DCA order
(`interval` > 0) is in it only once its next slice is due (its UTXO `interval` DAA old), for that one slice (`maxFill`); an
auction (a decaying ask, a rising bid, an armed stop entry) is at its quote at the node's DAA score, not its limit. Others stay
visible in `/v1/orders`. `/v1/depth` and the touch, depth and order counts of `/v1/stats/{token}` read this same book. Cached.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `depth` | integer | 20 | Rows per side, at most `max_page_size`. |
| `aggregate` | `true`/`1`/`false`/`0` | `true` | `true`: price levels; `false`: individual orders. Anything else: `400` "aggregate must be true or false". |
| `include_dust` | `true`/`1`/`false`/`0` | `false` | `true`: the dust orders too, each order or all-dust level marked `"dust": true`. |

**Dust.** An order is dust when one fill can take less than half the listing minimum (`min_order_value_sompi` / 2,
0.5 KAS by default) of real value from it now: what the matcher's own fill rules let one transaction take, at the order's
least favourable quote in its window (a decaying ask at its floor). Dust stays listed and fillable, but the book leaves it out
unless `include_dust=true`, so no client needs a dust rule of its own; `dust_orders` (number, omitted when 0, at most 1,400 a
side) says how many dust orders a taker could fill now, left out or held. `truncated` never comes from dust alone. An order
no single fill can take (its tip above its price, a minimum fill above its maximum fill, a fill whose outputs KIP-9 refuses)
is not in the book at all. The amounts are at most what one fill can take (`fillable_now`), and an order's worth is the least of
what it offers at either end of its window (a decaying ask at its floor, a rising bid at its first quote). A TWAP or DCA order
whose slice is worth less than the line, and a bid whose escrow is mostly its delivery carrier, are dust from the start: they
are filled by executors but shown only with `include_dust=true`. A curve shows its whole depth as the sequence of its successive smallest valid fills:
the smallest fill a taker can make now at the mean price it pays (the curve is ranked there), then the smallest fill of
what that leaves, and so on to the end of its table. An ordinary curve shows every remaining level at its own price; a
minimum fill that bundles levels shows as one level at its mean price. A shown price is never below an earlier one.

```
curl -s "$API/v1/books/$TOKEN?depth=5"
```

```json
{ "token": "<hex32>", "aggregated": true, "node_daa": 1000,
  "asks": [ { "price": "250000", "amount": "11000", "amount_estimated": false, "orders": 2, "scale": 1000 } ],
  "bids": [ { "price": "240000", "amount": "50000", "amount_estimated": true, "orders": 1, "scale": 1000 } ] }
```

Aggregated level: `price` (sompi per whole token: the orders' quote now), `amount` (base units summed in 128 bits; a bid's amount is
its buying power, an upper bound; a TWAP order's, its one slice), `amount_estimated` (true when any order at the level has no exact remaining amount), `orders` (number), `scale`
(number). Levels group by `(price, scale)`; the listed orders of a token with `decimals` all share its scale, but a token
without `decimals` may have several, and then equal `price / scale` can appear as two rows. `node_daa` is a number or `null`.

With `aggregate=false`, each of `asks` / `bids` is an array of the same orders, best `quote` first: `covenant_id`, `contract`, `maker` (hex or null), `price`
(the limit; an auction's start), `quote` (the price at the node's DAA score), `auction` (object or null: `kind` `decay`, `rise`,
`stop` or `entry` (pair kinds `pair_*`), `origin_daa`, `start_price`, `end_price`, `current_price`, `elapsed_daa`, `complete`),
`tip`, `min_fill`, `scale`, `amount_left`, `fillable_now`, `amount_estimated`, `status`, `cur_value`, `expiry_daa`, `expired`, `deadline`
(unix seconds or null), `deadline_passed`, `genesis_daa`, `confirmations`, `settled`. `fillable_now` (string or null, base units like
`amount_left`) is what a taker can fill from the order now: a TWAP or DCA order's one slice, `min(amount_left, maxFill)`, as its
aggregated level counts it; an if-done entry's, at most what its order UTXO funds after its carriers; for any other order it equals `amount_left`. An order is listed only while it can be filled (a TWAP order
once its next slice is due), so it is never `"0"` in the book. Sum `fillable_now`, not `amount_left`, for the depth a taker can reach.

A `KobCurveAsk` is in the book as its remaining levels, each at its own price with its own size (base units left in it), so its
amount counts once: an aggregated level counts it as one of its `orders`; with `aggregate=false` it is one row per level, all
with its `covenant_id` and `curve_level` (the table index, omitted for other orders), `price` and `quote` the level's price and
`amount_left` and `fillable_now` the level's size. A curve is never idle (it has no refund).

**Cap (finding R4C2-2).** A side is read only from its orders a taker can fill now, best first by price per base unit (a curve by its
current level's price): at most 1,000 with a fixed quote (`BOOK_ORDERS_MAX`), and apart at most 200 auctions (a decaying ask, a
rising bid, an armed entry: their limit is not their quote, so they are ranked apart and cannot take the places of the others) and
at most 200 orders that became fillable after the indexer's last commit (`BOOK_MOVING_MAX`). An order that cannot be filled now
(not active yet, a TWAP or DCA slice not open yet, expired, idle 90 days, past its day-order deadline, an IOC or FOK taker, no
exact custody, possibly frozen, a curve sold out) takes no place: the indexer keeps the window in which each order can be filled
and the read never sees the others. A side of more is cut, and `truncated: true` (sent only then) says so. A smaller book is read
whole, as before. `/v1/depth` (`truncated`), `/v1/stats/{token}` (`book_truncated`), the counts of `/v1/tokens` (at most 1,400 a
side) and the KAS route of a pair book read the same rows.

### 3.7 Pairs

A pair `base/quote` (two token covenant ids) is **oriented**: its pair orders are those whose base token A is `base` and quote
token B is `quote`; an order of B/A is in the B/A views and never inverted into these. `base == quote` is `400`
("base and quote must be different tokens"). Details and the pricing rules (resting liquidity only, rounding): 
[ops/indexer.md](ops/indexer.md), section 5.4. All four routes are heavy; the pair list and the pair book are cached
(section 5.6), the pair candles and fills are not.

**`GET /v1/pairs?token=`** returns a JSON **array** (not an object; its shape is unchanged) of pairs with at least one listed live pair order, from the oldest 20,000 fillable pair orders (of the token, as base and as quote). When that scan reached its cap the answer carries the header **`x-kob-truncated: 1`**: pairs whose orders all came later may be missing (a pair's own book and orders routes answer whatever the list holds). The CDN keeps the header with the cached answer. Sorted by
(base, quote). `token` (hex32, optional) keeps pairs naming it as base or quote. The counts come from at most the oldest 20,000
listed live pair orders that are active, not expired and not past their deadline; the list has no flag for that bound.

```json
[ { "base": "<hex32>", "quote": "<hex32>", "direct_asks": 1, "direct_bids": 0, "entry_asks": 0, "entry_bids": 1, "conditionals": 2 } ]
```

**`GET /v1/pairs/{base}/{quote}/book?depth=`** (`depth` default 20, at most `max_page_size`; an unknown pair is an empty book).

```json
{ "base": "<hex32>", "quote": "<hex32>", "daa_score": 123,
  "asks": [ { "source": "direct", "price_num": "1", "price_den": "1", "amount": "10000", "orders": 1 } ],
  "bids": [ { "source": "route",  "price_num": "2601", "price_den": "1999", "amount": "3074", "orders": 2 } ],
  "orders_truncated": false }
```

`source` is `direct` (a `KobPair`), `entry` (a `KobIfdPair` resting at its limit) or `route` (an implied quote of one transaction
through the two KAS books; indicative). The price of a level is `price_num / price_den` quote base units per base base unit;
`amount` is base-token base units; `orders` is a number. `asks` are ways to buy base with quote, ascending; `bids` ways to sell,
descending. `daa_score` (number) is the DAA score the quotes are evaluated at (the node's, else the cursor's).
The direct and entry levels come from the oldest 2,000 pair orders that rest at a level, found among at most 20,000 candidates:
the oldest pair orders of the pair a taker can fill now, then at most 200 that became fillable after the indexer's last commit
(the read takes 20,001 of the first kind only to know whether more are there). An order not active yet, expired, past its
deadline, between TWAP slices, an unarmed entry, without its exact custody, with nothing left or unable to fund one fill from its
custody and KAS takes no place (findings R4C2-2, R5A-1). A level's amount is at most what one fill can take from the order now.
`orders_truncated` (bool) is true when a bound cut them, so newer resting orders may be missing. `route_truncated` (bool, sent
only when true) says that a KAS leg of the route was read in part (its book holds more fillable orders than one read takes), so
a better route level may be missing.

**`GET /v1/pairs/{base}/{quote}/candles?interval=&from=&to=&limit=`** answers `404 not_found` at once for a token no order
names (as its token or as a pair's quote), before any read. It takes the parameters of `/v1/candles/{token}`
(section 3.16: `interval` default `5m`, `limit` default 500, at most 1500). The candles are **derived from the two KAS series**,
never from pair fills.

```json
{ "base": "<hex32>", "quote": "<hex32>", "interval": "1h", "price_basis": "1000", "quote_price_basis": "1000",
  "decimals": 3, "quote_decimals": 3, "price_source": "kas_books",
  "items": [ { "t": 1790000000000,
               "o": { "value": "2153", "num": "28000", "den": "13" }, "h": { "...": "..." }, "l": { "...": "..." }, "c": { "...": "..." },
               "a_traded": true, "b_traded": false, "pair_volume_a": "4000", "pair_volume_b": "4000", "pair_fills": 1 } ] }
```

A rate is B base units per `price_basis` base units of A: `num / den` the exact reduced fraction, `value` its floor.
`a_traded` / `b_traded` say which side traded in KAS in the bucket (the other side carries its last close forward). `h` and `l`
are the bounds the two series allow, not observed trades. `pair_volume_*` and `pair_fills` are the pair-order fills of the bucket, each transaction once: a netting fill (an ask and a bid of the pair filling each other) is one trade though both orders record it (its larger side's amounts; `pair_fills` counts transactions). They are every fill of the bucket: the indexer keeps them per pair and bucket as the fills are written and reverted, so a long window is never cut.

**`GET /v1/pairs/{base}/{quote}/fills?limit=&before=`** (`limit` default 50, at most `max_page_size`; `before` a fill id):

```json
{ "base": "<hex32>", "quote": "<hex32>",
  "volume_24h": { "amount_a": "4000", "amount_b": "4000", "fills": 1, "window_truncated": false },
  "items": [ { "id": 7, "txid": "<hex32>", "ts": 1790000000000, "daa": 123, "order": "<hex32>", "contract": "KobPair", "side": "ask",
               "amount_a": "4000", "amount_b": "4000", "price": "1000", "price_num": "1", "price_den": "1", "a_scale": 1000,
               "tip_kas": "40000", "counterparty": "route", "price_source": "none", "confirmations": 12, "settled": false } ],
  "next_cursor": null }
```

`side` is `ask` (the order sold A) or `bid`. `counterparty` is `route`, `netting` or `inventory`. `price_source` is always `none`:
a pair fill is volume only and never sets a price. `volume_24h` counts each transaction once like the candles (a netting fill is one, `fills` counts transactions) and covers the 24 hours ending at the newer of the newest chain block
time the indexer has recorded and its wall clock (as `/v1/stats/{token}`); `window_truncated` is true when the day held more than 20,000 pair-fill rows and the figures cover the newest ones (whole transactions only). `amount_b`, `price`, `price_num`, `price_den`, `tip_kas` may be null.

**`GET /v1/pairs/{base}/{quote}/orders?limit=&cursor=`** (`limit` default 50, at most `max_page_size`; `cursor` as `/v1/orders`):
the listed live orders of the pair (base A, quote B, as the pair book reads them; an unlisted order, which no executor fills, is only in `GET /v1/orders?maker=` and in `?maker=` below), newest first, keyset paged. It reads only the
pair's own live rows (`pair_live`), whatever other orders either token has: fillable or not yet, past their window, not
fillable as they stand, past a day-order deadline. Each item is the order view of `GET /v1/orders` (section 3.8); an order
under a template this build does not pin is left out. The reverse direction is the same route with the tokens swapped.
Response `{"items": [OrderView], "next_cursor": "<block>:<covenant id>" | null}`. Cached (S, keyed by the pair, `maker`, `cursor` and
`limit`). `400` when `base == quote`, an id is not 32 bytes of hex or the cursor is invalid.

With **`maker=<32-byte x-only public key, hex>`** the same route lists that maker's own live orders of the pair, listed or not:
status `open` or `partial`, whatever the book makes of them (a self-trade check needs every order of the maker a new order of his
could meet, and an unlisted one can still be taken directly). The response shape is the same; newest first, the same cursor. It
reads only the maker's orders of the pair (index `orders_maker_pair_genesis`), at most 10,000 of them a page (ended ones
included: a short page then carries the cursor). One direction per call: for both, ask `{a}/{b}` and `{b}/{a}`.

### 3.8 `GET /v1/orders`

Orders, **newest first** (by genesis block, then covenant id), keyset paged. Every filter is optional; with none, the call lists
every order, 50 per page by default. A pair order is listed under both of its tokens. Orders under a template this build does
not pin are never listed.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `maker` | hex | none | The maker's 64-hex x-only key (section 2.2). `400` "maker must be hex" if it is not hex. |
| `token` | hex32 | none | Token covenant id (also matches a pair order's quote token). |
| `status` | enum | none | Section 2.4 (including the `active` alias). `400` otherwise. |
| `limit` | integer | 50 | Page size, at most `max_page_size`. |
| `cursor` | string | none | The previous `next_cursor`. `400` "invalid cursor" if malformed. |

A `maker=` list adds `custody` and `strays` to its live orders (the single-order lookups' fields), so a wallet can show and
cancel without a second call per order.

```
curl -s "$API/v1/orders?maker=$MAKER&status=active&limit=20"
curl -s "$API/v1/orders?cursor=812345:$ORDER"
```

```json
{ "items": [ { "covenant_id": "<hex32>", "contract": "KobAsk", "status": "partial", "...": "(OrderView, section 3.9)" } ],
  "next_cursor": "812340:<hex32>" }
```

**What a call costs.** The unfiltered list reads one page in index order (`(genesis_block, covenant_id)` is the whole sort
order), so its cost grows with the page asked for, not with the store ([ops/indexer.md](ops/indexer.md), section 5.5). The
combinations that read more than a page are `maker` + `token`, and a `status` that many orders have combined with a `maker` or
`token` that has none of them (the read walks that maker's or token's orders to find the page); a status few orders have
(`active`, `open`, `partial`) is read from the live set instead. A status read in history order reads at most 10,000 orders of the
history per call: a page that reaches that budget may hold fewer than `limit` items (even none) and still carries a
`next_cursor`; keep following it until it is absent. Prefer `status=active` plus a `maker` or `token` for "my live
orders". Any route answers `504 timeout` when a read outlasts `request_timeout_ms`.

### 3.9 `GET /v1/orders/{covenant_id}`

One order. `404 not_found` ("unknown covenant id") when the id is unknown **or** its template is neither one this build pins
nor one of its cancel-only table ([spec/template-retirement.md](spec/template-retirement.md)); `400` when the id is not 32
bytes of hex. Light lane. The single-order view adds `children`, `custody` and `strays`. An order under a retired template of
the cancel-only table is served with `"cancel_only": true` (its `template_hash` is the retired one): only its maker's cancel is
built for it; no list includes it.

```
curl -s $API/v1/orders/$ORDER
```

```json
{ "covenant_id": "<hex32>", "contract": "KobAsk", "template_hash": "<hex32>", "family": 1, "side": 1, "maker": "<hex32>",
  "token": "<hex32>", "token_template_hash": "<hex32>", "extension_commitment": "<hex32>",
  "scale": 1000, "min_fill": "1000", "price": "250000", "tip": "0", "tif": 0, "expiry_daa": 99999999, "active_from": 0,
  "in_book": true, "budget_rate": null, "reserve": null, "initial_amount": "10000",
  "listed": true, "unlisted_reason": null, "origin": "<string>", "parent": null,
  "genesis": { "txid": "<hex32>", "out": 0, "block_seq": 2, "daa": 800, "confirmations": 200, "settled": true },
  "status": "partial", "filled_amount": "6000", "amount_left": "4000", "amount_estimated": false,
  "current": { "txid": "<hex32>", "index": 0, "value": "123456789012" }, "state_known": true,
  "state": { "kind": "KobAsk", "state": { "maker": "<hex32>", "scale": "1000", "price": "250000", "amountLeft": "4000", "...": "..." } },
  "current_daa": 990, "deadline": null, "deadline_passed": false, "refund_due_daa": 90000990, "kill_daa": null,
  "auction": null, "quote": "250000", "repeat": null,
  "custody": { "expected_amount": "4000", "utxo": { "txid": "<hex32>", "index": 1, "token": "<hex32>", "owner": "<hex32>",
               "amount": "4000", "value": "100000000", "role": "custody", "created_daa": 990, "spent": false, "spent_txid": null,
               "confirmations": 10, "settled": false }, "ok": true },
  "strays": [], "last_block": 9, "last_daa": 990, "confirmations": 10, "settled": false, "expired": false,
  "possibly_frozen": false, "possibly_frozen_basis": null, "children": ["<hex32>"], "warnings": ["genesis_unverified"] }
```

| Field | Type | Meaning |
|---|---|---|
| `covenant_id`, `contract`, `template_hash` | hex / string / hex | Identity and kind (`KobAsk`, `KobBid`, `KobCondAsk`, `KobIfdBid`, `KobPair`, ... and the `...Kron` kinds); see [spec/order-types.md](spec/order-types.md). |
| `family` | number | Family code of the order's token program (1 kcc20, 2 kron). |
| `side` | number | 1 sells the token, 2 buys it. |
| `maker`, `token`, `token_template_hash`, `extension_commitment` | hex, may be null | Maker key, token and its program, extension commitment. For a pair order `token` is the base token A. |
| `scale` | number or null | Base units per whole token (price denominator). |
| `min_fill`, `price`, `tip`, `budget_rate`, `reserve`, `initial_amount` | string, may be null | Terms. `price` is `null` for the conditional kinds and pair orders; `initial_amount` is `null` for a bid (its quantity is its escrow). |
| `tif`, `expiry_daa`, `active_from` | number, may be null | Time in force (0 GTC/GTD, 1 IOC, 2 FOK), soft expiry, activation DAA. |
| `in_book` | bool | Eligible for the KAS book (false for pair orders). |
| `listed`, `unlisted_reason` | bool, string or null | Whether the indexer lists the order and why not (`non_standard_scale`, `order_value_below_minimum`, `token_not_allowlisted`, `bad_state:...`, among others). Unlisted orders are indexed (status, cancel) but are in no book. |
| `origin`, `parent` | string, hex or null | How the order came to be and, for an if-done exit, its parent entry. |
| `genesis` | object | `txid`, `out`, `block_seq`, `daa`, `confirmations`, `settled`. |
| `status` | string | Section 2.4. |
| `filled_amount`, `amount_left`, `amount_estimated` | string, string or null, bool | Base units filled and left (a bid's `amount_left` is its buying power, an upper bound; `amount_estimated` flags that). |
| `current`, `state_known` | object or null, bool | The current outpoint `{txid, index, value}` and whether its state is proven. |
| `state` | object or null | The decoded current state `{"kind", "state"}` with the contract's field names, 64-bit fields as strings. |
| `placed_state` | object, **omitted** | For an order without a current state: its placement state, so its type and terms can still be shown. Never the basis of a spend. |
| `lane_end` | object, **omitted** | A closed order that a transaction on a KIP-21 user lane spent (`docs/spec/indexer-lanes.md`): `reason` (`spent_on_other_lane`), `txid` (the spending transaction), `lane` (its 4 namespace bytes, hex), `note`, and `remainder`: every output of that transaction under the order's covenant id, `{txid, index, value, amount_left, state}` (`state`: the remainder's encoded state when proven from its script, else null). The maker imports it (`kobd db import-orders`) or finds and cancels it with `kob recover --amount-left`. On the single-order view and on a `maker=` list only. |
| `current_daa` | number or null | DAA of the block that created the current UTXO. |
| `deadline`, `deadline_passed` | number or null, bool | Day orders: unix seconds after which conforming matchers do not fill. |
| `refund_due_daa`, `kill_daa` | number or null | From this DAA anyone may refund; for IOC/FOK the kill time. |
| `auction`, `quote` | object or null, string or null | An auction in progress (decay, rise, armed stop leg or entry) and the quote now (the auction price, else the limit; `null` for pair orders). |
| `repeat` | object or null | Repeating if-done entry (`role: "entry"`, `rpt_amount`, `rearm_amount`) or booked exit (`role: "exit"`, `parent`, `rpt_until`, `rpt_price`). |
| `custody` | object, **omitted** | Ask kinds on single lookups and in live orders of a `maker=` list: `expected_amount` (string or null), `utxo` (the one live custody UTXO or null), `ok` (exactly one live custody holds the expected amount). |
| `delivery`, `delivery_mode` | string, number, **omitted** | Bid delivery of the kinds that deliver (`KobBid`, `KobCondBid`, `KobPair`, `KobCondPair`; an if-done entry: the mode its exits use): `wallet` (0, a new token UTXO per fill), `order` (1, the order keeps what it buys in its bought-custody) or `topup` (2, a fill may top up the maker's receive UTXO). Orders placed before the modes read `wallet`; KRON twins are always `wallet`. |
| `bought` | string, **omitted** | Mode 1: base units the bought-custody holds now (`"0"` in the other modes or after a claim). |
| `topup_tip`, `recv_threshold` | string, **omitted** | Mode 2: the sompi a top-up fill keeps and the smallest guard threshold (base units) of a receive UTXO it may top up; `"0"` otherwise. |
| `bought_custody` | object, **omitted** | Mode 1, single lookups and live orders of a `maker=` list: like `custody` for the bought-custody: `expected_amount` (= `bought`), `utxo` (the live token UTXO of role `bought`), `ok` (exactly one holds `bought`; none when `bought` is 0). |
| `strays` | array, **omitted** | Live token UTXOs owned by the order id that are not its custody or bought-custody (never liquidity). Single lookups and live orders of a `maker=` list. At most 100 are listed. |
| `strays_total` | number, **omitted** | Present only when the order has more live strays than `strays` lists: how many it has, counted up to 10,000 (`10000` means that many or more). |
| `last_block`, `last_daa`, `confirmations`, `settled` | number, number, number or null, bool | Latest event position of the order. |
| `expired` | bool | Live and past `expiry_daa`: a refund is pending. |
| `possibly_frozen`, `possibly_frozen_basis`, `frozen_reason` | bool, string or null, string **omitted** | The operator's own engine pre-simulation was rejected by the token program (a judgement of this operator's matcher, not chain data); such an order is not listed as liquidity. `frozen_reason` is omitted when not flagged. |
| `children` | array, **omitted** | Covenant ids of orders created by this order (if-done exits): the newest 100, oldest first. Single lookups only. |
| `children_total` | number, **omitted** | Present only when the order has more children than `children` lists: how many it has, counted up to 10,000 (`10000` means that many or more). |
| `pair` | object, **omitted** | Pair orders (`KobPair`, `KobCondPair`, `KobIfdPair`): `base`, `quote`, `base_family`, `quote_family`, `base_template_hash`, `quote_template_hash`, `base_scale`, `quote_scale`, `side` (`ask`/`bid`), `price`, `price_num`, `price_den`, `stop_price` (omitted), `quote_now`, `amount_left`, `custodies` (`token`, `role` `base`/`quote`, `expected_amount`, and `utxo` and `ok`, both omitted outside single lookups and the live orders of a `maker=` list), `prefund` (omitted), `delivery_carrier`. See [ops/indexer.md](ops/indexer.md) 5.4. |
| `curve` | object, **omitted** | A `KobCurveAsk` (`docs/design/curve-ask-spec.md`), from its current state: `level` (the current level, number), `levels` (number), `level_size`, `total`, `price_now` (the current level's price, null when sold out), `max_fill` (the most one fill takes from here: the rest of 8 levels), `unbound` (bool: created in its token's genesis and not yet filled or amended; `tokenCovId` is zero in `state`, `token` is the custody's), `remaining` (array of `level` number, `price`, `amount`: the levels left, the current first, at most 50; `state` has them all). Its `price` and `quote` are `price_now`; `expiry_daa` and `refund_due_daa` are null (it rests until sold out or cancelled). |
| `warnings` | array of string | Show these with the order: `genesis_unverified` unless every token it trades is `genesis_verified`, `live_mint_authority`. |

A token UTXO object (`custody.utxo`, `strays[]`) has `txid`, `index`, `token`, `owner`, `amount`, `value` (the KAS carrier),
`role` (`custody`, `bought` or `stray`), `created_daa`, `spent`, `spent_txid`, `confirmations`, `settled`, and, when the indexer proved it,
`state` (the token state JSON that kob-wasm's builders take) and `program`; `foreign: true` appears only on a stray of a token
other than the order's own.

### 3.10 `GET /v1/orders/{covenant_id}/events`

The order's lifecycle events, **oldest first**. `404` ("unknown covenant id") when the order is unknown or not pinned by this
build. Light lane.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `after` | integer | none | Return events with an `id` greater than this (the last id you have seen). `400` if not an integer. |
| `limit` | integer | 100 | At most `max_page_size`. |

```
curl -s "$API/v1/orders/$ORDER/events?after=41"
```

```json
{ "items": [ { "id": 42, "covenant_id": "<hex32>", "block_seq": 3, "daa": 905, "ts": 1790000000000, "txid": "<hex32>", "tx_pos": 1,
               "kind": "fill", "token": "<hex32>", "side": 1, "amount": "2000", "price": "250000", "payout": "5000",
               "closes": false, "detail": { "k": 1 }, "confirmations": 95, "settled": false,
               "payer": "<64 hex>", "scale": 1000 } ],
  "next_cursor": null }
```

| Field | Type | Meaning |
|---|---|---|
| `id` | number | Event id (the paging key). |
| `block_seq`, `daa`, `ts`, `txid`, `tx_pos` | number, number, number (ms), hex, number | Where it happened. |
| `kind` | string | `create`, `fill`, `kill`, `refund`, `cancel`, `amend`, `sweep`, `rearm`, `arm`, `trail`, `update`, `unknown`. |
| `token`, `side` | hex or null, number or null | The order's token and side. |
| `amount` | string or null | Base units: filled (`fill`), `amountLeft` at creation (`create`), returned (`kill`), left (`refund`, `amend`, `sweep`), merged back (`rearm`). |
| `price` | string or null | The fill's quote (an auction: at the fill's time argument), the order's limit otherwise. |
| `payout` | string or null | Set on the fill of an ask (a sell order) only: the exact value, in sompi, of the KAS output at the order's input index of the fill transaction, the output the covenant makes pay the maker (carrier included). It is what the maker received in that output, read from the chain, not computed from `price`. `null` for a bid fill (the maker receives tokens; the event has no exact KAS figure: the tokens are worth about `amount * price / scale` at the fill's quote), a pair-order fill and every other kind. |
| `closes` | bool | The event ended the order. |
| `detail` | JSON or null | Event specifics; `arm`, `trail` and the `fill` of a triggered stop carry `detail.evidence` (`input`, `order`, `side`, `price`). |
| `confirmations`, `settled` | number or null, bool | Section 2.6. |
| `payer` | hex or null | A `fill`: the public key that funded its transaction (the P2PK script of its first input signed by a lone signature). For a wallet's direct take that is the wallet; for an executor's match, the executor. 64 hex digits (an x-only Schnorr key), or 66 for a compressed ECDSA key. `null` for every other kind, and for a fill whose payer the indexer did not record (fills indexed before it recorded payers, or a transaction with no such input). |
| `scale` | number or null | The order's scale: how many base units the "whole token" of its `price` is. The KAS of a fill at its quote is about `amount * price / scale` (the covenants round per side). Each order has its own (any power of ten from 1 to 10^9), so a client that did not place the order reads it here. `null` when the indexer has none for the order. |

### 3.11 `GET /v1/fills`

Recent fill events (the same item shape as 3.10, `kind` always `fill`), **newest first**. `price` can be `null` (a pair-order
fill carries no KAS price).

| Param | Type | Default | Meaning |
|---|---|---|---|
| `payer` | 64 hex or address | none | Only fills whose transaction this key funded (the item's `payer`): a wallet's own direct takes (it filled resting orders itself and has no order of its own in them), or an executor's matches. A public key in hex (64 digits: x-only Schnorr, as wallets use; 66: compressed ECDSA), or a P2PK address of the indexer's network. `400` for another network's address ("payer address is of another network"), a script-hash address ("payer address must be a P2PK address") or anything else ("payer must be a public key in hex (64 digits, x-only) or a Kaspa P2PK address"). A key that funded no fill is an empty page. |
| `token` | hex32 | none | Only fills of this token. |
| `side` | `1`/`ask`/`sell` or `2`/`bid`/`buy` | none | Side of the filled order: 1 an ask (sell) was filled, 2 a bid (buy). Else `400` "side must be 1\|2\|ask\|bid". |
| `before` | string | none | The previous page's `next_cursor`: only fills after it in the page order. Without `payer` an event id (`400` "before must be an integer"). With `payer` `<block_seq>:<id>` of the last fill of that page, nothing else (`400` "before must be <block_seq>:<id> with payer"); it holds even when a reorg or the lean pruning removed that fill. |
| `limit` | integer | 50 | At most `max_page_size`. |

Every combination of the parameters is accepted. Without `payer` the order is by event `id`. With `payer` it is by block,
then by event id (the same order on any store that indexed in chain order), and a page reads at most 10,000 of the payer's
fills from its cursor: with `token` or `side`, a page that reaches that bound before it is full is short (possibly empty)
and carries a `next_cursor`, so follow `next_cursor` until it is `null`.

```
curl -s "$API/v1/fills?token=$TOKEN&limit=2"
curl -s "$API/v1/fills?payer=kaspatest:qr...&limit=50"      # a wallet's direct takes
```

```json
{ "items": [ { "id": 3903160, "covenant_id": "<hex32>", "block_seq": 14487207, "daa": 615875564, "ts": 1793922436685,
               "txid": "<hex32>", "tx_pos": 8, "kind": "fill", "token": "<hex32>", "side": 1, "amount": "1939",
               "price": "257845044900630", "payout": "4999615421", "closes": false, "detail": { "entry": "settle", "input": 1 },
               "confirmations": 26, "settled": false, "payer": "<the wallet's 64-hex x-only key>",
               "scale": 100000000 } ],
  "next_cursor": "14487207:3903160" }
```

Response `{"items": [EventView], "next_cursor": "<id>" (with `payer`: "<block_seq>:<id>") or null}`; pass `next_cursor` as `before` unchanged. The fills of an order
the wallet placed itself are found from its orders (`GET /v1/orders?maker=`, then 3.10); `payer` finds the fills in which
the wallet was the taker. A fill of the wallet's own order that it also took is in both. On a lean store (`--lean`) the
fills of pruned closed orders are gone (`history_from`, section 3.1).

### 3.12 `GET /v1/strays`

Live stray token UTXOs (token UTXOs sent to an order id outside the protocol), newest first, each with the order it is stuck on.
Heavy. No cursor.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `maker` | hex | none | Only strays on orders of this maker key (section 2.2). |
| `limit` | integer | 50 | At most `max_page_size`. |

Response `{"items": [...]}`. Each item has the token UTXO fields of section 3.9 plus `order_status` (the order's status or
null), `maker` (hex or null) and `lost` (true when the order has terminated, so the maker's cancel can no longer sweep it).

**Cap.** With `maker`, only the newest 10,000 live strays of all makers are searched (`STRAYS_SCAN_MAX`; anyone can send strays to
any order id), so an older stray of the maker may be missing; `GET /v1/orders/{covenant_id}` lists an order's own strays.

### 3.13 `GET /v1/token-events`

Token identities first seen in placement records, **oldest first**. There is no cursor, so this returns the oldest `limit` rows.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `token` | hex32 | none | Only this token. |
| `limit` | integer | 50 | At most `max_page_size`. |

```json
{ "items": [ { "token": "<hex32>", "template_hash": "<hex32>", "extension_commitment": null, "kind": "seen", "txid": "<hex32>", "daa": 800 } ] }
```

### 3.14 `GET /v1/token-utxos`

Token UTXOs (holdings) of tracked tokens with **proven** states, by owner and/or token. A token output is a P2SH output whose script
hash commits to the whole state, so the indexer reads the state from the creating transaction and keeps it only if its P2SH under
the pinned token program equals the output's script public key. Every token of a pinned program is tracked, listed or not.
A burned output is not a holding and is not listed: a KCC-20 state of owner scheme 3 whose owner is the burn owner the
transaction's kUSDT redemption payload names for that output (`Blake2b` of a script that starts with `OP_RETURN`, so the
tokens can never move; `contracts/third-party/kusdt/UPSTREAM.md`), or `Blake2b(6a)`, the script hash of `OP_RETURN` alone
(`d379e50f...`, Kozmic's burn owner, with or without a payload; `contracts/third-party/kozmic/UPSTREAM.md`). Outputs the
indexer recorded before a build knew a burn owner stay listed until it re-indexes them.
Heavy. The limits of what is indexed (genesis outputs of other issuers, tokens sent before the indexer started, spends inside a
gap) and why a consumer must still check a UTXO against the node before spending it are in
[ops/indexer.md](ops/indexer.md), section 5.1.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `owner` | hex32 or address | none | The state's 32-byte owner: an x-only public key or a covenant id in hex (an order id lists its custody and strays), **or** a Kaspa P2PK (Schnorr) address. A script-hash address is `400` ("owner address must be a P2PK (Schnorr) address"); anything else unparseable is `400`. The address prefix is not compared with the configured network. |
| `token` | hex32 | none | The token's covenant id. |
| `spent` | bool (`true`/`1`/`false`/`0`) | `false` | `false`: live UTXOs only; `true`: also spent ones, of the retention below. |
| `limit` | integer | 100 | At most `max_page_size`. |
| `cursor` | string | none | The previous `next_cursor` (`<created block seq>:<txid>:<index>`; with `order=amount`, `<amount>:<txid>:<index>`). `400` "invalid cursor" if malformed. |
| `order` | `created` or `amount` | `created` | `created`: oldest first, as always. `amount`: the owner's **live** units of one token, the largest amount first, then by txid and output index (needs `owner` and `token`, no `spent=true`; `400` otherwise): what a holder can spend, read whatever dust anyone sent to the address. Each page is two index ranges of `limit + 1` entries. |

At least one of `owner` and `token` is required: `400` ("owner or token is required"). The query matches the 32-byte owner
whatever its kind, so filter on `owner_kind` when spending. Items come **oldest first** (created block, txid, index).

**Short pages.** With both `owner` and `token`, a page reads at most 10,000 of the owner's holdings (`HOLDINGS_SCAN_MAX`; the
token is a filter on them, and an owner may hold any number of other tokens). Such a page may hold fewer than `limit` items, none at
all, and still carry a `next_cursor`: keep paging while `next_cursor` is set.

**Retention of spent holdings.** The live holdings are always all there. With `spent=true` an indexer that keeps the history (`lean =
false`) lists **every** spent holding: it keeps them all by default (`archive_pruning = false`). An indexer whose operator turned on
`archive_pruning = true` lists the spent holdings **created in the last `spent_holdings_retention_days`** (30 by default; never less
than the 12 h reorg window): an older spent holding is deleted once its spend is final (out of the reorg window), unless it is the custody
of an order that is still live (open or partly filled). An executor's lean store keeps `lean_retention_days` (30 by default) of them the
same way, and under its size cap less.
([ops/indexer.md](ops/indexer.md), *Storage policy*: on such an indexer every other answer of the API is the whole history.)

```
curl -s "$API/v1/token-utxos?owner=$KEY&token=$TOKEN&limit=100"
```

```json
{ "items": [ { "txid": "<hex32>", "index": 1, "token": "<hex32>", "family": "kcc20", "program": "KCC20Ref_8x8",
               "template_hash": "<hex32>", "owner": "<hex32>", "owner_kind": 0, "amount": "300", "value": "1000000000",
               "role": "owned",
               "state": { "amount": "300", "owner": "<hex32>", "owner_scheme": 0, "borrow_scheme": 0,
                          "borrow_guard": "<hex32>", "extension_commitment": "<hex32>" },
               "state_hex": "<224 hex characters>",
               "created_daa": 123456, "spent": false, "spent_txid": null, "confirmations": 12, "settled": false } ],
  "next_cursor": null }
```

| Field | Type | Meaning |
|---|---|---|
| `txid`, `index` | hex, number | The outpoint. |
| `token` | hex | Token covenant id. |
| `family` | string | `kcc20` or `kron`. |
| `program`, `template_hash` | string, hex | The pinned token program template (`KCC20Ref`, `KCC20Ref_8x8`, `KronToken2433`, ...): the argument of kob-wasm's `tokenScriptPublicKey` and the builders' token requests. `template_hash` is empty if the program cannot be mapped. |
| `owner`, `owner_kind` | hex, number | The state's 32-byte owner and its kind: KCC-20 `owner_scheme` (0 key, 4 covenant id); KRON `id_type` (0 key, 1 script hash, 2 covenant id, 3 address presence). |
| `amount`, `value` | string | Token base units; the KAS carrier in sompi. |
| `role` | string | `owned` (a holder that is not a KOB order), `custody`, `bought` (a mode-1 order's bought-custody) or `stray` (owned by an order id). |
| `state` | object or `null` | The token state JSON as kob-wasm's builders take it (`null` if it cannot be decoded); KRON: `{"owner","id_type","amount","is_minter"}`. |
| `state_hex` | string | The state span in hex (112 bytes for KCC-20, 46 bytes for KRON). |
| `created_daa`, `spent`, `spent_txid`, `confirmations`, `settled` | number, bool, hex or null, number or null, bool | Position and spend status; `spent_txid` is set only for spends the indexer saw. |

### 3.15 `GET /v1/trades/{token}`

Trades of a token in KAS, **newest first**: all the fills of one transaction on one token form one trade. Only KAS-book fills
make prices (a pair fill never enters trades). Heavy.

A self-trade makes no price (no trade, candle, `last` or 24 h figure): a fill whose transaction the order's maker key funded, or
one of a maker with fills on both sides of the transaction. Every other fill counts, however small.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `before` | integer | none | Only trades with `id` below this. |
| `limit` | integer | 50 | At most `max_page_size`. |

```
curl -s "$API/v1/trades/$TOKEN?limit=2"
```

```json
{ "token": "<hex32>", "price_basis": "1000", "decimals": 3,
  "items": [ { "id": 41, "txid": "<hex32>", "ts": 1790000000000, "daa": 905, "price": "250000", "amount": "2000",
               "quote": "500000", "side": "buy", "fills": 1, "confirmations": 95, "settled": false } ],
  "next_cursor": "41" }
```

`amount` is the ask side's filled base units (the bid side's when no ask filled, for example a wallet taking a resting bid
directly); `quote` is the same fills' sompi at their quotes, rounded down per fill. The **resting** side is the side whose orders
are older (smaller genesis DAA, a tie goes to the asks): its volume-weighted price is the trade `price` (sompi per `price_basis`
base units), and `side` names the **aggressor**: `buy` when the asks rested, else `sell`. `id` is the smallest fill id of the
trade. `fills` is the number of fills in the trade (number). `next_cursor` may be present on a page that looks complete, or that holds
fewer than `limit` trades, when the read hit its row bound; continue with `before`. A page always ends at a whole trade, so
a transaction with many fills is one item, never split across pages (one of more than 20,000 fills is served in parts).

### 3.16 `GET /v1/candles/{token}`

OHLCV candles in KAS, **ascending**, empty buckets omitted (carry the close forward yourself). Heavy; cached.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `interval` | `1m`, `5m`, `1h`, `1d` | `5m` | Section 2.5. |
| `from`, `to` | integer (unix ms) | see below | The window `[from, to)`. `to` must be greater than `from` (`400` "to must be after from"); a non-integer is `400`. |
| `limit` | integer | 500 | Candles kept (the newest `limit` of the window), at most **1500**. |

Without `to`, the window ends with the bucket of the token's newest KAS trade; without `from`, it starts `limit` intervals before
its end. The window is widened to whole buckets of the interval (`from` down, `to` up to a bucket start), so a candle is always
a whole bucket and the newest one is whole up to now (finding R6C2b-1). A store that keeps no candle aggregates (a lean store) reads
at most the newest 30,000 fills of the window and then says `"truncated": true` (older candles may be missing, the oldest
partial).

```
curl -s "$API/v1/candles/$TOKEN?interval=1h&limit=24"
```

```json
{ "token": "<hex32>", "interval": "1h", "price_basis": "1000", "decimals": 3,
  "items": [ { "t": 1790000000000, "o": "250000", "h": "260000", "l": "240000", "c": "240000",
               "volume": "400", "quote_volume": "99200", "trades": 3 } ] }
```

`t` is the bucket start in unix milliseconds (number); `o h l c` are sompi per `price_basis` base units; `volume` is base units
and `quote_volume` sompi (strings); `trades` is a number. Every fill of the window is read (no row cap), so the cost grows with
the window's fills; the web app loads a chart once and then asks only for the bars since its newest one (`from=`).

### 3.17 `GET /v1/stats/{token}`

24 hour statistics and the top of the book. No parameters. Heavy; cached. The 24 h window ends at `ts`: the newer of the newest chain
block time the indexer recorded and its wall clock, so a market that stopped trading ages out of its 24 h figures (the last price
stays) instead of showing its last day forever. A follower that stalls ages out the same way; `/v1/health` says that it stalled.

```json
{ "token": "<hex32>", "price_basis": "1000", "decimals": 3, "ts": 1790000000000,
  "last": "250000", "last_ts": 1790000000000, "last_side": "buy",
  "open_24h": "240000", "high_24h": "260000", "low_24h": "240000", "change_24h_bps": 416,
  "volume_24h": "4000", "quote_volume_24h": "990000", "trades_24h": 3, "window_truncated": false,
  "best_bid": "240000", "best_ask": "250000", "mid": "245000", "spread_bps": 408, "open_asks": 4, "open_bids": 3,
  "depth_2pct_quote": "3500000", "depth_2pct_bid_sompi": "1500000", "depth_2pct_ask_sompi": "2000000" }
```

`last`, `last_ts`, `last_side`, `open_24h`, `high_24h`, `low_24h`, `change_24h_bps`, `best_bid`, `best_ask`, `mid`,
`spread_bps` and `ts` are `null` when they do not exist yet. `volume_24h` (base units), `quote_volume_24h` (sompi) and prices are
strings; `trades_24h`, `open_asks`, `open_bids`, `change_24h_bps` and `spread_bps` (basis points) are numbers.

`open_24h` is the price 24 h ago, the reference of the change: the last trade at or before the window's start (`ts` − 24 h), or
the window's first trade when the token had no earlier trade. `change_24h_bps` = (`last` − `open_24h`) × 10,000 / `open_24h`,
truncated toward zero (the standard 24 h change). `high_24h`, `low_24h`, the volumes and `trades_24h` are the window's own
trades; `open_24h` and `change_24h_bps` are `null` when the window holds no trade.

`depth_2pct_quote` (sompi, a string or null) is what the resting asks up to 2 % above the mid and the resting bids down to 2 %
below it are worth (amount x limit price; a bid counts its escrow's buying power, an upper bound): how much can trade without moving the price more than 2 %. With
one side only, the reference price is that side's best price; `null` for an empty book. It comes from the same scan of the token's live orders as `best_bid` / `best_ask`.
`depth_2pct_bid_sompi` and `depth_2pct_ask_sompi` (sompi strings, additive) are the two parts of that figure: the bids down to 2 % below the reference price and the
asks up to 2 % above it, same reference, same value and both bounds inclusive. A side with nothing in the band, a missing side and an empty book are `"0"` (the fields
are always present; an older indexer sends neither). The web app marks a thin book from them (the smaller side worth less than 0.1 % of the token's value, $100 at least and $10,000 at most).
`window_truncated` is true when the day held more than 20,000 fill rows and the figures cover the newest ones. `best_bid`,
`best_ask`, `mid`, the depth and the open counts (`open_asks` / `open_bids`: the orders of its two sides) come from the resting book of section 3.6.

**Cap.** As the book of section 3.6, the touch, the depth band and the open counts are read from the orders of a side a taker
can fill now, at most 1,000 with a fixed quote and 200 auctions, the best by price. `book_truncated: true` (sent only then) says a
side was cut.

### 3.18 `GET /v1/depth/{token}`

Cumulative depth of the listed book, levels merged by price per `price_basis`, best first. Heavy; cached.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `levels` | integer | 50 | Levels per side, at most `max_page_size`. |
| `include_dust` | `true`/`1`/`false`/`0` | `false` | As for the book (section 3.6): dust levels only when asked for, marked `"dust": true`; `dust_orders` as there. |

```json
{ "token": "<hex32>", "price_basis": "1000", "decimals": 3, "ts": 1790000000000, "daa": 1000,
  "bids": [ { "price": "240000", "amount": "50000", "orders": 1, "cum_amount": "50000", "cum_quote": "12000000", "estimated": true } ],
  "asks": [ { "price": "250000", "amount": "11000", "orders": 2, "cum_amount": "11000", "cum_quote": "2750000", "estimated": false } ] }
```

`estimated` marks levels holding a bid, whose amounts are buying-power upper bounds. `cum_quote` is sompi (the cumulative amounts
at their level prices, rounded down per level). `ts` (number or null) is the newest event time; `daa` (number or null) is the
node's DAA score.

### 3.19 `POST /v1/logo-reports`

Reports the logo of a token. KOB keeps and serves no third-party image: the web app loads a token's logo, in the viewer's browser,
from the address its creator gave. A report is how that image is taken down: **the first report of a token hides its logo at once**
(the web app shows the letter avatar instead), the operator reviews it, and the token can be restored. Present only with
`[logo_reports] enabled = true` (section 6; otherwise `404`, "no such route"). One of the two write routes of the API (votes, 3.19b, are the other); there is no
administrative route on the network (the operator restores and hides with `kobd logo-reports`,
[ops/indexer.md](ops/indexer.md)).

Body (JSON, at most 1024 bytes; `content-type` is not checked; unknown fields are refused, so no free text is taken or stored):

| Field | Meaning |
|---|---|
| `covenant_id` | the token, 32 bytes of hex (either case) |
| `reason` | `"illegal"`, `"impersonation"` or `"other"` |
| `source` | optional, only `"github"`: the report came from the Issue form (default: the web app) |
| `ref` | optional, with `source`: the GitHub issue number (1 or more) |

The body must be `content-type: application/json`, and a request that carries an `Origin` (a browser page) must come from one of
`[logo_reports] origins` (default: `cors_allow_origin` when it names one origin; with `*` no browser report is taken). Only a
token the indexer knows is reported: an order trades it, it has a holding or a KCC-23 declaration.

Rules, in order:

* the token is not in the blocklist: it is added hidden; answer `hidden`;
* it is hidden already: the report is counted; answer `hidden`;
* the operator restored it and `cooldown_secs` (default 21600, 6 hours) have not passed since: the report is recorded for the
  operator and changes nothing; answer `recorded`;
* it is restored and the cooldown has passed: it is hidden again; answer `hidden`.

A token the operator hid for good (`hide`) stays hidden whatever is reported. Reports are limited per client
(`per_client_per_hour`, default 5; the client address of section 5.4) and by the logos they newly hide (`max_per_day`, default
200 per 24 hours; a report of a token already hidden does not count); only accepted reports count. At most `max_pending` (default 20)
logos are hidden by reports and not yet reviewed: past that, a report that would hide one more is refused with `429` until the operator
has reviewed some (`restore`, or `hide` for good), so a flood from many addresses hides a few logos, never all of them. Reports with
`source: "github"` share one client budget of `per_client_per_hour`, because the workflow posts from a new runner address for each issue. The generic rate limit of section 5.2 applies first (cost 1).

| Status | When |
|---|---|
| `200` | filed: `{"result": "hidden" | "recorded", "covenant_id": "<hex32>"}` |
| `400` | not JSON, an unknown field or value, `covenant_id` not 32 bytes of hex, `ref` without `source` or 0 |
| `403` | `forbidden_origin`: a browser page of another origin |
| `404` | `unknown_token`: no indexed token has that covenant id |
| `413` | body over 1024 bytes |
| `415` | `unsupported_media_type`: the body is not `application/json` |
| `429` | `rate_limited` (section 5.1), `Retry-After` in seconds |

```
curl -s -X POST $API/v1/logo-reports -H 'content-type: application/json'   -d '{"covenant_id":"<hex32>","reason":"impersonation"}'
```

```json
{ "result": "hidden", "covenant_id": "<hex32>" }
```

### 3.20 `GET /v1/logo-blocklist`

The tokens whose logo the web app does not load, one source of truth for every viewer (the web app reads it at start and every two
minutes; if it cannot be read, logos show: the list fails open). Present only with `[logo_reports] enabled = true`. Served from a
body rendered at most every 5 seconds (a report drops it at once) with `Cache-Control: public, max-age=5`.

```
curl -s $API/v1/logo-blocklist
```

```json
{ "hidden": ["<hex32>", "<hex32>"], "updated_ms": 1767225600000 }
```

`hidden` is sorted; `updated_ms` is when the set last changed (0 while it never has).

### 3.19b `POST` and `GET /v1/logo-votes`

Votes on token logos (design: [design/logo-votes.md](design/logo-votes.md)). Any wallet can vote up or down on a token's logo, holder
or not; a vote is a message the wallet signs, no transaction and no fee. A logo is judged once at least 3 addresses voted on it, and
a net score (up minus down) of -1 or lower then hides it by default in the web app (the viewer may show all). Votes are not reports:
they never touch the blocklist of 3.19 and 3.20. Present only with `[logo_votes] enabled = true` (section 6; otherwise `404`).

**`POST /v1/logo-votes`.** Body (JSON, `content-type: application/json`, at most 1024 bytes, unknown fields refused):

| Field | Meaning |
|---|---|
| `covenant_id` | the token, 32 bytes of hex |
| `vote` | `"up"` or `"down"` |
| `address` | the Schnorr P2PK address that signed, of the indexer's network |
| `day` | the UTC date of the message, `YYYY-MM-DD`: today or yesterday |
| `nonce` | the proof of work, decimal (at most 20 digits) |
| `signature` | 64 bytes of hex: the Kaspa personal-message signature (BIP340 Schnorr over BLAKE2b-256 keyed `PersonalMessageSigningHash`) of the text below by the key of `address` |

The signed text is `KOB logo vote
Token: <covenant_id, lower-case hex>
Vote: <vote>
Address: <address>
Network: <network>
Day: <day>`.
The nonce must give `SHA-256("KOB logo vote pow/1
<network>
<covenant_id>
<address>
<day>
<nonce>")` at least `pow_bits` leading
zero bits (the GET says how many). The address must have KOB history in the store at least `min_history_secs` old (an order it
placed or a token output it held; default 7 days), and that first history must be older than the token voted on (its KCC-23
genesis, else the first of its token outputs or orders in the store). Or the address has held the
token voted on without a break for at least `min_history_secs` (its holdings of it in the store; a merge or a partial sale that
leaves it some does not restart the clock, receiving it anew does; design note section 4). Else `no_history`. One vote per wallet across all
logos per `interval_secs` (default 24 hours);
after it the vote can be changed. The same vote again is answered `unchanged` and uses nothing. Origins and the per-client and daily
limits as for reports (`[logo_votes]`, section 6). The generic rate limit of section 5.2 applies first, at the heavy cost.

| Status | When |
|---|---|
| `200` | `{"result": "counted" | "changed" | "unchanged", "covenant_id": "<hex32>", "up": n, "down": n}`: the token's totals after it |
| `400` | the body's shape; `stale_day`, `bad_pow`, `bad_signature`, `unsupported_address` (not a P2PK address of this network) |
| `403` | `forbidden_origin`; `no_history`: the address has no KOB history old enough, or none from before the token was created |
| `404` | `unknown_token` |
| `413` / `415` | body over 1024 bytes / not `application/json` |
| `429` | `too_soon` (the wallet voted less than `interval_secs` ago) or `rate_limited`, `Retry-After` in seconds |

**`GET /v1/logo-votes`.** The totals of every token voted on, sorted, and the tokens the rule hides. It never names a voter. Rendered
at most every 5 seconds (a vote drops it) with `Cache-Control: public, max-age=5`.

```json
{ "logos": [{ "covenant_id": "<hex32>", "up": 1, "down": 2 }], "hidden": ["<hex32>"], "min_voters": 3, "hide_at": -1,
  "pow_bits": 20, "interval_secs": 86400, "updated_ms": 1795176000000 }
```

### 3.21 `GET /v1/stats`

The activity totals of the whole store, not of one token: what the web app's Activity summary shows beside the candles. Heavy; cached
(per data generation, keyed by `since`). Since schema 10 every figure is read from aggregates the store keeps by triggers in the
transaction of every write (per-minute and per-hour buckets of the fills, their tips, the orders placed and, since schema 11, the executors'
transactions with their income and network fees; the newest block of each maker and executor), so the cost is a few hundred bucket rows and
one index range whatever the size of the history, and a reorg takes its blocks out of the totals exactly.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `since` | integer | all time | Start of the range, unix milliseconds, rounded down to the minute; the range runs to the newest block. Negative or not a number: 400. |

```json
{ "since": 1790000000000, "ts": 1790086000000, "orders": 42, "fills": 130, "traders": 9, "executors": 2,
  "fees_paid": "1250000", "tips_paid": "1250000",
  "executor_income": "103000000000", "executor_income_txs": 120, "executor_income_unknown_txs": 0, "executor_income_own_trade_txs": 31,
  "miner_fees": "240000000", "miner_fee_txs": 118, "miner_fee_unknown_txs": 2,
  "executor_net": "102780000000", "executor_net_txs": 118, "kas_locked": "880000000000" }
```

* `actors_truncated` (`true`, **omitted**): present only when `traders` or `executors` of a range (`since`) reached 50,000 and the count
  stopped there ("at least"). The all-time counts are exact (two counters kept by triggers).

* `orders`: orders placed in the range, of every kind, listed or not (the chain's placements, not the book's listings): the `create` events at
  or after `since`. All time is the store's order counter.
* `fills` (number): the fill events in the range (a transaction that fills three orders is three).
* `traders` (number): distinct makers (order keys, not persons) of the orders placed in the range. The range begins at the first block with an
  event at `since`.
* `executors` (number): distinct scripts that funded the fill transactions of the range (the script public key of a fill transaction's first
  input that spends no covenant output: an Executor's funding key), from the same first block. Only fills indexed from record-log frames written
  since 2026-11-09 (format 4, which records that script) name one: the fills a store indexed before (and a replay of an older log) have no
  executor and are not counted, nor is a fill whose transaction no plain input funded.
* `tips_paid` (sompi, string): the priority tips of the range's fills, `floor(amount x tip / scale)` per fill event at the tip the order had
  at the fill (an amend after it does not change it), at most the KAS the fill moved for the order (what a bid or pair order paid out of its
  KAS, or what a sell order was paid). A fill whose terms are unknown (an imported history without a tip), or of an order whose state is
  unproven or fails the sanity check, counts 0. `fees_paid` is the same figure under its first name: **deprecated** (kept for older clients; it was never all the executors earned).
* `executor_income` (sompi, string, may be negative) with `executor_income_txs` and `executor_income_unknown_txs` (numbers), schema 11: what the
  executors' transactions of the range left to the executors that sent them, before network fees. An executor's transaction is one that spends a
  tracked order by anything but the maker's own cancel, amend or sweep: a fill (one transaction however many orders it fills), a refund, a kill,
  an expiry, a keeper's arm or trail, a merge of a repeating entry. Its income is the KAS of the KOB order inputs it spent (the order UTXOs and
  their custody carriers) minus the KAS of the outputs the orders own or pay (maker payouts, refunds, deliveries, continuations, custodies,
  if-done exits): the spread between crossing orders, auction margins, the priority tips and the keeper tips, exact from the chain (the
  covenants pin those outputs: `kobd` `indexer::income`). The sum is over the `executor_income_txs` transactions whose income is known; the
  `executor_income_unknown_txs` others are not counted (an order input whose state is unproven, a maker's cancel in the same transaction, or a
  transaction a `kobd db migrate` found already indexed).
* `executor_income_own_trade_txs` (number), schema 13: the executors' transactions of the range in which the sender traded for itself, not
  counted in `executor_income` either, so that it is what traders paid the executors for matching and keeping. From the record alone, for all
  of the history: the transaction has a covenant input that is neither a tracked order UTXO nor an order's custody or stray (the sender's own
  tokens go in: an inventory sale, a taker selling), or a token output that no order owns and no spent order's covenant pins (tokens come out to
  the sender: an inventory buy, a taker buying, the rest of a route it keeps). A matcher's crossing, a route or netting between orders and a
  keeper's job count. Not told apart: an executor crossing one of its own orders against a trader's while no token comes to it (its payout
  counts as the order's; the record has no keys before 2026-11-09). The network fee of an own trade counts in `miner_fees`. The income can
  still be negative (a sender that pays a maker more than the covenant requires).
* `miner_fees` (sompi, string) with `miner_fee_txs` and `miner_fee_unknown_txs`: the network fees of those transactions, what their inputs held
  (the node's own UTXO entries of the accepted transaction, recorded in the record log since 2026-11-12, format 5) minus their outputs. A
  transaction indexed from an older record (or a replay of an older log) gets its input values from the outputs the store recorded (the change
  of an earlier KOB transaction, an order's UTXO or custody, a token holding: `kobd` `indexer::outputs`) and is counted only when every input
  resolves; otherwise (its funding came from outside KOB) it is counted in `miner_fee_unknown_txs`: a client must not present the sum as
  complete while that count is above 0.
* `executor_net` (sompi, string, may be negative) with `executor_net_txs`: `income - network fee` over the counted transactions (not own trades)
  where both are known.
* `kas_locked` (sompi, string): the KAS in the live order UTXOs now, whatever `since` is.
* `ts` (number or null): the newest event time; `since` is the minute used (`null` for all time).
* `history_from` (number or null): where a lean store's history is complete from (unix ms; `null` for a full store), as in `/v1/health`.

A store that keeps part of its history (`lean = true`) counts, since schema 11, everything it ever indexed: the pruning does not take back what it
deletes (the windows and all time alike; all time's `orders` is the counter of every order ever stored). `history_from` says from when its other history (fills, candles) is whole; these totals are whole regardless. An empty store answers zeros. An indexer
before schema 11 answers without the executor and miner fields (`fees_paid` only, the tip sum: never show it as the executors' income); one before
schema 10 without `fills`, with `executors` always `null` and `traders` / `fees_paid` `null` beyond its scan caps (200,000 makers / fills).

### 3.22 `GET /v1/price/kas-usd`

The KAS price in US dollars, for the web app's optional USD display (Settings, "Display currency"). The browser does not call a price site itself (the
page's CSP stays closed and a viewer's address does not reach a third party): the indexer fetches the price and serves it. **Off by default**: the route
exists only with `[api] usd_price = true` (or `--usd-price`, or `KOB_USD_PRICE=1` in the environment; `kobd --executor` takes the same option), else it is
a `404` like any unknown route. It is the only place the server sends a dollar figure: no other route or WebSocket frame carries one, and every conversion
and every format happens in the browser.

```
curl -s $API/v1/price/kas-usd
```

```json
{ "usd": 0.0298, "at": 1794280895, "source": "coingecko" }
```

* `usd` (number): US dollars per KAS. A price that is not a positive finite number below 1,000 is never served.
* `at` (number): unix **seconds** of the fetch round that produced it, so a client can judge how old it is (the web app uses nothing older than 10 minutes).
* `source` (string): who answered: `coingecko`, or `vwap:<exchange>,<exchange>,...`, the exchanges the average was made of (below).

Upstreams, tried in parallel (each over TLS with a 4 s timeout and a 5 s ceiling, with `User-Agent: kobd/<version>`; no key, no new dependency: the indexer's
own blocking TLS client):

1. **CoinGecko**, the keyless simple-price API (`https://api.coingecko.com/api/v3/simple/price?ids=kaspa&vs_currencies=usd`), an aggregate over exchanges. It is
   the answer whenever it answers.
2. **The exchanges' average**, the fallback: the KAS/USDT spot tickers of Bybit, KuCoin, Gate and MEXC (one public request each: the last price and the 24 h
   quote volume), `price = sum(last_i x volume_i) / sum(volume_i)`. An exchange whose last price is more than 3 % from the median of the exchanges is dropped
   first, and fewer than two left means no fallback value. USDT is taken as USD (the web app says "USD (USDT)" when this answered). A source is a URL and a JSON
   path (`api/price.rs`, `EXCHANGES`).

When both answer and differ by more than 2 %, the server logs a warning (nothing about it reaches the client).

**Pace.** The upstreams are asked at most once per 60 seconds whatever the number of clients, and only while a client asks: with nobody on USD they are never called.
An upstream that fails or answers 429 is left alone for twice as long after each failure in a row, up to 10 minutes (each source has its own count), and asked at the
normal pace again after its first success. The last good value keeps being served with its own `at`; before the first success the route answers `503`
(`price_unavailable`, no `Retry-After`). `Cache-Control: public, max-age=60, s-maxage=60` on the `200` (a `503` is `no-store`), the same for every viewer, so a CDN
keeps it (`ops/chart-server.md`). An indexer without the route (an older build, or `usd_price` off) is a `404`, and the web app then shows KAS and says so.

### 3.23 `GET /v1/quotes/{token}`

The history of the top of the token's KAS book, for the chart's mid line. Heavy; cached. Once a minute the indexer samples the best bid and
ask (as `best_bid` and `best_ask` of `/v1/stats/{token}`) and keeps a row only when either changed; rows are kept 30 days. A store further
behind the node than its lag tolerance samples nothing. The parameters, defaults and errors are those of `/v1/candles/{token}` (section 3.16);
without `to` the window ends with the bucket of the newest row. The window is whole buckets, and at most its last `limit`
intervals are read (an earlier `from` is moved up to them), since the answer holds at most `limit` buckets.

```
curl -s "$API/v1/quotes/$TOKEN?interval=1h&limit=24"
```

```json
{ "token": "<hex32>", "interval": "1h", "price_basis": "1000", "decimals": 3,
  "items": [ [1790000000000, "240000", "260000"], [1790003600000, null, "255000"] ] }
```

An item is `[t, bid, ask]`, ascending: the bucket start (unix ms) and the last values in it, sompi per `price_basis` base units, `null` for an
empty side. Only buckets with a change are listed, so carry a value forward to the next item. The first item is the value in force at the start
of the window, at its bucket.

### 3.24 `GET /v1/creator-locks?key=`

The tokens whose KCC-23 declaration locks a share for `key` (a 64-hex x-only key or a P2PK address; `limit`, default 50; `cursor`, section 2.3), each with its
lock as `LaunchProof::verify` found it against the genesis (`docs/spec/token-metadata.md`, *Creator lock*):

```json
{"items": [{"covenant_id": "<64 hex>", "genesis_txid": "<64 hex>", "symbol": "LCK", "until": "1900000000000", "key": "<64 hex>",
  "kind": "auto", "script": "<hex>", "authority": "<64 hex>", "amount": "200", "outputs": [{"index": 1, "amount": "200", "value": "1000000000"}],
  "program": "KCC20PublicMint", "extensionCommitment": "<64 hex>", "supply": "1000",
  "coin": {"index": 2, "amount": "100000000", "value": "100000000"}}], "next_cursor": null}
```

`kind` is `manual` (the creator signs the unlock; `script` is the 44-byte lock script) or `auto` (it opens by itself,
`docs/spec/creator-lock-auto.md`; `script` is the `KobLockAuto` script and `coin` the genesis's lock coin). `value` is an
output's KAS.

`?due=<unix ms>` (instead of `key`; `limit`, default 50, at most 200; no cursor) lists the automatic locks whose time is at most
`due` and whose locked output is still unspent, the earliest first, each verified again: what a keeper releases. A released lock
leaves the list. `key` and `due` together are a 400.

Only a lock that still holds tokens is listed: one of its locked genesis outputs (`outputs`) is an unspent holding (3.14). A lock
whose outputs were all spent (unlocked and claimed) is left out, and so is one whose outputs the indexer never recorded as holdings
(a genesis that did not name its outputs' states, 3.14). `outputs` and `amount` are what the genesis locked, not what is left.

A hint: a client verifies the launch proof itself (3.5). The locked UTXOs still unspent are
`GET /v1/token-utxos?owner=<authority>&token=<covenant_id>` (3.14). The declarations are read through an index by the lock's key,
oldest genesis first. A page reads at most `limit` + 64 of them (a declaration whose lock no longer holds tokens is passed over), so a
page can hold fewer than `limit` items and still have a `next_cursor`.

### 3.25 `GET /v1/txs/{txid}` and `GET /v1/txs?ids=`

The transaction that created an output the index tracks (an order UTXO, a custody, bought-custody or stray of an order, a token
holding of either family), in the fields its version 1 id commits to, with its whole payload: the `ProofTx` JSON of
`kob_protocol::kcc23` (camelCase, hex strings, amounts as decimal strings), exactly what kob-wasm `prevOutput(proofTxJson, txid,
index)` reads. A client recomputes the id from it and reads the output's value, script public key and covenant id as facts, so
nothing in the answer rests on the index's word: an index can withhold a transaction, never misstate one. What is kept and for how
long: [ops/indexer.md](ops/indexer.md), *Previous transactions*.

```
curl -s $API/v1/txs/$TXID
```

```json
{ "version": 1,
  "inputs": [ { "transactionId": "<hex32>", "index": 0, "sequence": "0" } ],
  "outputs": [ { "value": "100000000", "scriptPublicKey": { "version": 0, "script": "<hex>" },
                 "covenant": { "authorizingInput": 0, "covenantId": "<hex32>" } } ],
  "lockTime": "0", "subnetworkId": "<hex, 20 bytes>", "gas": "0", "payload": "<hex>" }
```

`covenant` is `null` for an output without a binding.

| Status | `code` | When |
|---|---|---|
| `200` | | the index keeps the transaction |
| `400` | `bad_request` | `txid` is not 32 bytes of hex |
| `404` | `not_found` | the index tracks no output of the transaction |
| `404` | `not_kept` | the index tracks an output of it but holds no copy it can serve: it was created before this index kept transactions (a store upgraded in place keeps them from its first open on), it came from an operator import or a replay of a log that did not carry it, its id did not recompute when it was read from the chain, or its stored row does not decode |
| `404` | `spent` | every output of it the index tracked is spent, and each spend is final (out of the reorg window) |

A `200` is cached for a day (5.7); a `404` never. A lean store (an Executor's) keeps none.

**Batch.** `GET /v1/txs?ids=<txid>,<txid>,...` takes 1 to 64 distinct ids (the web signer's bound per signature; a repeated id
counts once, upper or lower case) and answers

```json
{ "txs": { "<txid>": { "version": 1, "...": "..." } },
  "missing": { "<txid>": { "code": "not_kept", "message": "..." } } }
```

keyed by the lower-case id. Every id asked is in exactly one of the two. `missing` codes are those of the table above, plus
`deferred`: once the transactions of the answer hold 1 MiB of stored bytes (`prev_txs::MAX_BATCH_BYTES`), a further kept one is not
sent; ask for it again (the first is always sent, and one transaction is at most about 250 KB). More than 64 ids, none, or a
malformed one is a `400`. The batch is a heavy route in the rate limit (5.2) and is cached for a second (an id missing now may be
kept later).

## 4. WebSocket

**URL** `ws://<host>/v1/ws` (`wss://` behind a TLS-terminating proxy). The route is an ordinary `GET` with the upgrade headers;
the upgrade request passes the same guard as REST (client address resolution, rate limit at cost 1, CORS headers). With a `cors_allow_origin` that names one origin, an upgrade whose `Origin` is another one is refused (`403`
`forbidden_origin`); one without `Origin` is not. While three quarters of `max_ws_connections` are open, a client that holds two
sockets gets no more. The concurrency cap and request timeout bound only the handshake, not the session. Messages are JSON **text** frames in
both directions. Frames carry notices; amounts and prices inside them are strings.

### 4.1 Client messages

| Message | Effect |
|---|---|
| `{"op":"subscribe","channels":["fills","book:<token>"]}` | Adds channels. Reply `subscribed`. |
| `{"op":"unsubscribe","channels":["fills"]}` | Removes channels (names that are invalid or not subscribed are ignored). Reply `unsubscribed`. |
| `{"op":"ping"}` | Reply `{"type":"pong"}`. Counts as activity for the idle timer. |

Channel names (ids are 64 hex characters, case-insensitive on input, lowercase in frames):

| Channel | Frames | Meaning |
|---|---|---|
| `health` | `cursor`, `health` | Indexer progress (below). |
| `reorg` | `reorg` | A batch reverted blocks. |
| `fills` | `fill` | Every fill. |
| `fills:<token>` | `fill` | Fills of one token. |
| `book:<token>` | `book` | The token's books may have changed. A pair order's change is a `book` notice for both its tokens. |
| `order:<covenant id>` | `order` | The order changed (created, filled, closed, reverted). |

Anything else is an error string in the `subscribed` reply (`unknown channel \`x\``, `invalid channel \`book:zz\`: id must be 64
hex characters`). The cap is `max_ws_subscriptions` (default 64) distinct channels per connection: past it, the reply's `errors`
holds "subscription limit of 64 reached" and **the rest of that request's names are not processed**; re-subscribing a channel
already held is fine at the cap.

### 4.2 Server frames

Control replies have no `channel`; feed frames have `{"channel","type","data"}`.

| Frame | Shape |
|---|---|
| `subscribed` | `{"type":"subscribed","data":{"channels":["fills","book:<token>"],"errors":[]}}`. `channels` is the **whole** subscription set now (sorted: `health`, `reorg`, `fills...`, `book:...`, `order:...`), `errors` the strings for names that failed. |
| `unsubscribed` | `{"type":"unsubscribed","data":{"channels":[...]}}` (the whole set now). |
| `pong` | `{"type":"pong"}` |
| `error` | `{"type":"error","data":{"message":"invalid json"}}`; other messages: `unknown op`, `binary frames are not supported`. No code field. The connection stays open. |
| `resync` | `{"type":"resync","data":{"missed_events":12}}`. The client fell behind the server's broadcast buffer (1,024 batches) and missed events. |
| `fill` (channels `fills`, `fills:<token>`) | `{"channel":"fills","type":"fill","data":{"order":"<hex32>","token":"<hex32>","side":1,"price":"250000","amount":"2000","payout":"5000","txid":"<hex32>","block":"<hex32>","daa":995}}`. `price`, `amount`, `payout` are decimal strings; `price` (the order's limit) is `null` for a pair order or a conditional kind, `payout` is `null` unless an ask was filled (section 3.10); `token` may be null; `side` (1 an ask was filled, 2 a bid) and `daa` are numbers. One frame per fill. |
| `book` | `{"channel":"book:<token>","type":"book","data":{"token":"<hex32>","cursor_daa":995}}` |
| `order` | `{"channel":"order:<id>","type":"order","data":{"covenant_id":"<hex32>","cursor_daa":995}}` |
| `reorg` | `{"channel":"reorg","type":"reorg","data":{"reverted_blocks":1,"added_blocks":2,"cursor_daa":995}}`, only for batches with `reverted_blocks > 0`. |
| `cursor` (channel `health`) | `{"channel":"health","type":"cursor","data":{"cursor_hash":"<hex32>","cursor_daa":995,"added_blocks":2,"reverted_blocks":0}}`, one per published batch. |
| `health` (channel `health`) | `{"channel":"health","type":"health","data":{"state":"following","cursor_daa":995,"node_daa":997,"lag_daa":2}}`, periodically (below). `node_daa` and `lag_daa` may be null. |

**`book` and `order` frames are notices**: they carry no book or order content. Refetch the REST resource
(`/v1/books/{token}`, `/v1/orders/{id}`). Batches that change nothing KOB cares about (no order, fill or revert) publish no event,
so `cursor` frames are not a per-block heartbeat; use the periodic `health` frame for liveness.

### 4.3 Limits, idle close and caps

| Rule | Value (config key) | Behaviour |
|---|---|---|
| Message size | 4,096 bytes per message and per frame | The server accepts no larger message or frame (the WebSocket layer enforces both limits; the close code for an oversized frame is the library's, not set by KOB). Keep subscribe lists short (a channel name with an id is about 70 bytes). |
| Client message rate | `ws_client_msgs_per_sec`, default 20 | Every inbound message (text, binary, ping, pong) counts in a one-second window; over it the server closes with code **1008** "message rate exceeded". |
| Idle | `ws_idle_timeout_ms`, default 60,000 | A session that sent no **text** message (a subscription change, `{"op":"ping"}`, or any other text frame) for that long is closed with code **1000** "idle". Protocol Ping/Pong frames do not count, nor do binary frames. The check runs on the server's tick, so the close comes between 60 and 75 s of silence at the default. Send `{"op":"ping"}` at least every 30 s to be safe. |
| Server tick | min(15 s, idle timeout / 4) | Each tick the server sends a protocol Ping frame, and the `health` frame to sessions subscribed to `health`. Answer protocol Pings (most clients do it automatically). |
| Slow reader | 10 s per frame | A frame that cannot be written within 10 s ends the session (no close frame). |
| Shutdown | | The server sends a close with code **1001** "server shutting down". |
| Subscriptions | `max_ws_subscriptions`, default 64 | Per connection. |
| Connections, total | `max_ws_connections`, default 2,000 | Over it, the upgrade is refused: `503` `ws_capacity`, `Retry-After: 5`. |
| Connections, per client | `max_ws_per_ip`, default 20 | Counted per client address (IPv6 per `/64`, `rate_limit.ipv6_prefix_bits`). Over it: `429` `ws_per_ip_limit`, `Retry-After: 5`. |
| Connections, per IPv6 site | `max_ws_per_site`, default 200 (0 = off) | All `/64`s of one `/48` (`rate_limit.ipv6_site_prefix_bits`) together. Over it: `429` `ws_per_site_limit`, `Retry-After: 5`. |

The WebSocket caps use the resolved client address (section 5.4), and trusted proxies get no exemption from them. A WebSocket
is counted against these caps, not against `max_connections` (the HTTP connection cap), once upgraded.

### 4.4 Resync and reconnecting

The server keeps no history for a session and replays nothing. After a `resync` frame, after any disconnect (idle close, rate
close, restart, network), or on first connect:

1. Reconnect (back off on `429`/`503` using `Retry-After`) and resubscribe: the subscription set is per connection and starts
   empty.
2. Refetch everything you display from REST: books (`/v1/books/{token}`), the orders you track (`/v1/orders/{id}`), recent fills
   (`/v1/fills`, keeping `next_cursor`/`before` to fill any gap).
3. Subscribe **before** refetching, so a change between the fetch and the subscribe is not lost; then treat each `book` / `order`
   notice as "refetch".
4. A `reorg` frame means the chain reorganised: fills you saw may have been reverted; re-read what matters, and use `settled`
   to decide when to trust a fill.

A minimal session:

```
> {"op":"subscribe","channels":["health","fills:<token>","book:<token>","order:<covenant id>"]}
< {"type":"subscribed","data":{"channels":["health","fills:<token>","book:<token>","order:<covenant id>"],"errors":[]}}
< {"channel":"book:<token>","type":"book","data":{"token":"<hex32>","cursor_daa":995}}
< {"channel":"fills:<token>","type":"fill","data":{"order":"<hex32>","token":"<hex32>","side":1,"price":"250000","amount":"2000","payout":"5000","txid":"<hex32>","block":"<hex32>","daa":995}}
> {"op":"ping"}
< {"type":"pong"}
```

## 5. Errors and limits

### 5.1 Error envelope and codes

Every error the handlers and the guard produce is JSON:

```json
{ "error": { "code": "bad_request", "message": "limit must be a positive integer" } }
```

| HTTP | `code` | When | `Retry-After` |
|---|---|---|---|
| 400 | `bad_request` | A malformed parameter: not 32 bytes of hex, not an integer, bad `status` / `side` / `interval` / `aggregate` / `spent`, `limit` not a positive integer, invalid `cursor`, `to` not after `from`, `base == quote`, missing `owner` and `token`, an address where hex is required. The `message` says which. | no |
| 404 | `not_found` | Unknown path ("no such route", also `/v1/metrics` when `metrics = false`); unknown order ("unknown covenant id"); no declaration; a transaction of which the index tracks no output (3.25). | no |
| 404 | `not_kept`, `spent` | `GET /v1/txs/{txid}`: the index tracks an output of the transaction but does not keep it, or every tracked output of it is spent and final (3.25). | no |
| 429 | `rate_limited` | The rate limit (section 5.2), or the report limits of `POST /v1/logo-reports` (section 3.19). | seconds, at least 1 |
| 429 | `ws_per_ip_limit` | WebSocket upgrade over the per-client cap. | 5 |
| 429 | `ws_per_site_limit` | WebSocket upgrade over the per-IPv6-site cap. | 5 |
| 500 | `internal` | A database or serialisation error ("internal error"); logged server side. | no |
| 503 | `overloaded` | `max_concurrent_requests` requests already in flight (rejected at once, not queued), or the client's own requests in flight and waiting are full (section 5.3). | 1 |
| 503 | `db_busy` | SQLite reported the database busy or locked ("database busy, retry shortly"). | 1 |
| 503 | `storage` | `GET /v1/orders/{covenant_id}` met a fault of the store itself (I/O, corruption, a full disk, memory): the order is not unknown, retry. An order the view cannot render is a `404` ("this order cannot be shown"). | 1 |
| 503 | `read_budget` | The read ran past its budget of work (5,000,000 SQLite steps or 1.5 s of read time per request, `docs/ops/api-bounds.md`, "The read budget"); a cached key that hit it is refused for a second. No honest read comes near it. | 1 |
| 503 | `ws_capacity` | WebSocket upgrade over `max_ws_connections`. | 5 |
| 504 | `timeout` | The request ran longer than `request_timeout_ms` ("request timed out"). | no |
| 413 | (none) | A `POST /v1/logo-reports` body over 1024 bytes; the framework's own answer, not the envelope. | no |
| 405 | (none) | A method other than GET (or POST on the report route) on a known path; the framework's own empty answer, not the envelope. | no |
| 503 | (none) | A connection over a transport cap (section 5.5): a bare `HTTP/1.1 503` with `retry-after: 1`, an empty body, and the connection closed. | 1 |

Clients should branch on the HTTP status and `code`, not on `message` text. WebSocket protocol errors are `error` frames
(section 4.2) and close codes (4.3), not this envelope.

### 5.2 Rate limit

Token buckets, applied by the guard before anything else (so `OPTIONS` preflights, `404`s and WebSocket upgrades consume tokens
too; WebSocket messages after the upgrade do not, they have their own cap).

| Bucket | Refill (`rate_limit.*`) | Burst | Default |
|---|---|---|---|
| per client | `per_ip_rps` | `per_ip_burst` | 20 per second, burst 60 |
| per IPv6 site (`/48`, in addition) | `per_site_rps` | `per_site_burst` | 100 per second, burst 300 (IPv6 clients only) |
| global | `global_rps` | `global_burst` | 500 per second, burst 1000 |

* A request takes **1 token** from each bucket, or `heavy_route_cost` (default **5**; capped at the bucket's burst) when its path
  starts with `/v1/candles/`, `/v1/quotes/`, `/v1/stats/`, `/v1/depth/`, `/v1/trades/`, `/v1/books/`, `/v1/token-utxos`, `/v1/strays` or
  `/v1/pairs` (which includes all four pair routes), `/v1/fills`, `/v1/token-events`, or is `/v1/orders` (the list) or `/v1/txs` (a
  batch of transactions). Everything else, including `/v1/orders/{id}` and its events, `/v1/txs/{txid}`, `/v1/tokens*`, `/v1/health*`, `/v1/metrics`, `/v1/logo-*` and `/v1/ws`, costs 1. With the defaults a client can burst 12 heavy requests
  and sustain 4 per second.
* Order of charging: the client bucket, then the site bucket, then the global bucket; a request refused by an earlier bucket does
  not charge the global one, so a limited client cannot drain everybody else's share. A busy client (above a quarter of its own
  rate or half its burst) takes from the global bucket only while it is more than half full, so a few addresses at their own
  limit cannot lock everyone else out.
* A refused request gets `429` `rate_limited` and `Retry-After: N` where N is the whole seconds (rounded up, at least 1) until
  the missing tokens exist.
* `per_ip_rps = 0` disables the per-client and site buckets; `global_rps = 0` disables the global bucket.
* Buckets of idle clients expire after `bucket_ttl_secs` (600); at most `max_tracked_clients` (100,000) clients are tracked, the
  oldest are evicted first.
* The client is the resolved client address (section 5.4); IPv6 clients are keyed by their `/64` (`ipv6_prefix_bits`).

### 5.3 Request timeout and concurrency

* `max_concurrent_requests` (default 256) requests may be in flight; the next one is answered `503 overloaded` immediately.
  `/v1/health`, `/v1/health/ready` and `/v1/metrics` answer from memory and take no place in it, so they answer while it is
  full (finding R4C2-1).
* With the per-client rate limit on, one client (its rate-limit key: an IPv4 address or an IPv6 `/64`) may have 8 requests in
  flight, and the `/64`s of one IPv6 `/48` site 32 together. A request past them waits for one, at most 2 s, holding no place
  in the 256 while it waits; at most 24 requests of a client (96 of a site) wait, and one more, or one whose wait runs out, is
  answered `503 overloaded` (`Retry-After: 1`), to that client only. So a page may send its 12 to 20 reads at once. A client
  has 1 read on the light lane and 2 on the heavy lane at once; a further read of the same client waits for one of them at most
  2 s, then is answered `503 overloaded`. It takes 32 client keys (IPv4 addresses or IPv6 sites) that each keep 8 requests in
  flight to fill the 256, however long they wait; health answers even then.
* A request that runs longer than `request_timeout_ms` (default 10,000) is answered `504 timeout`. The wait for a free
  read-pool connection counts. An abandoned uncached read is cancelled (not started if still queued; interrupted if running) and
  its connection returns to the pool. A read the response cache shares (section 5.6) is not: it runs on for the others who ask
  for the same key, under the heavy-read permit of the client that started it: its wait for a read connection has no
  deadline, and the read itself is interrupted after 20 s.
* Reads run on `read_pool_size` (default 4) database connections, plus one more "light lane" connection for the reads bounded by a
  few index lookups (`/v1/health` counters, `/v1/orders/{id}` and its events, the declaration), so those never queue behind
  heavy reads. Independent of the request timeout, a single pooled read is interrupted by the database after 20 seconds
  (it would surface as `500 internal` only if `request_timeout_ms` were set above that).
* The 24 h stats read at most 20,000 fills of their window (`window_truncated` says when cut). The candles (and the pair
  candles and quotes) answer in whole buckets from the aggregates the indexer keeps, at most `limit` rows, and read no fills;
  a store without them (a lean store) reads at most the newest 30,000 fills of the window and says `truncated`.

### 5.4 Client address, proxies

The client is the socket peer unless that peer is in `trusted_proxies` (CIDR or bare IP). Only then is the forwarding header
(`client_ip_header`, default `x-forwarded-for`) consulted: for `x-forwarded-for` the **right-most address that is not itself a
trusted proxy** is used (everything to its left can be spoofed; all header lines are read right to left); for any other header name the value is read as a single address, and a repeated header is ignored. A missing or malformed
header falls back to the peer. IPv4-mapped
IPv6 addresses are treated as IPv4. Behind a proxy or CDN without `trusted_proxies`, every user shares one client's limits.
A non-loopback `listen` with no `trusted_proxies` logs a warning at start. An invalid `trusted_proxies` entry stops the start
with a configuration error. Example for Cloudflare Tunnel: [ops/chart-server.md](ops/chart-server.md), section 3.

### 5.5 Connection limits (below the guard)

The transport bounds connections that never complete a request:

| Rule | Config (default) |
|---|---|
| Request head must arrive in time (also the keep-alive idle limit between requests); slow-header connections are closed without an answer | `header_timeout_ms` (10,000) |
| A response write that makes no progress closes the connection; 0 = off | `write_timeout_ms` (30,000) |
| Open HTTP connections | `max_connections` (4,096) |
| Open HTTP connections per peer address (IPv6 per `/64`); 0 = no cap | `max_connections_per_ip` (64) |
| Open HTTP connections per IPv6 site (`/48`); 0 = no cap | `max_connections_per_site` (512) |

Trusted proxies are exempt from the per-address and per-site HTTP caps (every client behind them shares their address). A
connection over a cap gets the bare `503` of section 5.1 and is closed. These caps see the socket peer, not the forwarded client.

### 5.6 Response cache

`/v1/tokens`, `/v1/books/{token}`, `/v1/pairs`, `/v1/pairs/{base}/{quote}/book`, `/v1/candles/{token}`, `/v1/quotes/{token}`, `/v1/stats`, `/v1/stats/{token}`
and `/v1/depth/{token}` are kept in a response cache per **data generation** of the store (the generation moves after every
committed batch, revert, operator import and possibly-frozen flag). The key is the request's parameters plus, for the reads that
depend on the clock (books, pairs, pair books, stats, depth), the node's DAA score and the wall-clock second, so a cached body is
byte for byte what the request would have computed. The books, the depth and the pair books are computed at a `depth` (`levels`) of 20, 50, 100 or 200, the first at or above the one asked (at most `max_page_size`), and the answer is cut to the levels asked: the same levels as a direct read for the book (the reads are exact by price), at least as complete for the depth and the pair book (a larger read merges more rows into a per-basis level and walks more route orders).
Concurrent requests of one key wait for one read; a failed read is not kept. The read is started by the first request (which
needs a heavy read of its own client free within 2 s, section 5.3) and then runs on its own: a request that goes away does not
stop it, and the others do not wait for the first client's other reads (finding R4C2-3). At most 1,024 bodies and 32 MiB per generation are
held; a new key past either bound evicts the least recently used bodies. This is invisible to clients except as lower latency: it adds no header and no staleness beyond the store's own.

### 5.7 Cache-Control

Every **successful** (200) answer to a GET carries a `Cache-Control` by the route and the question, so a CDN in front of a public indexer
(`ops/chart-server.md`, section 3) keeps repeated reads and the origin serves each distinct one about once per TTL. `max-age` and `s-maxage` are always equal.

| Class | Routes | `Cache-Control` |
|---|---|---|
| live | `/v1/books/{token}`, `/v1/depth/{token}`, `/v1/orders` (every filter, `maker=` lists included: public chain data keyed by the URL), `/v1/orders/{id}`, `/v1/orders/{id}/events`, `/v1/fills`, `/v1/trades/{token}`, `/v1/strays`, `/v1/token-utxos`, `/v1/token-events`, `/v1/pairs/{base}/{quote}/book` and `/fills` | `public, max-age=1, s-maxage=1` |
| open candles, token stats | `/v1/candles/{token}`, `/v1/quotes/{token}` and `/v1/pairs/{base}/{quote}/candles` unless closed (below); `/v1/stats/{token}` | candles `public, max-age=3, s-maxage=3`; stats `max-age=2, s-maxage=2` |
| lists | `/v1/tokens`, `/v1/pairs`; `/v1/stats` | `public, max-age=5, s-maxage=5, stale-while-revalidate=5`; the totals 10 and 10 |
| declarations | `/v1/tokens/{id}/declaration` | `public, max-age=60, s-maxage=60` |
| one transaction | `/v1/txs/{txid}`: the fields served under an id are the ones the id commits to, so they never change; a reorg can only take the transaction out of the store, and that answer is a `404` (`no-store`). The batch `/v1/txs?ids=` is live (an id missing now may be kept later) | `public, max-age=86400, s-maxage=86400` |
| price | `/v1/price/kas-usd` (only with `usd_price`; the upstreams are asked at most once a minute) | `public, max-age=60, s-maxage=60` |
| closed candles | a candles or quotes query with a `to` at least one hour in the past: no bucket in it can change | `public, max-age=3600, s-maxage=3600` |
| never | `/v1/health`, `/v1/health/ready`, `/v1/metrics`, `/v1/ws`, `POST`, every non-200 answer (errors, 429, 503), and any request that has the query parameter `_nc` | `no-store` |

`GET /v1/logo-blocklist` keeps its own `public, max-age=5`. **Bypass:** a client that has just changed something itself (placed, cancelled, amended or refunded an order)
asks for what it affects with `_nc=<anything unique>`: the server ignores the parameter, a CDN keys its cache on the whole query so a new value is a miss, and the answer is
`no-store`, so nothing piles up under such keys. A closed range is only claimed for a `to` an hour back because a fill reaches the store minutes after its block at most; a
reorg deeper than that is not expected on the chain these routes read.

## 6. The `[api]` configuration

The `[api]` table of the executor's configuration file (`kobd.toml`; `kobd --indexer --config ...`), with the nested
`[api.rate_limit]` table. All keys are optional; an unknown key in either table is refused at start. `--listen` and `--no-api`
override `listen` and `enabled`, `--usd-price` (or `KOB_USD_PRICE=1`) turns `usd_price` on. Defaults are those of `config.rs`.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Serve the read API. |
| `listen` | `127.0.0.1:8090` | Socket address to bind. |
| `trusted_proxies` | `[]` | Peers (CIDR or bare IP) allowed to set the forwarded-client header (your reverse proxy or CDN). |
| `client_ip_header` | `"x-forwarded-for"` | Header carrying the client address behind a trusted proxy (any other name is read as a single address). |
| `max_concurrent_requests` | `256` | Requests in flight; over it `503 overloaded`. |
| `request_timeout_ms` | `10000` | Per-request deadline; over it `504 timeout`. |
| `header_timeout_ms` | `10000` | Time for a request head to arrive (and keep-alive idle limit). |
| `write_timeout_ms` | `30000` | A write with no progress for this long closes the connection; 0 = off. |
| `max_connections` | `4096` | Open HTTP connections (an upgraded WebSocket counts against `max_ws_connections` instead). |
| `max_connections_per_ip` | `64` | Open HTTP connections per peer (IPv6 per `ipv6_prefix_bits`; trusted proxies exempt); 0 = no cap. |
| `max_connections_per_site` | `512` | Open HTTP connections per IPv6 site (`ipv6_site_prefix_bits`); 0 = no cap. |
| `max_ws_connections` | `2000` | Open WebSocket connections. |
| `max_ws_per_ip` | `20` | WebSocket connections per client address (IPv6 per `ipv6_prefix_bits`). |
| `max_ws_per_site` | `200` | WebSocket connections per IPv6 site; 0 = no cap. |
| `ws_idle_timeout_ms` | `60000` | Close a session that sent no text message (a subscription change or `{"op":"ping"}`) for this long. |
| `ws_client_msgs_per_sec` | `20` | Inbound messages per second before the client is disconnected. |
| `max_ws_subscriptions` | `64` | Channels per WebSocket connection. |
| `read_pool_size` | `4` | Read connections (plus one light-lane connection). |
| `max_page_size` | `200` | Cap of `limit` / `depth` / `levels` on list responses. |
| `cors_allow_origin` | unset | Value of `Access-Control-Allow-Origin`; unset = no CORS headers and `OPTIONS` is `405`. |
| `metrics` | `true` | Serve `GET /v1/metrics`; `false` removes the route (`404`). |
| `usd_price` | `false` | Serve `GET /v1/price/kas-usd` (section 3.22): the indexer then asks CoinGecko (and, if that fails, four exchanges) for the KAS price at most once a minute, only while a client asks. Off, the route is `404` and the indexer makes no call to any price site. `--usd-price` or `KOB_USD_PRICE=1` turn it on for one start. |
| `executor_funds` | `false` | `kobd --executor`: show the hot key's balance (`executor.funds_sompi`, `spendable_sompi` of `/v1/health`, `kob_matcher_funding_sompi` and `kob_matcher_funding_total_sompi` of `/v1/metrics`) on the read API. Off (the default), the API leaves them out on any listener (`executor.funds_hidden: true`): a loopback listener may be served to the public by a proxy or a tunnel. The status line, `kobd address-balance` and the metrics file show the balance. |
| `rate_limit.per_ip_rps` | `20.0` | Sustained requests per second per client; 0 disables rate limiting per client (and site). |
| `rate_limit.per_ip_burst` | `60` | Burst per client. |
| `rate_limit.global_rps` | `500.0` | Sustained requests per second across all clients; 0 = unlimited. |
| `rate_limit.global_burst` | `1000` | Global burst. |
| `rate_limit.bucket_ttl_secs` | `600` | Idle time after which a client bucket is forgotten. |
| `rate_limit.max_tracked_clients` | `100000` | Hard cap on tracked clients. |
| `rate_limit.ipv6_prefix_bits` | `64` | IPv6 clients are limited and capped per this many leading bits (48 groups a site). |
| `rate_limit.ipv6_site_prefix_bits` | `48` | IPv6 clients also share a bucket and caps per this wider prefix; 0 disables the site bucket and site caps. |
| `rate_limit.per_site_rps` | `100.0` | Sustained requests per second of one IPv6 site. |
| `rate_limit.per_site_burst` | `300` | Burst of one IPv6 site. |
| `rate_limit.heavy_route_cost` | `5` | Tokens a heavy read costs (section 5.2); a light request costs 1. |

### The `[logo_reports]` table

Top-level table of the same file (section 3.19). Unknown keys are refused.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Serve `POST /v1/logo-reports` and `GET /v1/logo-blocklist`; off, both are `404`. |
| `cooldown_secs` | `21600` | After the operator restored a token, reports for it are only recorded for this long. |
| `per_client_per_hour` | `5` | Reports one client may file per hour; 0 = none. |
| `max_per_day` | `200` | Reports that newly hide a logo, from all clients together, per 24 hours; 0 = none. |
| `max_pending` | `20` | Logos hidden by reports and not yet reviewed (`restore`, `hide`), at most; past it a report that would hide one more is `429`; 0 = none. |
| `origins` | `[]` | Origins whose pages may report (`["https://kob.example"]`); empty: `cors_allow_origin` if it names one origin, else no browser report. |

The state lives in the indexer's database (`logo_blocklist`, `logo_reports`), is not derived from the chain, and is not rebuilt by
`kobd db replay` (use `kobd logo-reports export` before and `import` after).

### The `[logo_votes]` table

Top-level table of the same file (section 3.19b). Unknown keys are refused. The rule itself (3 voters, hidden at -1) is not a key.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Serve `POST` and `GET /v1/logo-votes`; off, both are `404`. |
| `pow_bits` | `20` | Leading zero bits of a vote's proof of work (at most 32); about 2 s in a desktop browser. |
| `interval_secs` | `86400` | One vote per wallet across all logos per this long. |
| `min_history_secs` | `604800` | The voting address's KOB history (first order or token output) must be at least this old (7 days), and older than the token. |
| `per_client_per_hour` | `20` | Votes one client may cast per hour; 0 = none. |
| `max_per_day` | `20000` | Votes from all clients together per 24 hours; 0 = none. |
| `origins` | `[]` | Origins whose pages may vote; empty: `[logo_reports] origins`, else `cors_allow_origin` if it names one origin. |

Every accepted vote is kept for good with its signature (`logo_votes`; the totals in `logo_vote_totals`). Not derived from the chain:
`kobd logo-reports export` (format `kob-logo-reports/2`) carries the votes, and `import` loads them.

Related top-level keys that shape what the API reports: `settle_depth_daa` (100), `daa_per_second` (10), `lag_alarm_hours`
(`[1, 6, 12, 24]`), `max_lag_secs` (30).

A public read server behind a tunnel (see [ops/chart-server.md](ops/chart-server.md)):

```toml
[api]
listen = "127.0.0.1:8090"
trusted_proxies = ["127.0.0.1", "::1"]
client_ip_header = "cf-connecting-ip"
cors_allow_origin = "*"
metrics = false
```

## 7. Compatibility

What the code and the docs support, and no more:

* **Status.** The project is in open review (no external audit) and its README says "Interfaces, encodings and artifact ids can still change". No
  deprecation policy, version negotiation or release-by-release API changelog is documented. The path prefix is `/v1`.
* **Conventions the code names as its contract.** `indexer/reads.rs` labels these "stable API contract": ids, hashes and keys are
  lowercase hex; every sompi amount and token base-unit quantity is a decimal string; prices and tips are sompi per whole token;
  scales, counts, DAA scores, block sequence numbers and indices are JSON numbers; views derived from a chain position carry
  `confirmations` and `settled`. This document relies on exactly these.
* **Shapes can change.** They have before (the WebSocket `fill` amounts became decimal strings; `/v1/receipts` is retired
  and answers `404`; [ops/indexer.md](ops/indexer.md), section 5.0). Treat any release as able to change a shape, check `version`, `commit` and
  `payload_version` of `/v1/health` against the release you integrate with ([ops/release.md](ops/release.md), section 7), and
  pin your client to a tested build.
* **Defensive client habits** (advice, not a promise): ignore fields you do not know; treat an absent optional field as `null`
  (these are omitted when they do not apply: health `history_from_daa`, `catch_up`, `backfill`, `gaps`, `nodes`; token
  `decimals_source`, `program_ambiguous`, `candidate_templates`, `declaration`; order `placed_state`, `custody`, `delivery`, `delivery_mode`, `bought`, `topup_tip`, `recv_threshold`, `bought_custody`, `strays`,
  `strays_total`, `frozen_reason`, `children`, `children_total`, `pair`; pair `stop_price`, `prefund`, custody `utxo` and
  `ok`; token UTXO `state`, `program`, `foreign`); parse amounts as arbitrary-precision integers; never assume a list is complete
  without following `next_cursor`.
* **Numbers that depend on the operator.** Page caps, rate limits, timeouts and connection caps are operator configuration
  (section 6); a public server may set stricter values than the defaults here.
