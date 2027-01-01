# KOB executor: operations guide

`kobd` (the KOB daemon; its files are `kobd.toml`, `kobd.log` and `kob-operator.key`, in its own folder or `$KOBD_DIR`; an older build's `kob-executor.toml` and `kob-executor.log` are not read, rename them; the Cargo package is `kobd`, in `crates/kobd`) is one binary with two roles, the **Executor** and the **Indexer**, started with role flags. It follows a Kaspa node's selected chain,
indexes every KOB order into a reorg-safe database, serves a read API (REST +
WebSocket), and, with the operator's hot key, matches crossing orders (arming and triggering stops inside its batches) and keeps them (refund,
kill, close). Its keepers also release the automatic creator locks that are due, for a 0.01 KAS tip each out of the lock
coin (`docs/spec/creator-lock-auto.md`; the operator's own KAS input comes back with the tip, the fee is the coin's and at
most 0.02 KAS, within `--fee-max-tx-kas`). The normative rules are `docs/spec/matcher.md`, `docs/spec/order-types.md` and
`docs/spec/kob1-payload.md`; this guide covers operation.

Both token families are handled end to end: **KCC-20** (112-byte token state, owner scheme `0x04`
custody) and **KRON** (46-byte token state, `id_type` 2 custody, no extension commitment, 4 token inputs / 5
outputs of at most 1e9 units per transaction). The KRON order kinds (`KobAskKron`, ..., `KobIfdAskKron`) are
indexed, listed, matched and kept like their KCC-20 twins; a book is one family's token. A pair order (`KobPair`, `KobCondPair`,
`KobIfdPair`) names the family of each of its two tokens in its state.

| Start / command | Runs | Key | Reads its book from |
|---|---|---|---|
| `kobd --executor` | indexer + read API + matcher + keepers, one process, lean store | operator hot key | the indexer's own store (in process) |
| `kobd --executor --indexer` | the same over a full store with the record log | operator hot key | the indexer's own store (in process) |
| `kobd --indexer` | indexer + read API | none | the node |
| `kobd config check` | the configuration read offline: what a start would use, and `PROBLEM:` lines (exit 1) for what it would refuse; no node is contacted, nothing is written | none (the key file's access and funding address are reported, never the secret) | `kobd.toml` |
| `kobd db <tool>` | the database tools of a data directory (`info`, `migrate`, `replay`, `export-orders`, `export-book`, `import-orders`, `rebase`, `fetch-declarations`); `kobd db info [--json]` is read-only and offline and works next to a running executor | none | the data directory |
| `kobd logo-reports` | the token-logo reports of a data directory (`list`, `restore`, `hide`, `export`, `import`) | none | the data directory |
| `match`, `keep` | matcher, keepers | operator hot key | a book snapshot file (`--book-file`) |
| `x402` | x402 facilitator (verify, settle) | none | no book; finality from the node's UTXO set |
| `setup` | the interactive first run: writes `kobd.toml` next to the binary, then starts it | makes or names the hot key | - |

`kobd --executor --x402-config <file>` adds the x402 facilitator to the one process (A.6).

The guide has three parts: **A** runs everything in one process (`kobd --executor`); **B** is the indexer
(node, resources, storage, API, runbook), in [`indexer.md`](indexer.md); **C** is the Executor's matcher and keepers (economics, keys,
flags, metrics). Section numbers in B and C are stable (B 7.4 is the gap runbook).

Status labels: **[F]** verified (code, test, or measured), **[I]** inference or estimate that must
be measured during the TN10 soak, **[U]** unknown.

## Quick start (operators)

Build `kobd` of your network from source (`cargo build --release --locked -p kobd --features deploy-tn10`, or
`deploy-mainnet`) or download a release archive and check its hash, put it in a folder of its own and start it without
arguments (a double click on Windows): the setup chooses the node (public nodes through the Kaspa resolvers by default, or a
local rusty-kaspa node with `--utxoindex --rpclisten-json=default`) and the roles. The commands of a source build are in
`docs/ops/run-from-source.md`; the step-by-step page is `docs/ops/executor-quickstart.md`.

* **Without arguments** the binary looks for `kobd.toml` in its own directory. With one, it runs the file's
  `[launch]` role exactly as `kobd --executor --config kobd.toml [--key-file ...] [--pause-file ...]
  [--x402-config ...] [args ...]` (or `--indexer`) in that directory, and prints that command line first. Without one, on a terminal, it
  runs `kobd setup`; with no terminal (a service, a pipe) it refuses and says why. When a start without
  arguments fails on a terminal, the window waits for Enter before it closes.
* **`kobd setup`** (`--dir` another directory, `--no-start` write only) asks, Enter taking the default: the node (first choice, the default: the public Kaspa nodes, two cross-checked, `rpc_url = "resolver"`; for an own node it asks the URL, default `ws://127.0.0.1:18110` mainnet / `ws://127.0.0.1:18210` testnet-10: rusty-kaspa v2.1.0
  `--rpclisten-json=default`), checked at once (`getServerInfo`: network, sync, UTXO index, with the node command line on
  a failure); the roles
  (the **Executor**; the **Indexer**; or **Executor and Indexer**, both in one process: the Indexer's full history, record log and read API, `lean = false`, plus the Executor with a key, with a warning that the public API and the signing key then live on the same machine, so a public server should prefer separate machines; `--executor`, `--indexer` or both skip the question); the data directory (`kob-data`); the hot key (a new one from the OS CSPRNG into `kob-operator.key`, owner-only
  from creation: mode `0600`, on Windows one ACL entry for the current account, checked as every start checks it; an
  existing key file is offered again and never replaced; the secret is never printed); it shows the address, waits for at
  least 100 KAS (Enter skips) and asks for the x402 facilitator (off by default). It prints the line that starts it (`<program> --executor`, plus `--config <file>` when the folder is not the program's own). A build without a pinned registry
  (testnet-10) also gets `kob-tokens.json`: the embedded registry's programs for its network and no token entries, so every
  order of a supported program is listed by the API (`indexer.md` B 4, *Token allowlist*; the web app's market list keeps the tokens with no ticker and no
  declared decimals behind "Show N token(s) without a name"). This is the no-curation policy, not a convenience: KOB lists
  no token by name and refuses none for what it is, exactly as the mainnet build lists with its pinned registry; the mainnet
  token entries are left out because they name mainnet covenant ids (facts that do not exist on testnet-10).
* **`kobd.toml`** is an ordinary `--config` file (B 4) plus the `[launch]` table (`role = "run" | "index"`,
  `key_file`, `pause_file`, `x402_config`, `args`); other commands given it as `--config` ignore `[launch]`. Paths are
  relative to the file.
* **The roles** are the **Executor** (the matcher and the keepers, with a key; lean storage and the fast start) and the **Indexer**
  (the full history, the record log and the read API; no key). `kobd setup --executor`, `--indexer` or `--executor --indexer`
  (also `setup --non-interactive`; the old `--role match|index|index,match` is gone and refused) chooses them, and the file
  records them in its header (`# Roles: ...`). **Executor and Indexer** is one process that serves the archive API and trades with
  a key: the configuration is the Executor's (`[launch] role = "run"`, `key_file`, `pause_file`, `fast_start = true`, `log_file`) with
  `lean = false` written out, so the store keeps the full history and the record log is on (the `[records]` default), with no lean cap;
  it needs the node's UTXO index like the Executor. The disk grows like an Indexer's (quick start, section 4). The fast start applies:
  the Executor trades within seconds on a tip store while the full history is indexed, and until the full store has caught up the API
  answers from the tip store (`book_complete: false`, A.1.1). The public API and the signing key live on the same machine: for a
  public server run an Indexer-only host for the API and an Executor on another machine instead. `kobd --executor`,
  `--indexer` or both starts the configuration after checking it was set up for exactly these roles (mismatched flags are refused; options on the command line are added after the file's, a later option wins); plain
  `kobd` runs it whatever its roles. `/v1/health` names the roles of the process (`roles`: `["executor"]` for the Executor (lean store),
  `["executor", "indexer"]` for the Executor and Indexer, `["indexer"]` for the Indexer) and the metrics carry
  `kob_role{role="executor"|"indexer"}` (1 for each role that runs); `lean` tells whether the history is kept.
* **Status line**: both roles log `status: ...` every `--status-secs` (10, as kaspad; 0 off): the indexer's state and lag,
  `sent N, final N, pending N, profit X KAS` (the profit of the final ones), the funds, and a `WARNING:` list (node not synced or
  unreachable, paused, waiting for the indexer, funds below `--low-funds-kas`, rejections). A dry run is a mode shown in front,
  `dry run (nothing is submitted) | ...`, not a warning; the build is logged once at the start, not on every line. The per-batch
  (`applied batch`) and per-tick (`tick`) lines are `DEBUG` (`RUST_LOG=kobd=debug`); `INFO` keeps the status line and the
  state changes (submitted, final, ...), and a repeated `skipped` reason is logged at `INFO` only when it first appears.
* **Nodes**: the setup offers public Kaspa nodes (the default, `rpc_url = "resolver"`: a cross-checked pair, Part C,
  *Node*) or the operator's own node (recommended; required for Miner Mode).
* `KOBD_DIR` names another directory than the executable's for both (`crates/kobd/Dockerfile` sets `/data`, its volume).
* Nothing connects anywhere but to the configured node: no telemetry, no fee, no project server, no auto-update.

---

## Part A. One process: `kobd --executor`

```
node (wRPC JSON)
   |  VSPC v2 (High)                          kobd --executor
   v
 follower -> extract -> ingest (SQLite, one atomic commit per batch) -> read API (REST + WS)
                            |
                            +--> store: orders, custody, strays, acceptance of watched txs
                                   |  one read transaction per tick
                                   v
                         matcher + keepers: plan, sign, engine-validate
                                   |  submitTransaction (ids are watched by the follower first)
                                   v
                                 node
```

```
KOB_OPERATOR_KEY_FILE=/etc/kob/operator.key kobd --executor \
  --network testnet-10 --rpc-url ws://127.0.0.1:18210 \
  --data-dir /var/lib/kob-index --tokens /etc/kob/tokens.json --listen 127.0.0.1:8090 \
  --pause-file /etc/kob/pause --metrics-file /var/lib/node_exporter/kob.prom
```

A start from options alone, like this one, has lean storage and fast start (A.1.1), as the `kobd.toml` of `kobd setup`
has: on an empty data directory it trades within seconds. `--no-fast-start` (or `fast_start = false` in a `--config` file)
indexes the history first. Its first log lines say which applies.

### A.1 One store, one follower, one truth

* **The matcher's book is the indexer's store.** `indexer::book::StoreBook` implements the
  matcher's `OrderBookView` over the SQLite tables; each tick reads orders, custody and strays in
  **one read transaction**, so they are of one cursor. The read runs on a read-only connection of its own, on the blocking
  thread pool (`IndexerSource::with_reader`; the x402 intents' book has its own as well): not on the writer's connection,
  not under the ingest lock, not on a runtime worker. It sees one committed batch, as the writer's connection did between
  batches, and the follower commits while it runs (WAL) instead of waiting for it (the read held the lock for 1 to 2.4 s per
  tick on the TN10 soak before it was bounded by the live set, section B 5.5 of `indexer.md`). What is listed is what
  `GET /v1/orders` calls listed: orders whose placement record was verified, whose current state
  was proven against the output's script public key, and (ask side) with exactly one live custody
  UTXO. An order with several custody outputs is left out (fails closed); a missing or wrongly
  sized custody is reported as it is and the matcher's `custody_ok` rejects the order.
* **Strays** are the live token UTXOs owned by an order id that are not its custody. They ride on
  the listed order, are never liquidity, and no matcher or keeper transaction spends them.
* **Day-order deadlines** come from the placement record (`orders.deadline`); **auctions, repeat
  entries and exits** are computed by the matcher from the proven state (`amountLeft`, `armed`,
  `stopPrice`, `rptAmount`, `parent`, `rptUntil`, `rptPrice`), as the API computes its views.
* **Families.** `orders.family` is the KOB1 family byte (1 KCC-20, 2 KRON) and the order's kind names it
  (`KobAsk` / `KobAskKron`). A KRON custody is the one live token UTXO owned by the order id with `id_type` 2
  and `is_minter` 0, exactly `amountLeft` base units; KRON token outputs are read from the
  `next_states` columns every KRON token input carries (each state checked against its output's script
  public key). A `TokenState` carries either layout, so the book, the strays and the matcher's planner
  handle both. The token allowlist may name a token's `family` (`kcc20`, `kron`): an order whose token
  program is of the other family is unlisted with `token_family_mismatch`.
* **Trigger evidence** is not stored separately. A stop arms, ratchets or fills at its trigger only
  in a transaction that also fills a plain resting `KobAsk` / `KobBid`; the matcher plans those next to each other
  (C, "Stops: triggered and armed in the batch"). The indexer records which fill it was on the event
  (`detail.evidence`: input index, the evidence order's covenant id, side 1 ask / 2 bid, its quote) and derives the armed / ratcheted continuation (a
  trailing ratchet's new stop from the quotes of the plain orders the transaction fills).
* **"Done" means accepted.** Before it submits a transaction the runner registers its id with the
  indexer (`Ingest::watch_tx`). After every commit the follower records which chain block accepted
  each watched transaction, and forgets it when a reorg removes that block. Each tick the runner asks
  the store for the acceptance of everything it tracks: *accepted* when a chain block accepts it,
  *final* 100 DAA later, moved back to *pending* (and resent, idempotently) when the block is
  reorged away. There is **no second `getVirtualChainFromBlockV2` follower** in the process, and the
  book and the acceptance cannot disagree about the chain: a transaction the store has not applied
  yet is still pending, so its outpoints stay reserved and are never planned twice.
* **A lagging book plans nothing.** When the store's cursor is more than `--max-book-lag-daa`
  (default: the lag tolerance below, 300 DAA, about 30 s) behind the node's virtual DAA score, the runner builds and submits
  nothing (`kob_matcher_book_stale 1`) and keeps tracking acceptance. A fresh database catching up
  from the pruning point, a stalled follower or a `gap` show up this way instead of as plans against
  spent orders. `0` disables the check.
* **Nothing is planned before the indexer has caught up, or is within the lag tolerance.** The runner plans (matcher,
  keepers, maintenance jobs) only while the store is **caught up** (`following`, the state `/v1/health` reports as
  `caught_up: true`: its last poll left the cursor within 100 DAA of the node, or found nothing new) **or within the
  lag tolerance**: `max_lag_secs` (indexer config, default **30**, `daa_per_second` DAA each: 300 DAA at 10 BPS) and the
  follower is `following` or `catching_up`. `/v1/health` keeps `caught_up` strict and adds
  `within_lag_tolerance` (what the gate uses; true whenever `caught_up` is), `/v1/metrics` and the metrics file
  `kob_indexer_within_lag_tolerance` and `kob_indexer_lag_tolerance_daa`. Why a tolerance: under a heavy load a
  batch takes 10 to 30 s, so the follower reports `catching_up` although its book is seconds old, and a strict gate
  would idle the executor for as long as the flood lasts (the TN10 soak at 400 to 1,400 tx/s paused its bots for 448 s
  at a lag of at most about 30 s). A plan over a view that is a few seconds old is harmless: the covenants enforce every
  order's terms, a spent input only loses the race (`MissingInput` / `DoubleSpend`, counted as a conflict, nothing
  built from it is final), and the book-lag bound above uses the same number. A lost race still costs every other
  crossing of that batch a tick, so while the book lags the node by at least `verify_live_orders_min_lag_secs` (default
  10 s; 0 asks every tick) the runner asks the node before planning (one address query, when it has its UTXO
  index) which listed orders it still holds and leaves out those it no longer does (`gone=` in the `tick` log line); an
  order newer than the node's virtual DAA score is not judged, and an answer holding none of the queried orders is taken
  as no evidence (the TN10 soak of 2026-10-11, lag 10 to 40 s, lost about five batches in six to such orders before).
  Below that lag the query is skipped: its node round trip every tick loses races to other executors, and a book that
  current rarely lists a spent order.
  Beyond the tolerance, and in the states
  `starting` (a restart: the store is where the last run left it until the first batch lands, a 141-block batch took
  24 s on TN10, and the TN10 soak's restarts lost maintenance sells to `MissingInput` that way), `node_unavailable`,
  `gap` and `stopped`, nothing is planned: `kob_matcher_waiting_for_indexer` is 1, the log says `waiting for the
  indexer to catch up` once, and no funding is read (the low-funds alert judges only a funding actually read).
  `max_lag_secs = 0` is the strict gate (only `following`, book-lag bound 300 DAA). The x402 facilitator's own book
  reads are not gated by it.

**A restart on a busy chain behind a remote node.** The gate above lets a restarted executor plan as soon as its store is
within the lag tolerance, not only once it is caught up. With the node over the WAN and the chain under heavy load, the rest
of the catch-up can take tens of minutes, and all that time the matcher plans from a view that is behind and loses its races
to executors that kept following. Measured on the TN10 soak during a third-party load test of about 1,100 tx/s, with the
node over the WAN: two executors restarted after 2 s of downtime needed 24 and 26 minutes to be caught up again. They stayed
within the soak's lag tolerance meanwhile (13 to 120 s behind), so they planned, and a restarted executor lost almost every
race to the one that kept following: 5 transactions accepted in 26 minutes, against about 6 a minute before. Run the indexer
next to its node (`indexer.md`, *Bandwidth: what following the chain costs per transaction*), and on a busy chain restart
an executor when that loss of trading is acceptable.

### A.1.1 Fast start: trade within seconds, index the history meanwhile

A first start on an empty data directory indexes the chain from the node's pruning point (about 30 h on testnet-10; over
public nodes on a phone about 8 h) and the matcher plans nothing until that is done. With fast start (on for every start of the
Executor, from options alone too, as the key `fast_start = true` that `kobd setup` and the Android app write;
`--no-fast-start` or `fast_start = false` turns it off, and so does the x402 facilitator, with a warning) the first start of the Executor runs two standard indexers in the one process, each with its
own database (two histories are never merged):

* the **tip store**, `<data_dir>/tip/`: its cursor starts at the node's current sink (`start = sink`, no record log, its
  own node client with one request at a time). It is current within seconds, and the matcher, the keepers and the read API
  work on it at once. It knows the orders created since it started following (the status line says since when) and misses
  older ones and the operator's older token holdings. That cannot lose funds: the executor acts only on orders the node
  confirms and the covenants enforce every order's terms; it just misses older orders for a while.
* the **full store**, `<data_dir>/`: what a start without fast start builds, from the pruning point, with the record log,
  and no matcher.

While the full store is behind, `/v1/health` reports `book_complete: false` and `backfill` (the full store's state, cursor,
`lag_daa` / `lag_seconds`, `rate_daa_per_sec` and `eta_seconds` over the last minute, `tip_since_unix`), and the console status
line starts with `fast start: trading on the orders since 14:32 UTC, full book in about 7 h 40 min (29 h 43 min to index)`. The metrics carry `kob_indexer_book_complete` and `kob_indexer_backfill_lag_daa`.

When the full store passes the gate every store passes (caught up, or within `max_lag_secs`), and has applied the chain
block that accepted every transaction the runner tracks (so none is submitted twice), the book source switches to it between
two ticks: the matcher, the keepers and the status move to the full store, the read API restarts over it (open connections
are closed once; clients reconnect), and `<data_dir>/tip/` is deleted. A later start finds only the full store and uses it
directly. A start that finds a leftover `tip/` (stopped before the switch) resumes: a tip store more than ten minutes behind
the node is first moved to the sink (the `kobd db rebase --to sink` step, which also closes the orders the node no longer
holds); one that cannot be opened or moved is deleted and started afresh.

The backfill does not starve the tip: the tip follower has a node client of its own, so a window of the backfill's parallel
fetch that takes half a minute never holds a tip request back (it costs a few extra connections to the same public nodes).

Not used: with the Indexer (`kobd --indexer`; it has no matcher and refuses `fast_start = true` and `--fast-start` with a message
instead of ignoring them; an index-only host that must follow at once sets `start = "sink"`, see *Fresh database* in Part B 4 (`indexer.md`), and
the one that catches up reads the time to go from its status line and `/v1/health`'s `catch_up`), with the x402 facilitator in
the same process (its acceptance tracking and book are bound to one store), and when `start` is not the pruning point. Not implemented: importing live orders from another
indexer into the tip store at the start (`fast_start_import`); a verified import (`kobd db import-orders`) is the tool for that.

### A.1.2 Lean storage: the live book, 30 days of closed orders, a size cap, a file that shrinks

`lean = true` (config; `--lean` / `--no-lean` for one start; `lean_retention_days`, default 30, `--lean-retention-days`;
`lean_max_db_mb`, default 500, `--lean-max-db-mb`, 0 for no cap) is for an executor, whose history comes from an archive
indexer. Default off; `kobd setup` and the Android app write it for the Executor (not for the Indexer; Executor and Indexer gets an explicit `lean = false`). What it does:

* **Kept**: every open or partly filled order with all its rows (events, UTXOs, custody, strays, flags, amends; a partly
  filled order's fill events sum to its filled amount, so they stay), an if-done entry that a live exit names as its parent,
  the spent custody holdings of a live order (a pair order's next custody is checked against them; schema 12), everything stamped
  with a chain block of the reorg window (a revert stays exact), token events and KCC-23 declarations (tiny), the health counters,
  and the proof that a token has a program (`holding_programs`: schema 12, the pruning of the holdings that proved it no longer takes
  it back, so the token list, the listing rules and the standard scale stay as they were). The matcher, the keepers and the maintenance jobs read nothing else: the book is the live set
  (`order_state` open / partial, `indexer::book`), the operator's unspent holdings, the possibly-frozen flags; trigger
  evidence is read from the transaction being planned, not from stored fills.
* **Deleted**, in a batch at most every 30 s (while a batch left work, after a pause of twice its time, at least 0.1 s), in the
  follower's own loop and **only while the store follows the node** (within `LEAN_MAX_LAG_DAA` = 600 DAA, a minute, of it): a store
  that is further behind, a big one converted to lean included, catches up first with every step of the follower going to the
  chain, and shrinks afterwards. A batch is one write transaction of small steps (10 closed orders with all their rows, 50 rows of
  each table pruned by age) that stops once 12 ms of work have passed, so with its commit it costs 20 to 150 ms whatever the
  size of the store (the commit writes the pages the deletes touched: about 1 ms an order): closed orders (filled, cancelled,
  refunded, killed) whose last event is older than the retention (at the node's position) and than the reorg window (at the
  cursor) and final (in a block out of the window), with their events, amends, UTXOs, custody and strays, flags and pair fills
  (500 orders per batch at most); spent order, token and holding rows past the same cut-offs (5,000 per table per batch at most);
  pair fills and rejects past them. Indexes only the pruning reads are built at the first lean start
  (`order_state_closed_daa`, `*_spent_daa`, `order_amends_order`, `pair_fills_order`, `pair_fills_daa`: seconds on a store of a million
  orders): without them every batch sorted all the closed orders or read every spent row.
* **The size cap** (`lean_max_db_mb`) acts only while the pages in use exceed it: then the OLDEST closed orders (with their
  fills and events) go first, retention or not, in the same batches, until the store is under the cap. It never touches the
  live book or the reorg window: a store whose live book alone exceeds the cap stays as it is. Unspent token holdings of key
  owners are live data and stay (the operator's own are read by the maintenance jobs).
* **The record log is off** (`records.enabled` is forced to false: the log is an archive's rebuild source), and the file
  shrinks: a new store is created with `auto_vacuum = INCREMENTAL` (an older one is rewritten once with `VACUUM` at the first
  lean start, which needs the free space of its own size), and each batch hands up to 2,000 freed pages back (in steps of 64, while its
  time lasts).
* **Converting a big store.** The soak's executor B after `kobd db migrate` (3.2 GB, 1.19 million orders, a 500 MB cap): the first lean
  start rewrites the file once (about a minute) and builds the pruning indexes (seconds); the follower then catches up at the
  speed of a store that is not lean (about 110 DAA/s over the public pair on this store; the same build without `--lean` 108, the
  build before schema 9 on the schema-5 store 101) and prunes from the moment it is within a minute of the node, 21,840 batches of
  a median 33 ms (p99 119 ms, longest 153 ms; 1,334 s of work, 75 minutes with the pauses) that delete all 1.17 million
  closed orders (the retention alone, with no cap, on the same store: 690 batches, median 25 ms, longest 184 ms, 44,000 orders older than 30 days): the file ends at about 1.06 GB, not 500 MB, because the rows the retention keeps (30 days of spent UTXOs and holdings,
  the live book) are more than the cap: a store whose retained data exceeds the cap stays as it is. Before this, every batch took
  6 s on that store (a sort of every closed order, and a read of every spent row, in each of them) and the follower, which ran a
  batch after each step, caught up at 20 to 30 DAA/s and stayed behind the node for hours.
* **The read API serves the live book and the retention window**: `GET /v1/orders/{id}` of an order closed longer ago (or
  deleted by the cap) is 404,
  candles, statistics and trades cover the window, `GET /v1/health` has `lean: true` and `history_from` (unix ms: the last event of the
  oldest closed order still held, so the history is whole from it on; also in `GET /v1/stats`; `null` on a full store), and the metrics
  `kob_indexer_lean`, `kob_indexer_lean_orders_pruned_total`, `kob_indexer_lean_rows_pruned_total`. Use an archive indexer
  (`lean = false`, record log on) for history, charts and recovery (`kobd db replay` needs the log).

**Memory.** With lean storage `fetch_parallel` is 2 and `prefetch_max_mb` is 16 unless the configuration file sets them (4 and
128 for a full store), and the page cache of the writer is 16 MiB. Measured on testnet-10 with an idle book, over the first 4
minutes of a fast start: a peak of 72 MB with these two values and 164 MB with those of a full store. The history then takes longer
to index (an estimated 44 minutes instead of 32). A busy chain or a large book needs more.

Measured on testnet-10 (`kobd --executor --dry-run` over the public pair with a fast start, 5 minutes, which indexes about 1.7 h of
the 30 h history): 28.3 MB database plus a 9.1 MB record log without lean; 26.7 MB database and no record log with lean. Nothing
is pruned yet at that age: a closed order is final only once it is older than the reorg window at the cursor, so the first 12 h of
a backfill are kept whole. Over a copy of that non-lean store, `index --lean --lean-retention-days 0 --reorg-window-hours 0` (the
first lean start rewrites the file once, then the follower prunes): 3,702 orders became 500 (356 open, 16 partly filled, 128
closed), the database 28.3 MB to 2.8 MB, the WAL 8 MB.
Tests: `tests/lean.rs` (a lean and a full store follow one synthetic chain, 300 rounds: the book, the live rows and a later fill of an
old partly filled order are identical, the lean file stays bounded; the size cap deletes the oldest first; a lean indexer prunes by
itself and keeps no record log) and the matcher / keeper end-to-end tests over a lean store (`KOB_TEST_LEAN=1 cargo test -p
kobd --test executor_e2e`).

### A.2 Flags

`kobd --executor` takes the indexer options (`--config`, `--network`, `--rpc-url`, `--extra-node`, `--data-dir`, `--tokens`,
`--start`, `--fast-start`, `--lean`, `--listen`, `--no-api`, `--usd-price`, `--no-record-log`, `--reorg-window-hours`; `indexer.md` B 4) and the
matcher and keeper options (C, "Running"):

| Flag | Default | Meaning |
|---|---|---|
| `--key-file` | `$KOB_OPERATOR_KEY_FILE` | operator key file (C, "Keys and funds") |
| `--status-secs` | 10 | log a one-line status (indexer lag, sent / final / pending, profit, funds, warnings) this often; 0 = never (also on `--indexer`) |
| `--log-file`, `--log-max-mb`, `--log-files` | none (console only), 10, 5 | every command: also write the log to this file (`log_file`, `log_max_mb`, `log_files` of the configuration; `$KOB_LOG_FILE`), rotated by size to `<file>.1`, `.2`, ... keeping that many; the file is a copy: the console keeps showing the log too (a terminal, a pipe, the journal, `docker logs`), and ANSI colour codes only on a terminal (never in the file, never with `NO_COLOR`). The start banner prints `Log file: <absolute path> (a new file at N MB, K old ones kept)`. Quick start, *Logs* |
| `--no-match`, `--no-keep` | off | switch a role off (not both: that is `kobd --indexer`) |
| `--max-book-lag-daa` | `max_lag_secs` x 10 (300) | plan nothing while the book is this far behind the node; 0 = never wait |
| `--tick-ms`, `--fee-rate`, `--dry-run`, `--pause-file`, `--metrics-file`, `--low-funds-kas` | as C | |
| `--no-fee-estimate`, `--fee-max-rate`, `--fee-max-tx-kas`, `--fee-refresh-ms`, `--fee-max-age-ms` | off, 10000, 1, 10000, 60000 | the fee policy (C, "Fee policy"): each transaction pays its urgency's bucket of the node's fee estimate within these bounds, the x402 facilitator's intent executions and expiries included |
| `--min-profit`, `--max-tx-bytes`, `--no-chain`, `--no-arm` | as C | matcher (`--no-arm`: no updates; stops the batch fills next to their evidence still trigger) |
| `--max-funding-inputs`, `--funding-target-utxos`, `--consolidate-funding` | 8, 4, 2 | how a batch picks the operator's funding (C, "Keys and funds") |
| `--no-maintenance`, `--dust-sell`, `--maintenance-max-jobs` | off, off, 2 | the operator's own token UTXOs: merge, and with `--dust-sell` (opt-in; also `KOB_DUST_SELL=1`, which takes `1`/`0`, `true`/`false`, `yes`/`no`, `on`/`off`) sell above the book's price floor (C, "Maintenance"); `--no-dust-sell` is accepted and does nothing |
| `--inventory-policy <file>` | none (off) | the surplus-inventory policy (C, "Surplus inventory"): the pair surpluses the operator may accumulate as inventory; maintenance never sells a listed token (also on `match`) |
| `--no-refund`, `--sweep-own-strays`, `--return-foreign-strays`, `--keeper-min-profit` | as C | keepers (`--keeper-min-profit` is `keep --min-profit`) |
| `--no-lock-release` | off | keepers: do not release the automatic creator locks that are due (`docs/spec/creator-lock-auto.md`) |
| `--keeper-subsidy-max-kas`, `--keeper-replace-after-daa`, `--keeper-max-replacements` | 0.05, 100, 3 | keepers' liveness under fee pressure (C, "Fee policy"): the most KAS of its own funding the operator adds to one kill or refund its tip cannot pay at its urgency's rate (0: off); replace a stuck kill or refund of this process after this many DAA, at most this many times (0: never). Also on `keep` and `match --keep` |
| `--keeper-subsidy-budget-kas`, `--keeper-subsidy-window-daa`, `--keeper-subsidy-max-jobs` | 1, 864000, 8 | the operator's total keeper subsidy: at most this many KAS within any rolling window of this many DAA (864,000 = 24 hours: 1 KAS a day by default; kept across restarts), replacements included, and at most this many subsidised kills and refunds per tick; past either, jobs go at the rate their own tip pays (budget 0 or max jobs 0: no subsidy). Also on `keep` and `match --keep`, kept across restarts there only with `--state-dir` (without it: no subsidy) |
| `--no-weighted-select`, `--select-alpha`, `--select-max-defer-daa`, `--select-min-share`, `--select-seed` | on, 1, 30, 0.1, OS randomness | the weighted selection among competing executors (C, "Competing executors"; `docs/spec/matcher.md` §3.6): off plans deterministically; the weight exponent; the starvation bound in DAA; the lowest share of the optional work per tick; a fixed seed for a reproducible run. Also on `match` and `keep` |

Next to `kobd --executor`: `kobd address-balance [--dir D]` (the key's address and plain balance as one JSON object, from the configured
node; never the secret), `kobd setup --non-interactive --node resolver|URL --executor|--indexer|--executor --indexer [--new-key]` (the setup's files and one
JSON object, for scripts and the Android app), `kobd health [--url URL]` (asks a running kobd's read API for `/v1/health`: exit 0 when it
answers with `"ok": true`, else 1; the Docker image's `HEALTHCHECK`) and `kobd withdraw --to ADDRESS --amount KAS|all [--yes] [--dry-run] [--json]` (KAS out of the
operator key over the configured node, public resolver pair included; it takes the data directory's writer lock, so it refuses while the
executor runs; `--json` prints one object on stdout, `{txid, network, from, to, amount_sompi, fee_sompi, inputs, remaining_coins}` with `txid` null for a dry run, or `{"error": "..."}` with exit status 1 on a refusal, and the details and the log go to stderr; Quick start, section 5). `kobd setup --non-interactive` keeps the configuration it replaces as `kobd.toml.bak` and names it in its JSON as `replaced` (null when nothing was replaced). `kobd config check` and `kobd db info` are offline and read-only (the table above).

**The KAS on the key's token outputs.** `kobd withdraw` moves plain KAS only. Tokens the operator key holds (the matcher's
inventory, maintenance proceeds) stay on their own outputs, and each of those carries KAS (its carrier, 1 KAS by default).
To get that KAS back, move the tokens with the command-line client `kob` (in the same archive) and the operator key, then
withdraw what came back. From the executor's folder, with `--network` and `--node` the executor's own (`network` and
`rpc_url` of `kobd.toml`; `resolver` is `kob`'s default too):

1. Pause the executor, so it builds nothing from those outputs meanwhile, and keep it running: its read API is the indexer
   `kob` needs for the token outputs (the pause file of `kobd.toml`, by default `kob-pause` next to it).

   ```
   touch kob-pause                                                    # Windows: type nul > kob-pause
   kob balances --maker <funding address> --network testnet-10 --indexer http://127.0.0.1:8090
   ```

2. For each token it lists as free, either send all of it to your own wallet on a small carrier (the carriers of the outputs
   it spends, less the new one and the fee, come back to the key as plain KAS), or merge the key's outputs of it into one
   (the merged output keeps the largest carrier, at most 1 KAS; the freed carriers, less the fees, come back as plain KAS):

   ```
   kob send <TOKEN> <your address> <amount, e.g. 125TUSD> --carrier 0.08KAS --key-file kob-operator.key \
     --network testnet-10 --node resolver --indexer http://127.0.0.1:8090 --yes
   kob merge <TOKEN> --key-file kob-operator.key --network testnet-10 --node resolver --indexer http://127.0.0.1:8090 --yes
   ```

   A transfer spends at most the program's token inputs (3 on the 3 / 3 programs), and `kob merge` makes at most 10
   transactions per run: run either again while `kob balances` lists more outputs of the token. `--dry-run` instead of
   `--yes` shows the plan and signs nothing. `--carrier` is at least 0.08 KAS and the program's floor (the command says so).
3. Stop the executor, delete `kob-pause`, and withdraw the plain KAS (`kobd withdraw --to <address> --amount all`, Quick start
   section 5). `kobd address-balance` shows what is left.

The units are required (`125TUSD`, `1250base`, `0.08KAS`); `kob send --help` and `kob merge --help` list every option. A
token whose decimals only the indexer names (no registry entry, no KCC-23 declaration) needs `--decimals N` for a
whole-token amount, or the amount in base units.

`kobd --indexer` (with the database tools `kobd db info`, `replay`, `export-orders`, `export-book`, `import-orders`, `rebase`), `match` and `keep` stay as
standalone modes. The database and the record log are the same files in every mode; never run two
writers on one data directory.

**Help and exit status.** `kobd --help` (and `kobd help`) is the short top page: the kinds of start, the commands, the log options and
the exit status; `kobd help <command>` is a command's page. The options of a start are `kobd --executor --help` (grouped under the headings
Roles, Configuration and store, Node, Storage, Read API, Log, Executor, Fees, Matcher, Maintenance, Keepers and Work selection) and
`kobd --indexer --help` (the Indexer's options only); `kobd db <tool> --help` lists only the store options (`--config`, `--network`,
`--data-dir`, `--tokens`) and, for `import-orders` and `rebase`, the node options. Exit status of `kobd`: 0 a stop; 1 an error (a
supervisor starts it again, e.g. "exiting so that a supervisor restarts the executor"); 2 a usage mistake (clap's own, an option of
another role, `--node` on a start, a role the configuration was not set up for, `--lean` on the wrong role), a configuration file
that is missing or does not parse, or a stop that did not finish in time (do not start it again unchanged); 130 a second Ctrl+C. A stop asked while the store does
its start-up work (the one-time counts and indexes of a store an earlier build wrote: seconds on a small store, longer on a large one
upgraded from an older schema) logs `stop requested: finishing the store's start-up work first` and is honoured when that work
ends; the 10 s limit counts from then. Each step is one transaction with its own "done" marker, so a kill or a second Ctrl+C there
loses only that step, which the next start does again. The commands that print a document or a report on stdout
(`kobd db ...`, `kobd logo-reports ...`, `kobd address-balance`, `kobd setup --non-interactive`, `kobd withdraw`, `kobd config check`,
`kobd match` and `kobd keep` with `--offline`) keep their log on stderr, so `kobd db export-orders | jq` works. Log lines have kaspad's
shape, `2026-11-11 08:44:28.529Z  INFO status: ...` (UTC to the millisecond, the level, no Rust module path; the path is shown only
while `RUST_LOG` is set). `kobd --version` prints `kobd 0.1.0 (testnet-10 build, commit 9e877ae7c0de, payload v4, templates
0506de663e7837a3)`; a plain build says `development build, no network` in place of the network, and `kob --version` prints
`kob 0.1.0 (testnet-10 build, commit a1b2c3d4e5f6)`.

### A.3 Deployment

* **Single host, one operator:** `kobd --executor`, one systemd unit, the node on loopback. The read API and the
  hot key share a process: keep `--listen` on loopback behind your reverse proxy (with `trusted_proxies = ["127.0.0.1"]`
  in the config's `[api]`, `indexer.md` B 4), fund the key with
  a few days of fees only, and keep `--pause-file` at hand.
* **Public API and key apart:** `kobd --indexer` on the public host (no key); on a private host a second
  `kobd --executor --no-api` with its own data directory (its own follower and store). `match --keep
  --book-file` also works with a snapshot exported by an indexer, but that mode has no acceptance
  feed: it follows acceptance itself with a second VSPC follower (C, "Node").
* The node: B 2 (`--utxoindex` for the operator's funding lookup and the recovery tools,
  `--retention-period-days=7`, loopback RPC, never `--unsaferpc`). The process holds loopback wRPC
  connections to it: the follower's (`indexer.md`, *Connections per node*: at most `8 + fetch_parallel`), one of the
  matcher's (submission, funding) and, with `--x402-config`, at most 4 of the facilitator's. A connection unused for
  60 s is closed (the facilitator's after 15 s), so at the tip the process keeps two or three. `/v1/health` shows
  `open_node_connections`.

```
[Service]
ExecStart=/usr/local/bin/kobd --executor --network testnet-10 --rpc-url ws://127.0.0.1:18210 \
  --data-dir /var/lib/kob-index --tokens /etc/kob/tokens.json --listen 127.0.0.1:8090 \
  --pause-file /etc/kob/pause --metrics-file /var/lib/node_exporter/kob.prom
LoadCredential=kob-operator-key:/etc/kob/operator.key
DynamicUser=yes
StateDirectory=kob-index
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/node_exporter
Restart=always
```

Keep the data directory on a path the unit may write (`StateDirectory=kob-index` is
`/var/lib/kob-index`).

**Pause file.** `touch /etc/kob/pause` pauses the matcher, the keepers and the x402 facilitator of the process
(nothing is built, verified, settled or broadcast; the indexer keeps following); `rm` resumes. Keep it on persistent
storage, never under `/run` (tmpfs): a pause must survive a reboot, or `Restart=always` brings the unit back trading. The
file fails closed: when its state cannot be read (the unit may not look into its directory, an I/O error) the process
counts as paused and warns once, so check `kob_matcher_paused` after a deployment. A pause file whose directory does not
exist counts as paused too (an unmounted volume, a mistyped path, a directory deleted with the file in it). Keep it out
of the data directory, which a rebuild deletes: a pause file inside it (an older setup's `kob-data/pause`) is warned about
at every start, and a start whose data directory is missing then refuses (the pause went with it; set `pause_file =
"kob-pause"`, next to `kobd.toml`). In the unit above `/etc/kob` must be searchable by the unit (mode 0755;
the key file inside stays 0600, read by systemd for `LoadCredential`).

**Deployment build.** Every build embeds the reference templates (no template depends on a network or a genesis step;
conditional orders arm in every build). The deployment variant only records its network: it embeds
`contracts/deploy/testnet-10/deployment.json` (the template hashes of the reference artifacts, see its `DEPLOYMENT.md`)
and refuses any network other than `testnet-10`:

```
cargo build --release --locked -p kobd --features deploy-tn10
scripts/build-wasm.sh --tn10 [--web]     # web/bot bindings: crates/kob-wasm/pkg-node-tn10, pkg-tn10
```

The templates are the same in both builds, so clients (web app, bots, `kob`) place orders the indexer lists with
either variant; the variant is a guard against running a testnet binary on another network.

**Mainnet release build** (`docs/ops/release.md`): `cargo build --release --locked -p kobd --features
deploy-mainnet` embeds `contracts/deploy/mainnet/deployment.json`, refuses any network other than `mainnet` and pins
the token registry of the release (`registry/tokens.json`, sha256 in the record). Without `--tokens` it lists the
tokens of that embedded registry (`registry.source` = `embedded:registry/tokens.json` in `GET /v1/tokens`); with
`--tokens` it uses the operator's file and logs a warning when its hash differs from the pinned one.

### A.4 Monitoring

Both sets apply: `/v1/health` and its alarms (`indexer.md` B 6), and the textfile metrics (C, "Monitoring").
The Executor adds `kob_matcher_book_stale` (1 while the book lags; alert if it stays 1 for minutes: the
follower is behind, in `gap`, or the node is down), `kob_matcher_waiting_for_indexer` (1 while the follower is
neither caught up nor within `max_lag_secs`: same alert) and `kob_matcher_book_lag_daa`.

### A.5 Verification

`cargo test -p kobd --test x402_indexed`: the facilitator's finality from the indexer (A.6):
a settlement is accepted by the chain block the follower saw although the merchant spent the output at
once, reconcile does not call that a reorg, and a real reorg of the accepting block marks the entry
`ambiguous`; the matcher never drops the facilitator's watches; swap quotes from a book.

`cargo test -p kobd --test executor_e2e`: synthetic chain data built with the `kob-protocol`
builders goes through the follower into the store, and the matcher and keepers plan against it, every
transaction re-validated in the v2.1.0 engine. The listed book equals the chain's orders for every
kind; strays are reported and never spent; the matcher arms a stop with an update next to the plain fill
that is its evidence, and fills another at its trigger in the batch of its evidence (the indexer
records the arm, the fill and `detail.evidence`); a keeper refunds an expired order; the matcher
fills a crossing; acceptance, finality and a reorg rollback (back to pending, resent,
re-accepted, the book reverted) are read from the indexer while the test node refuses
`getVirtualChainFromBlockV2`.

### A.6 The x402 facilitator in the Executor (`kobd --executor`)

**x402 is experimental.** x402 (the `kob-x402` crate, the facilitator in `kobd`, the client SDK `packages/kob-x402` and `docs/spec/x402-*.md`) is outside the mainnet launch review of 2026-11-23 and has no payment UI in the web app (it only has a read-only watch of an invoice's status, in the notification panel); it gets a dedicated audit of its own before it is recommended for real funds or its KCC-20 profile is proposed as a standard. Open findings: [docs/security/x402-open-findings.md](../security/x402-open-findings.md). Run it on your own node only: a public node can invent a payment and the merchant delivers for nothing.

`--x402-config <file>` (or `KOB_X402_CONFIG`; strict JSON, `crates/kobd/x402.example.json`)
serves the facilitator (`GET /supported`, `POST /verify`, `POST /settle`, `GET /health`, `GET /metrics`, and with
`invoices` the `/invoices` routes of A.7)
in the same process, on the configuration's `listen` address (bound before anything else starts). It
holds no key. Its `node` is the indexer's `--rpc-url` (the file's value is ignored) and its `network`
(`kaspa:testnet-10`, `kaspa:mainnet`; absent from the file: the indexer's) must be the one the indexer follows, or the Executor refuses to start.

* **Pausing.** The Executor's `--pause-file` disables the facilitator as its own `killSwitchFile` does: while either exists,
  `/verify` and `/settle` are refused (503, `/supported` empty) and no intent execution or expiry is broadcast (they wait
  and continue once both are gone). A relative `killSwitchFile` is resolved against the configuration file's directory
  (the example's `x402.kill` sits next to the file), not the working directory.
* **What `/supported` advertises.** Only what can be settled at that moment: nothing while the facilitator is paused or
  the node does not answer a probe (`getBlockDagInfo`, at most one every 2 s, shared by every caller), and the intent mode
  (`kob-intent-v1`, `router`) only while the indexer is caught up or within its lag tolerance (`max_lag_secs`, the same
  gate as the matcher's); while it lags, intent executions are not planned either (a settle answers `node_unavailable`,
  retryable). `GET /health` reports why in `degraded` (`paused`, `node unreachable: ...`, `book not ready: ...`) from the
  last probe, without probing.
* **Paths.** A relative `ledger`, `invoices.store` or `registry` in the configuration file is resolved against the file's
  directory too (under systemd the working directory is `/`). A relative ledger or invoice store that exists next to the
  working directory but not next to the configuration file (written by an earlier build) is refused at startup: set the
  absolute path of the file in use. Paths given as flags (`--ledger`) stay relative to the working directory.

* **Fees.** The intent executions (high) and expiries (normal) the facilitator builds are priced with the runner's rates (C,
  "Fee policy"), within what the intent itself can pay; the payers' own transactions are submitted as signed.
* **UTXO facts and submission** go to the node (`getUtxosByAddresses`, `submitTransaction`), as in the
  standalone `kobd x402`.
* **Re-submission and re-broadcast** (`docs/spec/x402-retry.md` section 6). A submit the node could not take is retried with
  the same transaction up to `submitRetries` times (default 2, within the settle wait) before the settlement is left
  `ambiguous`; a transaction that left the mempool unaccepted while a settle observes it is broadcast again up to
  `rebroadcasts` times (default 2). Both 0..=10; metrics `kob_x402_submit_retries`, `kob_x402_rebroadcasts`. The payer's own
  retry (the SDKs' `retry`) re-sends an artifact whose outcome is unknown and rebuilds one the facilitator failed.
* **A payment broadcast before `/settle`.** When the merchant (or the payer) broadcasts the payment itself and it is accepted
  before `/settle`, its inputs are spent and it cannot be verified again. `/settle` settles it (success, then the usual
  finality) only when `/verify` verified that very transaction for the same merchant, request and requirements within its
  authorization's lifetime (the last 4,096 verifications are remembered, in memory); otherwise it answers
  `invalid_kaspa_exact_utxo` as before: an accepted transaction is public, and the payload alone (its embedded UTXOs, the
  authorization's key) proves nothing about inputs that are gone. Metric `kob_x402_settle_found_accepted`. A merchant that
  broadcasts payments itself calls `/verify` first.
* **Failed ledger entries** (a rejected or conflicting broadcast, an expiry before the broadcast; anonymous invoice
  payments can cause them) protect nothing: their outpoints are released. They are forgotten `failedRetentionSeconds`
  after they failed (default 604800, 7 days) and beyond the newest `maxFailedEntries` (default 10000), except an intent
  whose expiry is still driven. A forgotten entry leaves the invoice status's `attempts`; an identical retry of its
  transaction is verified and claimed again as for any failed one. Each is forgotten durably by a `{"forget":{...}}` ledger
  record (the next compaction drops both; a build before 2026-10-15 does not read such a ledger). Metric
  `kob_x402_ledger_failed_pruned`; the reconcile report counts `pruned_failed`.
* **Minimum finality.** A settlement is answered at the stronger of the offer's finality and `minFinality` (default
  `confirmed`: `confirmationsDaa` DAA, 100 by default, about 10 s, past the accepting block). `"minFinality": "accepted"`
  answers at depth 0, a few seconds sooner, while a payer can still race a conflicting spend through another node; raise
  `confirmationsDaa` for more depth. The success response names it: `extensions.kaspa.finality` and
  `extensions.kob.confirmationsDaa` (0 at `accepted`). The TS paywall offers `confirmed` by default and serves a settlement
  only when it shows the finality its offer asked for.
* **Finality comes from the indexer's follower.** The facilitator registers every settlement's
  transaction with the indexer (`Ingest::watch_tx_for(Watcher::Facilitator, ..)`) before it
  broadcasts it; `accepted` is "a chain block of the current selected chain accepted it" and
  `confirmed` additionally needs the configured DAA depth. This holds when the merchant spends the
  payment output immediately (the UTXO observation alone would then never see the settlement) and
  turns false when the accepting block is reorged away: the periodic reconcile marks such an entry
  `ambiguous` (evidence stays consumed, never released) only when the tracker, the UTXO set and the mempool all lost
  the transaction and an input of it is unspent again. Without the tracker (the standalone facilitator, or after a restart)
  a merchant output the merchant spent is gone too, but the payment's inputs stay spent: the entry stays `accepted`. The UTXO observation stays the fallback for transactions the follower did not see
  from before their broadcast (a restart) and while the indexer catches up. There, a settlement still `broadcast` whose
  merchant output was spent right after its acceptance is finalized from another output of the same transaction (the
  payer's change: the outpoint names the transaction), by the reconcile or by the payer's identical retry. One the node
  no longer knows (not in the mempool, no output of it on chain) is not waited for forever: after an hour
  (`stale_broadcast` in the reconcile report) it becomes `ambiguous` and the ambiguous rules of A.7 apply.
* **A spent order is judged without the mempool.** When an order of a swap-and-pay payment is spent
  while the facilitator waits for finality, only a payment that was not accepted is dead, because its own
  acceptance spends the order too. Acceptance is read from the tracker and the UTXO set, never from the
  mempool. rusty-kaspa v2.1.0 updates its mempool only after the virtual state: `FlowContext::on_new_block`
  awaits the block's virtual-state task, then `handle_new_block_transactions` removes the block's
  transactions. For a moment an accepted transaction is still listed in the mempool while its outputs are in
  the UTXO set and its inputs are not. `NodeChain::output_status` asks the mempool first and would call it
  unaccepted.
* **Watches are per consumer.** The matcher's acceptance bookkeeping drops only its own watches.
* **Swap-and-pay quotes** are the payer's job (`docs/spec/x402-swap-and-pay.md` §12; the facilitator
  exposes no quote endpoint). `kobd::x402::quote` builds a `Quote` from any indexer book
  (`GET /v1/orders`, a snapshot file, or the store in process): plain KCC-20 GTC asks and bids with a
  constant price, best price first, skipping the orders an `order_conflict` named.

The standalone `kobd x402 --config <file>` (flags `--network`, `--node`, `--listen`,
`--ledger`, `--auth` override the file) runs the facilitator alone, with finality from the node's UTXO
set. Its `network` is required on the reference build (absent: a deployment build's own) and its `node` defaults to the
network's local endpoint (`ws://127.0.0.1:18110` mainnet, `ws://127.0.0.1:18210` testnet-10).

**Authentication.** `"auth": "required"` (the default) needs a merchant API key on `/verify`, `/settle` and the invoice
routes. `"auth": "open"` (no key, any `payTo`, any asset) is for a local operator only: it is refused unless `listen` is a
loopback address, `trustedProxies` is empty and `"openAuthNoProxy": true` is set, and each request is refused (`403`)
unless it comes from a loopback peer and carries no forwarding header (`X-Forwarded-For`, `Forwarded`, `X-Real-IP`, `Via`,
...). `openAuthNoProxy` is the operator's statement that nothing on the host relays connections to `listen`: a relay on the
same host (nginx `proxy_pass` without `proxy_set_header`, stunnel, socat, `ssh -R`, HAProxy in TCP mode) connects from the
loopback address and need not add any header, so the facilitator cannot tell it from a local caller, and an open
facilitator behind one serves everybody. Never put any relay in front of an open facilitator; behind a proxy use `required`
with merchant keys. `kobd --executor` also refuses an open facilitator when its read API listens on a non-loopback address
or has `trusted_proxies` (that host serves the outside).

**Ledger format.** The ledger (`ledger`, a JSONL log) is read only in the format of the running build. An intent
payment recorded for an earlier router template (for example before the token-intent lock pin of 2026-10-06 or the B pin of 2026-10-07), an intent
record of any format this build does not decode, or an entry of an intent kind without its intent record stops the
facilitator at startup: `ledger line <n> holds an intent payment in a format this build does not read (...); stop, archive
this ledger (and its invoice store) and start with a new ledger path`. Such a line is never discarded as a torn tail and
never replayed as anything else; the file is left untouched. Archive the ledger and its invoice store together (an invoice's
payments live in the ledger), settle what they still hold by hand, and start on new paths. Only an entry recorded as a
direct payment is ever finalized from its own transaction's output; an intent payment is finalized only by an execution
of its intent.

**Ledger recovery.** The ledger and the invoice store acknowledge a record only once its whole line, newline included, is
written and fsynced. A write or fsync that fails (a full disk, an I/O error) is cut back off the file and the request
fails (`unexpected_settle_error`, retryable); if even the cut fails, the store takes no more writes until the facilitator
is restarted. At startup a last line without its newline is an unfinished write that was never acknowledged and is
dropped. Any other line that does not parse, the last one included, stops the facilitator: `ledger corrupt at line <n>:
...` (or `<store path> corrupt at line <n>: ...`), and the file is left as it is. To recover: stop the facilitator, copy
the file aside and look at the line (`sed -n '<n>p' <file>`). If it is the remains of a failed write with a complete
record glued after it (some text, then a whole `{"entry":...}` or `{"invoice":...}` record), that complete record was
acknowledged: keep only it, `sed -i '<n>s/^.*{"entry":/{"entry":/' <ledger>` (`{"invoice":` for the invoice store; the
greedy match keeps the last record start on the line), and start again. Anything else is damage to investigate before
the file is used again (the ledger is the record of which payments were settled): do not delete lines to get past it.

### A.7 Intent payments and invoices

Two optional parts of the facilitator (`docs/spec/x402-swap-and-pay.md` sections 17 and 18), both off by
default and switched on in the x402 configuration file:

```json
"intents":  { "enabled": true, "keeperPubkey": "<64 hex x-only key>", "fillerSompi": 20000000,
              "maxAttempts": 20, "maxBuilds": 24, "maxCandidates": 8, "lockMarginDaa": 10 },
"invoices": { "enabled": true, "store": "x402-invoices.jsonl", "maxLifetimeSeconds": 604800,
              "publicUrl": "https://pay.example.com", "maxOpenPerMerchant": 10000,
              "maxExtraPaymentsPerInvoice": 16 }
```

**Intent payments** (`extra.route.binding = kob-intent-v1`). The payer signs one transaction, the creation of
a KOB router intent (`contracts/argent/kob_router.ag`, `docs/argent/argent.md` "The router") that locks its funds
with its worst case as terms. The facilitator verifies it, dry-runs an execution against the indexer's book
(none builds: `intent_not_executable`, retryable, nothing broadcast), consumes the creation's inputs and the
intent outpoint in its ledger, broadcasts the creation and then executes the intent itself, as a keeper: it
plans against the book of the moment, records the execution in the ledger before it submits it, and when an
order it named is taken by another fill it remembers the order as lost and plans again, without the payer.
The periodic reconcile keeps driving intents whose `/settle` answered `settlement_pending`; no execution is
attempted after the authorization's expiry (for an invoice it may not be later than the invoice's), and after `maxAttempts` the payment
fails.

**Expiry.** An intent that ended without an execution (its deadline passed, its attempts ran out, or no book could
execute it) still holds the payer's funds and stays executable by anyone until it is spent. From its deadline on the
reconcile expires it on chain (the router's `expire`, no signature: the intent's KAS back to the payer less at most
0.1 KAS, its locked tokens whole to the payer's key), at the fee policy's normal rate; an expiry that still waits in
the mempool a minute later is replaced (`submitTransactionReplacement`) at the high rate, within the router's 0.1 KAS
cap. A refused expiry is retried every reconcile until the intent's window ends (an hour after it was given up), then
every 10 minutes while the intent stands. The ledger records it in `intent.expiry` (`txid`, `rate`, `lastTryMs`) and
how it ended in `outcome`: `expired` (accepted), `spent` (the payer's cancel or a late execution: told apart by the
spending transaction), `never_created` or `unbuildable: <why>`. The payer does not depend on it: its cancel works
at any time, and the SDK builds the same expiry for anyone to submit (`expireIntent`) when the facilitator is gone.

* It needs the book: it is served only inside `kobd --executor` (`--x402-config`); the standalone
  `kobd x402` refuses `intents.enabled`.
* It holds no key. Executions need no signature (every input is a covenant). `keeperPubkey` only receives
  what token intents leave to the keeper (the spread above the merchant's amount and the intent's unused KAS)
  and their filler outputs (an output that holds an index open; `fillerSompi` each). A `KasToToken` intent
  returns its unused KAS to the payer, less what the intent's `max_extra` lets an execution take: the merchant's carrier, the
  fillers (`fillerSompi`, paid back to the payer) and the fee. A payer's default `max_extra` assumes the reference filler of
  0.2 KAS (`fillerSompi` 20000000); a larger one can make an execution of a shape with fillers (`buy_out`, two or three
  asks) exceed the cap, and the one-ask resting shape has none. The facilitator prices the fee at the high bucket and builds at
  its own floor when the intent cannot pay that.
* The router reads every token under the program the intent names (open ICC): pay assets on any KCC-20 program of
  the 112-byte state (3/3, 8/8, ...) or a KRON program, merchant tokens on a KCC-20 one (a KRON token is never
  received). KaspaCom's program (pending review) uses the payer-signed route (`kob-swap-v1`). A KRON intent is
  executed against the book's `KobBidKron`s.
* The executions' orders are reserved for the matcher of the same process while they are in flight, like
  payer-signed swap-and-pay routes.
* `/supported` lists `kob-intent-v1` in `routeBindings` and the `router` artifact id (while the indexer's book is ready,
  A.6).
* Metrics: `kob_x402_intent_executions`, `kob_x402_intent_conflicts`, `kob_x402_intent_failed`.
* Ledger: an intent entry is keyed by the creation id; `intent.executions` lists every execution with its
  state (`live`, `dead`, `accepted`) and `intent.lost` the orders lost to other fills. The settlement response
  names the execution in `transaction` and the creation in `extensions.kob.intent`.

**Invoices.** Routes (on the same listener):

| Route | Access | |
|---|---|---|
| `POST /invoices` | merchant API key | registers an invoice (idempotent); answers `{ id, url, invoice, created }` |
| `GET /invoices/{id}` | public | the invoice; its canonical JSON hashes to `id` (what a QR code links to) |
| `GET /invoices/{id}/status` | public | `unpaid`, `pending`, `paid` (with the transaction and its DAA), `expired`, `failed`; attempts; refused duplicate and late payments |
| `POST /invoices/{id}/pay` | public, per-IP / per-site / anonymous rate limits, invoice-pay slots | settles one payment of the invoice (body: the x402 `PaymentPayload`); answers a `SettlementResponse` |

An invoice is registered only when every `accepts` entry is one the facilitator settles and within the
merchant's `allowedPayTo` / `allowedAssets`, its lifetime is at most `maxLifetimeSeconds`, and the merchant has
fewer than `maxOpenPerMerchant` unexpired invoices. A payment's request hash is the invoice id. One invoice is
paid once: while one payment of an invoice is being settled, any other request to pay it is answered
`invoice_pending` (retryable) at once instead of waiting for it; pays run in a pool of their own
(`maxConcurrentInvoicePays`, 16; `busy` / 503 beyond it), so anonymous pays never take the merchants' `/settle` slots. A
duplicate or late payment is refused before broadcast, kept as evidence, and reported in the
status (`extraPayments[].observed = accepted`) if its payer broadcasts it anyway, so it can be refunded by hand
(refunds are not automated). The pay route is public, so this evidence is bounded: a refused payment that spends exactly the outputs
a kept one spends (a fee variant of the same funding: at most one of them can reach the chain) is not kept, and an
invoice keeps at most `maxExtraPaymentsPerInvoice` (16) refused payments; further ones are refused without being written
(`kob_x402_invoice_evidence_dropped`). A direct payment whose outcome stayed unknown (`ambiguous`: the node was unreachable at
its broadcast) and that the node still does not know an hour later (not in
the mempool, its merchant output not on chain) is failed, its outpoints are released and the invoice can be paid again
until it expires; the invoice keeps watching it as `extraPayments[].kind = released`, so a late acceptance is still
reported. A payment that was accepted once is never released (a reorg that undid it leaves it `ambiguous`, and the
invoice `pending`, until the chain settles it again). The store (`store`, default the ledger path plus `.invoices.jsonl`; `:memory:` is
refused on mainnet) is an append-only JSONL log with an fsync per record and a lock file, like the ledger;
back it up with the ledger. Metrics: `kob_x402_invoices_registered`, `kob_x402_invoice_refused`; the reconcile
report counts `extraPaymentsSeen`.

A KAS invoice can also be paid with any wallet through `kaspa:<address>?amount=<KAS>` (the SDK's `kaspaUri`);
the facilitator does not see such a payment (no invoice status).

---

## Part B. The indexer

Part B (the indexer) is in [`indexer.md`](indexer.md), with its section numbers unchanged: a citation of
"executor.md B 5.4" means section 5.4 of `indexer.md`.

[1. What it does](indexer.md#1-what-it-does), [2. Node](indexer.md#2-node), [3. Resources](indexer.md#3-resources), [4. Running it](indexer.md#4-running-it), [5. Read API](indexer.md#5-read-api), [6. Monitoring and alarms](indexer.md#6-monitoring-and-alarms), [7. Runbook](indexer.md#7-runbook), [8. Backups](indexer.md#8-backups), [9. Record log format](indexer.md#9-record-log-format), [10. Testing](indexer.md#10-testing), [11. Known limits](indexer.md#11-known-limits)

---

## Part C. The matcher and the keepers

`kobd match` batch-matches crossing KOB orders and arms, ratchets and triggers stops inside its batches;
`kobd keep` refunds, kills and closes them; `kobd --executor` does both in the indexer's process (Part A). All of it is
permissionless: anyone may run it, it never holds user funds, and a matcher that misbehaves only
produces invalid or unprofitable transactions (the covenants enforce every price, quantity and
trigger rule).

### What the process does

Every tick (default 1 s) it reads the book and plans **one global batch over every book** (any number of tokens, programs and
both families in one transaction, the pair orders among them, netted and routed), builds it with `kob-protocol`, signs its own inputs, validates
the signed transaction in the rusty-kaspa v2.1.0 script engine and submits it over the node's JSON wRPC; when the crossing book
set is larger than one transaction it plans the next one on the book the previous one leaves, most profitable first, until
nothing profitable crosses or the tick budget runs out (`matcher.md` §3, §7).

| Step | Rule (matcher.md) |
|---|---|
| Quote every order at `t = DAA − 5` (the lock time); price every auction leg of the built batch at its earliest profitable tick, never below its origin, never at a loss | §2.1 (decaying asks, rising bids, stop auctions, stop entries), §3.3 |
| Drop expired, killed, 90-day-idle orders and day orders past their UTC `deadline` | §2.3 |
| Class 1 (IOC, FOK, market, streaming) first, then armed stops, then resting crossings, then stops triggered by the batch's own plain fills | §3.1, §4 |
| Price → tip → age within a class | §3.1 |
| FOK all-or-none, IOC maximal, per token: its program's slots (3/3, 4/5, 8/8, 16/16; KRON 4/5) and `MAX_TOK_IN`; the physical limits of the transaction (no size or candidate cap by default) | §3.2 |
| Books share a transaction by profit per byte; a larger book set is split into chained transactions | §3.1, §7 |
| Drop fills whose marginal profit is negative (class 1 only if the batch would lose) | §3.2 |
| Stops trigger only next to their evidence, a plain resting `KobAsk` / `KobBid` filled in the same transaction (same book, trigger side, at or through the stop, `n ≥ minTouch`, exposed `minRestDaa` before the lock time): a triggered stop walks after the other classes, at its trigger price; the other stops the evidence serves are armed (trailing stops ratcheted, the most steps) with an `update`, every one while the batch stays profitable (the update's cost is charged, the `keeperTip`, possibly 0, is income; none is dropped unless the batch would fall below `--min-profit`) | §3.2, §4 |
| A drop is kept only if the whole batch's profit rises: a thin crossing that is the evidence of profitable triggered fills or updates stays | §3.2, §4 |
| Booked repeat exits take profit only with their entry's merge; stop-losses never carry the entry; one merge per entry per transaction | §6.1 |
| Chain the next transactions of the tick onto unaccepted continuations (only DAA-independent paths, at most 4 per order) | §3.4, §7 |
| Never spend a stray, never spend an order twice | §1.2, §8 |

The keeper refunds at the order's refund time (soft expiry, 90 days idle), kills IOC / FOK orders
at `max(UTXO DAA, activeFrom) + 600` with that exact lock time (the first block that allows it),
and closes empty repeating sell-first entries. It never arms or ratchets: an `update` needs its
evidence filled in the same transaction, so arming is the matcher's, inside its batches (below). Day orders
need no special handling: matchers stop at the `deadline`, the refund opens at `expiryDaa`.
Pair orders are refunded and killed the same way (their custodies back to the maker for the `refundTip`: a sell-first
`KobIfdPair` returns its A custody and its B prefund, each at its own index); a refund never moves strays of either token
owned by the order's covenant id (only the maker's cancel does; what is not protected: `docs/spec/order-types.md`, *Strays*).

### Stops: triggered and armed in the batch

A stop (stop leg of a `KobCondAsk` / `KobCondBid`, stop entry of a `KobIfdBid` / `KobIfdAsk`, either family) reads its trigger
from a plain resting `KobAsk` / `KobBid` of its token and scale filled in the **same transaction** (`matcher.md`
§4): a sell stop from a resting ask filled at or below it, a buy stop from a resting bid filled at or above it; the evidence
must not decay (`slope` 0), must fill `n ≥ minTouch` base units and must have been exposed at its quote at least
`minRestDaa` before the lock time (`max(UTXO DAA + interval, custody DAA, activeFrom)`). Pair, conditional and
if-done fills are never evidence of the KAS kinds (pair stops read their own evidence, below); an unaccepted continuation (a chained step) is never evidence or updated. Nothing persists:
a stop is only armed by a batch that carries a qualifying fill.

| In a batch | What the matcher does |
|---|---|
| Evidence | the fills of plain resting orders the class walks produced (the planner does not buy to create evidence) |
| Triggered fill | an unarmed stop served by the evidence walks what the other classes left, at its trigger price, in class-2 order among triggered stops; it is never passive liquidity and never takes its own evidence's liquidity, so it is sequenced after the trade that triggers it; lowered with `evidence` = that fill's leg |
| Update | every other listed unarmed stop the evidence serves (and every trailing stop whose UTXO is `trailWait` old and whose opposite-side evidence justifies a step) gets a `BatchUpdate` inside the batch's objective: its cost (its bytes at the fee rate, at least the measured `updateFee` of its token program scaled by `fee rate / 100`) is charged, its `keeperTip` is income, and it is included whenever the batch stays profitable (a tip of 0 arms when the spread pays for it), highest tip first, within the byte budget; only while the batch would otherwise fall below `--min-profit` are updates dropped, the worst `keeperTip` minus cost first (the later in tip order on a tie); a standalone arming batch (its fills pay no spread) keeps an update only when `keeperTip` is at least its cost; one input per covenant id, `activeFrom` and `trailWait` (CSV) respected |
| Income | the batch's change takes the `keeperTip` of each update (a priority fee on top of the crossing spread); triggered fills pay like any fill |
| Next tick | an armed stop runs its band auction with class-2 priority, no evidence needed |

`--no-arm` turns updates off (triggered fills stay). The indexer's events name the evidence (`detail.evidence`, Part B, `indexer.md`).

### Bid delivery

A delivering bid or pair order carries a mode (`docs/design/bid-delivery-spec.md`). Mode 0: each fill makes a new token UTXO
for the maker. Mode 1: the fill adds the bought tokens to the order's bought-custody (one extra token input once it exists, one
output), and the maker gets them when the order ends, is refunded or cancelled, or claims them. Mode 2: the fill may top up the
maker's receive UTXO (the token's first input; at most one top-up per token per transaction) and keeps `topupTip`; a fill of
`n` at most the UTXO's threshold, or a second top-up, delivers plainly. The matcher counts the bought-custody and the receive UTXO
as token slots, and `pair_keeper_tips.json` / `compute_budgets.json` carry the delivery shapes.

### Pair orders

A pair order of tokens A / B (`KobPair`, `KobCondPair`, `KobIfdPair`; one template each for both sides and both families,
`order-types.md`) quotes token B per whole A and enforces only its own guarantees: an ask receives at
least `ceil(n × p / scale(A))` of B for n base units of A, a bid pays exactly `floor(n × p / scale(A))` of B and receives
exactly n of A, both release `floor(n × tip / scale(A))` sompi of their prefunded KAS tip to the matcher. The reference
matcher fills them in the global batch (`matcher::pair`, `matcher.md` §3.5) in two ways, and never from inventory (it sells
no tokens of its own; with the opt-in surplus-inventory policy, below, it may keep a netting surplus):

| Way | |
|---|---|
| Netting (first, in every allocation) | the pair orders selling token X for token Y against those selling Y for X (an ASK and a BID of one pair, or an ASK of A/B and an ASK of B/A), best limits first, any number per side; each at its exact covenant amounts; the token balances of the group kept exact: the B the netted bids pay beyond what the netted asks receive (the surplus) goes to the pair asks' deliveries (minimums: the builder hands it to the first one), or, when that pays, is sold to plain KAS bids of B (the matcher earns their KAS); a sell-first entry's exit custody and a bid's A are exact, so a surplus of a token needs a pair ask buying it |
| Route (the remainder) | a pair order enters the KAS books as two legs sharing its covenant input: its Sell leg sells the token it releases into plain `KobBid`s of that token, its Buy leg buys the token it receives from plain `KobAsk`s of it (a pair ask's purchase may take more when an ask's minimum fill forces it, the excess on its delivery; a bid's purchase is exact) |

| Rule | |
|---|---|
| Eligible | listed, exact custodies (a sell-first entry: its A and its B prefund), UTXO accepted and at most `t` old, active at `t`, not past its soft expiry, IOC / FOK kill, 90 days idle or UTC deadline, not spent by a pending transaction or an earlier transaction of the tick; TWAP / DCA slices `interval` old (CSV) |
| Class | GTC: resting (class 3); IOC / FOK: immediate (class 1); armed pair stops and stop entries: class 2 |
| Priority | netting: the lowest ratio of what an order receives to what it releases first, then class, tip, age; route: each leg at its implied quote (the Sell leg at what the T one whole A of the order needs costs at the best plain ask of T, less its KAS tip; the Buy leg at what the S of one whole A fetches at the best plain bid of S), ranked with the direct orders of those books by price per base unit → tip → age |
| Quantity | FOK all or nothing; IOC the largest fill; every fill at least `minFill` unless it takes everything left (a netted part on its own too); a GTC rest keeps something in the custody and funds its carrier and tip; a route bound caps what each order routes at the largest fill its route pays on its own (on top of its netted part) |
| Transaction | per token: its program's slots (a 2 x 2 netting needs 4 outputs of one token: an 8 x 8 or 16 x 16 program), one extension commitment; no token output to the operator, except a surplus the surplus-inventory policy keeps (below) |
| Profit | the batch as a whole (`Σ bid all-in − Σ ask all-in + Σ pair tips + Σ update tips − fee`, every amount the exact rounded covenant value): a netting moves no KAS (it pays its fee from the pair orders' tips and the surplus it sells), a route its KAS spread; a unit whose margin does not pay its bytes is dropped with both its legs |
| Pair stops | an unarmed `KobCondPair` stop leg or `KobIfdPair` stop entry is armed (an `update`, or filled and routed when it crosses) by evidence of the same transaction in one of two modes: two KAS-book fills (a plain resting order of A and one of B, the implied rate `a × scale(B) / b`, a sell stop reading an ask of A and a bid of B) or a resting `KobPair` of the pair filled in it (a pair ASK for a sell stop); trailing pair stops are ratcheted by the opposite side's evidence (the most steps) |
| Repeat | a booked pair exit's take-profit before `rptUntil` re-arms its `KobIfdPair` entry in the same transaction (the merge); an exit is never updated next to its entry |

The two legs of a routed order are reconciled to one fill `n` (caps only decrease) before the batch is built and validated in
the engine like any batch. A pair order is never chained within a tick. Prices: a pair fill sets no KAS price (the indexer
records trades, candles and last prices only from KAS-book fills; a routed pair fill's KAS-book counterparties produce their
own trades).

The compute budgets of every pair shape (routes of both sides, netting 1 x 1 and 2 x 2, conditional fills and updates in both
evidence modes, if-done fills, re-arms) are in the kob-protocol table.

### Surplus inventory (opt-in)

A crossed pair match (a pair bid above a pair ask) pays its crossing in token B, not KAS. Without tips the matcher earns KAS
only when plain KAS bids of B can buy that surplus in the same transaction, and a wallet bid's minimum fill (10 KAS) is often
larger than the surplus of a small crossing (a 20 USD order crossed by 1 % leaves 0.2 TUSD, about 4.8 KAS). The surplus then
goes to the pair ask's delivery, the batch earns nothing, and the crossed book is not matched. An operator
may take such a surplus into its own key and count it as income (`matcher.md` §3.5). The pair ask
then receives exactly its floor `ceil(n × p / scale(A))`, all its covenant guarantees (`KobPair.sil`: `tOut >= ceil`).
It is off by default. `--inventory-policy <file>` (on `kobd --executor` and `match`) reads it, strict JSON:

```json
{
  "acceptSurplusTokens": true,
  "haircutBps": 8000,
  "keepCarrier": "200000000",
  "maxFee": "1000000000",
  "periodDaa": "864000",
  "tokens": [
    { "token": "<covenant id, hex>", "minAmount": 100000000, "maxAmount": 5000000000 },
    { "token": "<covenant id, hex>", "refPrice": { "sompi": "2300000000", "per": "100000000" } }
  ]
}
```

| Key | Default | Meaning |
|---|---|---|
| `acceptSurplusTokens` | `false` | master switch of the planner side; a listed token is never sold by maintenance either way |
| `haircutBps` | `8000` | the share of the valuation counted as income (at most 10000) |
| `keepCarrier` | `200000000` (2 KAS) | sompi locked on the operator's inventory output until the owner sells it (and on the UTXO a maintenance merge of inventory leaves); at least `50000000` (0.5 KAS, the KaspaCom KCC20 0.2.5 floor). The order outputs keep their own carriers. 2 KAS is the smallest round value that adds no fee in either fee mode (below) |
| `tokens[].token` | (required) | an allowlisted token (covenant id); every other token's surplus goes to the pair ask as before |
| `tokens[].refPrice` | none | `sompi` per `per` base units: the owner's own valuation (it sells the inventory off-matcher), used instead of the KAS bids |
| `maxFee` | `1000000000` (10 KAS) | the most network fee (sompi) the batches that keep a surplus may pay per period; once spent, no surplus is kept until the period ends. Checked before each batch: the batches of one tick count against it in turn (the last batch may overshoot it by its own fee). Set a larger value for a larger budget |
| `periodDaa` | `864000` (one day) | the budget period of `maxFee` and `tokens[].maxAmount`, DAA; it starts at the first tick of the Executor and restarts when it ends. The period's use is kept in `inventory-use.json` in the data directory (next to the database), so a restart continues the period instead of starting its budgets again; delete the file to reset them. `kobd match` keeps it in its `--state-dir` folder; without one, a live `kobd match` keeps no surplus (its budgets would restart with each process) |
| `tokens[].maxAmount` | none | the most base units of the token kept per period; a batch that would keep more than what is left of it keeps none (the surplus goes to the pair ask). Like `maxFee` it counts every batch of the tick, so batches of different pair markets that keep the same token share it. Without it a token's amount is bounded only by `maxFee`: set it for every listed token |
| `tokens[].minAmount` | none | the least surplus worth keeping (base units). With `refPrice`: no bound unless set. Without it the bound is the dust rule, the smallest minimum fill of the bids that value the surplus (a sale of the kept amount alone could fill one), and `minAmount` only raises it (a value below the dust rule, `0` included, changes nothing) |

What the planner does (`matcher::batch`, pure, deterministic):

* A surplus that plain KAS bids take in the same transaction is still sold there first (no inventory risk). Only the rest
  goes to the operator, and only for a token the policy lists.
* A `refPrice` is used only while it is in line with the token's plain KAS book: at most 4 times its best ask and at
  least its best bid divided by 4 (a side the book does not have bounds nothing). A reference left behind by a price move,
  or a unit slip (`per` meant as one whole token instead of base units is `10^decimals` times off), keeps nothing instead
  of valuing worthless surpluses above the market. Units: `sompi` per `per` BASE units (`"per": "100000000"` for one whole
  token of 8 decimals).
* Its value is `refPrice × amount`, or else what the plain resting KAS bids of the token pay for it: best first, each up
  to what it has left in this batch, and each only for an amount its own quantity rules accept (at least its minimum
  fill, or all it has left): a bid that could never take the surplus does not value it, whatever it quotes, so a surplus
  below every bid's minimum fill is worth nothing at the bids (value such surpluses with `refPrice`). The best bid's quote
  alone never values a surplus. Only `haircutBps` of the value counts (8000: 80 % of it, a 20 % cut), and that must
  exceed the fee of the operator's token output (about 205 bytes). It enters the batch's profit
  next to the spread and the tips, so a zero-tip netting whose kept surplus pays its fee is built.
* The batch request names the kept tokens (`keepSurplus`): the builder hands their surplus to the taker (the operator's
  key, one token output carrying `keepCarrier`, 2 KAS by default; `Batch::keepCarrier`) instead of the first pair ask
  buying them. The engine accepts
  the built batch when `change − funding` plus the kept value reaches `--min-profit`, and logs
  `the batch keeps a token surplus as inventory`.
* The matcher only accumulates. The owner sells the inventory off-matcher (its own bot or by hand); the maintenance
  jobs (below) never sell a listed token, whether or not `acceptSurplusTokens` is on, and only merge its UTXOs.

**The kept output's carrier** (owner 2026-10-06: "small enough that there is no penalty"). The carrier is the operator's
own KAS (the accounting counts it; what a smaller carrier does not lock stays in the change), so the only question is the
fee. A token output carries a covenant id, so its KIP-9 storage plurality is 2 and its storage mass is
`4 × 10^12 / carrier` grams. The relay fee does not price storage mass; the storage-inclusive priority fee does once the
storage mass exceeds the batch's fee mass `max(compute, 2 × bytes)`. Measured on the zero-tip TBTC/TUSD keep batch
(`tests/matcher_crossmatch.rs`; KCC20 8/8 tokens, 20,823 bytes, fee mass 41,646, relay fee 0.041646 KAS at every carrier):

| Carrier | Storage mass | Relay fee | Priority fee |
|---|---|---|---|
| 10 KAS | 4,259 | 0.041646 KAS | 0.041646 KAS |
| 5 KAS | 8,231 | 0.041646 KAS | 0.041646 KAS |
| 2 KAS | 20,217 | 0.041646 KAS | 0.041646 KAS |
| 1 KAS | 40,213 | 0.041646 KAS | 0.041646 KAS |
| 0.5 KAS | 80,211 | 0.041646 KAS | 0.080211 KAS |
| 0.1 KAS | 400,209 | 0.041646 KAS | 0.400209 KAS |
| 0.05 KAS | 800,009 | refused: above the block storage limit (500,000) | — |

The smallest batch that can keep a surplus (a KRON / KRON 1 × 1 netting, 11,773 bytes, fee mass 23,546) has no penalty at
2 KAS (storage 20,217) and a higher priority fee at 1.5 KAS (26,881), so the default is 2 KAS. A lower `keepCarrier` (down
to 0.5 KAS) still pays the same relay fee; it only gives the batch a storage-dominated priority mass. Spending the output
later (the owner's sale, a maintenance merge) costs nothing extra: a small input never adds storage mass.

### Economics

A matcher earns, per batch, `Σ bid all-in − Σ ask all-in − network fee`: the crossing spread plus
the makers' optional tips (sompi per whole token). Every KAS amount is the exact covenant value of the leg's fill: a bid pays
`floor(n × (p + tip) / scale)`, an ask receives `ceil(n × (p − tip) / scale)` (rounding favours the makers, at most one sompi per
fill), and the planner never adds a chunk whose rounded amounts lose. Limits are all-in, so makers never pay more (or receive less)
than their limit. The fee is `rate × max(compute mass, 2 × bytes)`, the rate 100 sompi per gram at the floor (higher under
load: "Fee policy" below); measured shapes at the floor
(matcher.md §9, reference 3/3 token unless noted):

| Shape | Bytes | Fee |
|---|---|---|
| 1 bid × 2 asks | 11,753 | 0.0235 KAS |
| armed stop auction fill | 7,377 | 0.0148 KAS |
| repeat take-profit + merge | 11,159 | 0.0223 KAS |

A batch is submitted only when the built transaction's exact profit (`change − funding`) is at
least `--min-profit` sompi (default 1). With zero tips a 0.01 KAS spread per whole token pays a 1 × 2 cross
from about three whole tokens. An update adds about the measured marginal `updateFee` of its token program to the batch's fee
(`kob-protocol/data/keeper_tips.json`: 0.0094 KAS for the KCC-20 programs, 0.0084 KAS for KRON, at 100 sompi/gram) and
earns the order's `keeperTip` (defaults 0.019 KAS, KRON 0.018: twice that fee); the planner charges the cost and counts the
tips as income of the batch, so a crossing too thin to pay its fee alone is still built when the tips of the updates it
enables pay for it, and a zero-tip stop is armed whenever the spread covers its cost. A keeper
earns `refundTip − fee` (defaults 0.030 to 0.125 KAS per program, about twice the fee) per job.

Competing matchers race: the loser's transaction is a mempool double spend (`RejectDoubleSpendInMempool`)
or finds its inputs gone. Both are benign here: the orders involved back off (20 DAA, doubling to
600) and the book is re-read. When the node names the outpoint spent elsewhere and it is an input of one order of the batch
(its order UTXO or its custody: a cancel, a refund, another matcher's fill), only that order backs off; the other orders of
the batch did nothing wrong and are planned again at once. A missing input (an orphan: the spend is already in a block the
book has not shown yet) names no outpoint: the executor asks the node (`getUtxosByAddresses` of the order inputs'
addresses) which of them are gone and backs off only their orders. A batch that reached the mempool but lost to another
transaction spending one of its inputs is dropped as soon as the book no longer lists that input on two ticks in a row
and the node confirms it spent, instead of holding its other orders until the pending timeout (600 DAA). Only a refusal
the node cannot place backs off every order of the batch. The matcher never calls `submitTransactionReplacement`: no blind
replacement of anyone's transaction, its own included. Only the keepers replace, and only their own stuck kills and refunds
("Fee policy", *Replacement (RBF)*).

### Competing executors: weighted selection

Most of those races are never run (`docs/spec/matcher.md` §3.6, `matcher::select`). Like a Kaspa miner sampling the mempool
for its block template, each executor takes, per tick, every *mandatory* work unit (a token's books with the pair orders
between tokens, holding an immediate order or a triggered stop, or an order crossable for `--select-max-defer-daa`, 30 DAA
by default) and a weighted random sample of the others: a unit is drawn with probability proportional to its profit per
byte (to the power `--select-alpha`, default 1), without replacement, until it holds its *share* of them. The units it
leaves sit out the tick; another executor usually takes them meanwhile, and none waits past the bound, after which every
executor plans it. The share is the executor's estimate of its fair share, one over the executors racing for the work,
from the fraction of its transactions of *optional* work that lose races: 1 while it loses none (alone, it plans exactly as
the reference planner, every unit in one transaction sequence), about one half against one other executor, one third
against two, never below `--select-min-share` (0.1). While it samples, each unit goes in transactions of its own, so a lost
race costs that unit alone. Inside a unit nothing is random: priority classes, price → tip → age and every user guarantee
are the reference planner's. The keepers sample their due kills, refunds and closes the same way (weight: tip per byte),
with their own share; a job due for the bound is built by every keeper, and so is a sweep. `--no-weighted-select` turns it
off (deterministic, as before); `--select-seed` fixes the random source (otherwise seeded from OS randomness).

Only optional work moves the share. A matcher transaction counts when every order it spends belongs to a unit that is
neither mandatory nor overdue in that tick; a keeper job counts when it was sampled (not overdue, not a sweep). The x402
facilitator's intent executions are not keeper jobs and never count. A race lost on mandatory work leaves the share alone:
every executor builds that work whatever its share, so the loss says nothing about the share the others take. A step that
sent only mandatory work changes nothing. This holds at a share of 1 too, where a race lost on optional work is how a rival
shows at all: the executor tells the units apart after it has planned the tick, from the view the tick started with, so its
plan stays exactly the reference planner's. While the selection is on, each tick that prepared a transaction runs this
pass before its transactions are sent, and the pass copies and sanity-checks the view a second time and computes its
standalone allocation. A transaction restored from the journal at a start counts as mandatory, since its origin is not
kept. The log line `lost a race` says `optional=true` or `false`.

Mandatory work is raced by design. Every executor builds it in the same tick, so with `n` executors each mandatory
transaction is refused at the other `n − 1`, on every node each of them submits to. The selection does not remove these
refusals: class 1 and class 2 work must go in the first batch after it is visible, and the starvation bound must hold. On
TN10 with two executors, whose work was almost all mandatory, that came to about 0.2 to 0.3 refused submissions a second per
executor and node.

Keep several funding UTXOs while competing (`--funding-target-utxos` at least the number of units a tick usually takes): the
transactions of a tick spend them in turn, and one funded only by the change of another unit's transaction is lost with it.

On a simulated race (`crates/kobd/tests/matcher_select.rs`; six token books, 200 one-second ticks) the share of
transactions lost to races falls from 50 % to 15 % with two executors, from 67 % to 28 % with three and from 80 % to 39 %
with five; the fills inside lost transactions by about four fifths; the mean time to a fill rises by a quarter to a half of
a tick, and no crossing waits longer than the bound (plus the tick at which a new order is listed but not yet fillable).

### Fee policy

Every transaction the executor builds (matcher batches, keeper jobs, maintenance jobs, and the x402 facilitator's intent
executions and expiries inside the Executor) pays a rate taken from the node's fee estimate (`getFeeEstimate`, rusty-kaspa v2.1.0;
`crates/kobd/src/fee.rs`). The node answers three kinds of buckets in sompi per gram: a *priority* bucket
(sub-second inclusion), *normal* buckets (the first: sub-minute) and *low* buckets (the first: sub-hour). Each job takes the
bucket of its urgency:

| Urgency | Bucket | Jobs |
|---|---|---|
| high | priority | matcher batches that fill an IOC, FOK, market or streaming order or a triggered stop (their kill is a minute away); keeper kills; x402 intent executions (the merchant waits) |
| normal | first normal | every other matcher batch (resting fills, arms, trailing ratchets); keeper refunds; x402 intent expiries |
| low | first low | maintenance merges and sales; keeper closes and stray sweeps |

* The rate is `ceil(bucket)`, at least `--fee-rate` (the floor, 100 = the relay minimum) and at most `--fee-max-rate`
  (default 10,000 sompi per gram; a lower value than the floor means the floor). The per-transaction cap below is the brake
  that binds first: at 10,000 sompi per gram a 1 KAS cap is reached by any transaction above 10,000 grams.
* `--fee-max-tx-kas` (default 1 KAS) caps the fee of one transaction: one built above it is rebuilt at the rate that fits
  (`rate × cap / fee`), never below the floor (a floor-rate transaction above the cap still goes).
* Profit comes first: a matcher batch is planned at the normal rate (the planner's fee estimates and the profit of every
  allocation use it); an urgent batch is then built at the high rate when its exact profit (`change − funding` of the built
  transaction) stays at or above `--min-profit` there, else at the highest rate that keeps it (never below the normal rate,
  at which it was planned), and at the normal rate when the operator's funding cannot pay the high one. A keeper job is
  built at its urgency's rate when its `refundTip` pays the fee there, else at the highest rate the tip pays, else it is
  unprofitable at the floor as before; a maintenance sale likewise. These prices come from unsigned builds: none is done
  while every rate is the floor.
* Liveness: a kill or refund whose `refundTip` pays it at the floor but not at its urgency's rate is topped up from the
  operator's own funding, at most `--keeper-subsidy-max-kas` per job (default 0.05 KAS; 0: off, the job goes at the
  highest rate its tip pays as above). It is built at the highest rate up to its urgency's that the tip plus that amount
  pays, still within `--fee-max-rate` and `--fee-max-tx-kas`. The order's outputs are what the covenant requires whatever
  the fee (the maker receives `value - refundTip`, its custodies and strays as before): the top-up comes only out of the
  operator's P2PK funding input, which the job must carry (a job without funding is never subsidised). Each funded keeper
  job spends an accepted funding coin of its own and no job spends another's change, so one lost race takes no other job
  with it and every stuck job can be replaced; past the free coins of a tick, jobs go without funding, paid by their own
  tips, and one that does not pay so waits for the next tick. A tick therefore subsidises at most as many jobs as the
  operator has free accepted coins: keep several coins for bursts of kills under fee pressure. An order whose tip
  does not pay even the floor is not subsidised (a maker cannot make the operator pay for its order's end), and closes and
  sweeps never are. With the default subsidy a kill (about 10,400 grams, 0.0104 KAS at the floor, a default refund tip of
  twice that) reaches about 680 sompi per gram. An IOC / FOK / market order on a KAS market, active at once, whose wallet
  sized its refund tip from the priority bucket at placement (`docs/spec/matcher.md` §5,
  `kob_protocol::defaults::scaled_refund_tip`: twice the program's measured refund fee at that rate, at most 5 % of the
  order's KAS value and at most 0.5 KAS, never below the default) pays its own kill at that rate, no subsidy needed,
  unless one of the caps bound it. On the standard 3/3 program `KCC20Ref` (`keeper_tips.json`: `refundFee` 1,864,600
  sompi, 18,646 grams at the floor of 100; default tip 0.038 KAS) the tip reaches 0.5 KAS at 1,339 sompi per gram, for an
  order worth 10 KAS or more, and 0.5 KAS alone pays that measured refund up to about 2,680 sompi per gram
  (50,000,000 / 18,646). Timed IOC / FOK orders, multi-fill market orders and pair orders keep the default tip.
  Subsidised jobs are logged (`keeper job subsidised from the operator's
  funding`, with the `subsidy` in sompi) and counted: `kob_keeper_subsidised_total`, `kob_keeper_subsidy_sompi_total`.
* Subsidy budget: all subsidies together, the increase each replacement adds included, stay within
  `--keeper-subsidy-budget-kas` (default 1 KAS) over any rolling window of `--keeper-subsidy-window-daa` (default 864,000
  DAA, 24 hours), and at most `--keeper-subsidy-max-jobs` (default 8) kills and refunds are subsidised per tick. Once
  either is used up, a job goes at the highest rate its own tip pays, exactly as with `--keeper-subsidy-max-kas 0`, until
  older subsidies leave the window (a job is subsidised with what is left, never more; a replacement whose increase does not
  fit is not sent and the original stays pending). Why: anyone can place many small IOC / GTD orders whose tips pay only the
  floor, timed to expire under fee pressure (which a miner can create and then collect as fees); without the budget each of
  them costs the operator up to `--keeper-subsidy-max-kas`, with no bound on the total. A subsidy is charged when its
  transaction is submitted (also a submit or replacement without a verdict, which may still be accepted) and never given
  back for a transaction that is not accepted: the budget counts at least what the operator paid. The window is kept in
  `<data_dir>/keeper-subsidy.json` (written on every charge; `kobd keep` and `kobd match --keep`: in the `--state-dir` folder, and
  without one no subsidy at all): a restart continues it, so restarts add no budget; a deleted data directory starts it empty. Each charge also records the local time: it counts for at least one window of local
  time (at 10 DAA a second) and at most two, and in between while the chain's DAA score says it is in the window, so a
  node reporting a DAA score far ahead cannot erase the window. A per-maker cap would not help
  (maker keys are free). Using it up is logged once (`keeper subsidy budget of the window used up`); metric
  `kob_keeper_subsidy_budget_left_sompi`. At the defaults the subsidy costs the operator at most **1 KAS in any 24 hours** (raise it with
  `--keeper-subsidy-budget-kas`, or shorten the window with `--keeper-subsidy-window-daa`, e.g. 36,000 for 1 KAS an hour).
* The estimate is read at most every `--fee-refresh-ms` (10 s), only by steps that plan; the last good one is used for
  `--fee-max-age-ms` (60 s) while the node answers none, then every rate is the floor (logged once per outage: `no fee
  estimate from the node`). The policy never stops a job, it only prices it. `--no-fee-estimate` pays the floor always (the
  behaviour before the policy).
* Rate changes are logged (`fee rates (sompi per gram)` with high, normal, low and whether they are estimated); every
  `submitted` line carries the transaction's `fee` and `fee_rate`. Metrics: `kob_fee_rate_high`, `kob_fee_rate_normal`,
  `kob_fee_rate_low`, `kob_fee_estimated` (0: at the floor), `kob_fee_estimate_failures_total`.
* The x402 facilitator of the Executor prices with the runner's rates (inside the intent's own funds: an execution or expiry the
  intent cannot pay at the higher rate is built at the keeper's floor). The standalone `kobd x402` builds nothing at a
  rate of its own beyond the floor; it submits the payers' transactions as signed.
* An IOC / FOK end is priced as a kill, whatever ends it. Wallets give an IOC / FOK order `expiryDaa` = start + 300 DAA,
  before the covenant kill time (start + 600), so its end is always its expiry; the keeper still builds that job as a kill,
  at the priority rate. On TN10 (10-07 to 10-09) every IOC / FOK end went out as a refund at the normal rate and waited up
  to 106 minutes in a flooded mempool.
* Why: under the TN10 flood of 10-02 the node estimated 140 to 194 sompi per gram for the normal buckets and 115 for the low
  one while every KOB transaction paid 100; orders, fills and IOC / FOK kills were accepted 2 to 4 minutes late
  (TN10 soak, 2026-10-02).
* Why the default `--fee-max-rate` is 10,000: on 2026-12-04 the TN10 node's priority estimate rose to about 1,850 sompi per
  gram against the former default maximum of 1,000, and IOC / FOK kills went unpaid: a kill at the clamped rate cost more
  than its fixed floor-rate refund tip ("the fee at 1000 sompi/g costs the operator 2478000 (most 1296)") and was never
  accepted at that rate anyway. The per-transaction cap `--fee-max-tx-kas` stays the brake; wallets now size the refund tip
  of an IOC / FOK / market order from the priority bucket at placement (`docs/releases/changes-2026-12-05.md`).

**Replacement (RBF).** The matcher never re-sends a transaction at a higher fee: a batch stuck at a low rate is tracked as
pending until it is accepted or the pending timeout (600 DAA) drops it and its orders back off, and the next plan is priced
at the rates of that moment. Kills and refunds are the exception (`--keeper-replace-after-daa`, default 100 DAA, about
10 s; `--keeper-max-replacements`, default 3; 0: never): a kill or refund that this process submitted and the node took,
still unaccepted that long after its last submission, is rebuilt from its own request (the same order inputs, lock time and
funding UTXO) at its urgency's current rate, at least a quarter above its stuck rate, within `--fee-max-rate`,
`--fee-max-tx-kas` and the operator subsidy (its subsidy so far plus what the subsidy budget still allows), and sent with `submitTransactionReplacement` (rusty-kaspa v2.1.0, mandatory
RBF: the node takes it only when exactly one mempool transaction spends one of its inputs, here our own original, and the
replacement pays a strictly higher fee rate; the original is removed). Only transactions recorded at their own successful
submission are candidates: a competitor's transaction (ours was refused as a double spend) is never replaced, nor a matcher
batch, a close, a sweep, a maintenance job or a submit that had no verdict. A refused replacement (the original was accepted meanwhile, another transaction spent the order, the rate did
not satisfy the node) ends the replacements of that job, and the original falls back to the pending timeout and backoff as
before; a replacement without a verdict is followed beside the original (whichever a block accepts settles the order). Each
replacement is logged (`stuck keeper job replaced at a higher rate`, with the old and new rates) and counted:
`kob_keeper_replaced_total`, `kob_keeper_replace_refused_total`. The pending timeout still counts from the first submission.

### Keys and funds

The only secret is the operator's hot key (P2PK Schnorr). It is never a command-line argument.
Sources, in order: `--key-file PATH` / `$KOB_OPERATOR_KEY_FILE`, a systemd credential
`kob-operator-key` (`$CREDENTIALS_DIRECTORY`, tmpfs), `$KOB_OPERATOR_KEY` (hex; removed from the
environment once read; it still works, but the error of a missing key no longer suggests it: "no operator key: give --key-file PATH (or
KOB_OPERATOR_KEY_FILE), a systemd credential `kob-operator-key`, or run `kobd setup`, which makes one"). A key file holds 64 hex characters and must be mode `0600` or `0400` (the
process refuses group- or world-accessible files, a file of another account (root aside) and a directory that group or others may
write unless sticky; on Windows it refuses a file another account can read, unless
`KOB_KEY_ACL_STRICT=0`, which turns the refusal into a warning, and checks neither owner nor directory; quickstart 5). A key file inside the data directory is refused
too (a rebuild deletes the data directory, and the key would go with it). The key's own copy is wiped from memory when the
process drops it (on exit); copies made by the libraries that parse it and sign with it are not, so treat the machine's
memory (swap, crash dumps) as holding the key. `kobd setup` generates a key with the OS CSPRNG into a new file that is owner-only before the secret is written (Quick start).

* Fund the key's P2PK address with a few days of operating KAS only; split it into several UTXOs
  (10 KAS or more each) so independent batches and keeper jobs can run in one tick. Change
  outputs chain within a tick.
* Watch `kob_operator_low_funds` (the operator's P2PK balance below `--low-funds-kas`, default 100; the coins pending
  transactions hold count: they stay the operator's until spent). `kob_matcher_funding_sompi` is what a tick may spend
  (not held by a pending transaction), `kob_matcher_funding_total_sompi` the whole balance.

**Funding selection.** The tick orders the operator's spendable P2PK UTXOs by amount (largest first, then outpoint; the change
outputs of the tick's earlier transactions after them). A batch first takes the largest; when the builder refuses it for
`insufficient funds: need N, have H` (every input counted), the batch takes the next UTXOs of the pool in order until the
shortfall `N − H` plus a fee margin for the added inputs is covered, at most `--max-funding-inputs` (8) of them, and is built
again; a batch the first 8 cannot pay waits (`skipped why=lowering: insufficient funds`). Before this release a batch was
handed the largest UTXO only, so a pool of several smaller UTXOs failed batches by 1 to 9 KAS that its total could pay (TN10
soak, 2026-10-01: 10 skips in 30 minutes). Deterministic, and the planner's other choices do not depend on it.

**Consolidation.** While the pool holds more than `--funding-target-utxos` (4) accepted UTXOs, every batch also spends up to
`--consolidate-funding` (2) of the smallest, which its one change output merges (about 0.0003 KAS of fee each at 100 sompi per
gram). A batch whose profit would fall below `--min-profit` with them is built without them. `--consolidate-funding 0` turns it
off. The bank's top-ups and the carriers the maintenance jobs free (below) thus end up in a few large UTXOs instead of many
small ones.

### Maintenance

The planner never leaves a token to the operator (a pair order's surplus goes to a pair ask's delivery or is sold to KAS
bids) unless the opt-in surplus-inventory policy keeps it (above), but tokens can still reach the operator's key, each on
a token output with its own carrier (`EngineConfig.token_carrier`, 10 KAS). Left alone they lock KAS: in an early TN10 soak
each executor held 22 to 28 such UTXOs after 51 minutes (220 to 280 KAS of carriers for a few cents of tokens). With the
matcher enabled (the Executor's default), the runner runs the maintenance jobs
(`kobd::maintenance`) after the tick's matcher and keeper transactions, over the operator's own key-owned token UTXOs
(the indexer's `token_holdings`, owner = the operator key, live; never an order's custody or stray), per token:

| Job | When | Transaction |
|---|---|---|
| sell (opt-in: `--dust-sell`) | a plain `KobBid` of the token's market (program, extension commitment), live, not spent by a pending transaction or backed off, accepts a fill of what the operator holds (at least its minimum fill, or a fill that ends it), the `--inventory-policy` file does not list the token (surplus inventory is the owner's to sell), the bid pays at least 90 % of what the book's resting plain asks of the market charge for the same amount (the price floor, below), and the sale pays more than its fee (`proceeds − fee ≥ 0`) | the operator, as taker, sells as many base units as the best such bid takes (highest all-in per base unit, then age) from up to the program's token inputs; the bid delivery is the bid's; the unsold rest comes back as one token UTXO; the bid's KAS and the freed carriers go to the change |
| merge | otherwise, the operator holds at least 2 token UTXOs of the token | up to the program's token inputs (`Kcc20Ref` 3, 8/8 8, KRON 4; the oldest first) become one token UTXO; the other carriers go to the change (fee only, about 0.01 KAS) |

At most `--maintenance-max-jobs` (2) per tick; their inputs are reserved like every pending transaction's, so the next tick
continues with what is left. KCC-20 jobs pay their fee from the carriers they free; a job on KRON tokens held by address
presence takes the smallest funding UTXO (the presence; its change returns it). Every job is built with the `kob-protocol`
builders (`SendTokens`, a taker `Batch`), signed and validated in the engine, submitted with kind `merge` / `sell` and logged
(`maintenance: the operator's token UTXOs`, with `released`: the carriers it moves back to the funding). A sale runs only on
bids the matcher's tick left: a bid that crosses an ask is the matcher's. `--no-maintenance` turns both off.

**The sale is opt-in** (`--dust-sell`, also `KOB_DUST_SELL=1` (or `true`, `yes`, `on`; `0`, `false`, `no`, `off` leave it off); in `kobd.toml` `[launch] args = ["--dust-sell"]`). Maintenance, the merge and the sale, runs only under `kobd --executor`: standalone `kobd match` reads its book from `--book-file` and holds no operator tokens, so `--dust-sell` there does nothing (it warns).
By default maintenance only merges, and unsold holdings stay with the operator key, merged. Why: a third-party operator must be
safe by default, and any price floor taken from the book can be posted into (the residual in the floor section below). An
operator who turns the sale on accepts that residual for the tokens the `--inventory-policy` file does not list. `--no-dust-sell`,
the earlier switch, is still accepted and does nothing (one line in the log says so).

**The sale's price floor** (`MaintenanceConfig::sell_floor_bps`, default 9,000; only with `--dust-sell`). A sale is housekeeping, not trading, so it
never goes far below the market: the bid must pay at least 90 % of what the book's resting plain asks of the token's market
charge for the same amount, the cheapest first, as many as it takes to cover it (the price of the ask that completes the
amount). Each ask counts only for what a buyer of the rest of the amount can take from it in one fill (its minimum fill, its
FOK range, the dust bound of a partial fill): an all-or-nothing ask larger than the holding counts for nothing (finding
D-1). An ask also counts only when one fill of it ranges over at least half the amount, from its minimum fill
to the most one fill takes (its `maxFill` and dust bound), and only when it is not FOK: an ask that sells to buyers of one
size only is the poster's own sale (findings R2D-1, R3D-1). And it must have been open to every buyer at the price it now offers
for at least 600 DAA (about one minute): from the latest of its UTXO's DAA score plus its TWAP `interval`, its custody's DAA
score and its `activeFrom`, the exposure the covenants measure for a stop's evidence (finding R4D-1). An ask placed, filled or
amended in the last minute is left out until it has been open a minute, and a decaying ask (an auction) never counts.
These rules leave out honest small asks, honest asks that just traded and honest auctions, never the other way, so in
a thin or busy book the sale is skipped (`sell: no resting asks ...`) rather than priced too low.

Why no order kind or field makes an ask count for longer or for more than buyers could take (each has a test in
`crates/kobd/tests/sec_exec_maintenance.rs`):

| Kind or field | Why it cannot fake the floor |
|---|---|
| `activeFrom` | no fill is valid before it, so the minute starts there (`an_ask_that_activates_late_...`) |
| TWAP / DCA `interval` | a slice is fillable only `interval` DAA after its UTXO, so the minute starts there (`a_twap_slice_counts_a_minute_after_it_opens`) |
| decay, auction (`slope`, `priceEnd`) | the quote only falls, so today's price was not on offer a minute ago; such an ask never counts, even resting at its end price (`a_decaying_ask_...`) |
| `minFill`, `maxFill`, the dust bound of a partial fill | one fill must range over at least half the amount (`a_max_fill_capped_ask_...`, `an_all_or_nothing_ask_...`) |
| FOK, all-or-nothing, stacks of them | never count (`a_fok_ask_...`, `an_exact_size_all_or_nothing_ask_...`) |
| a fill, a partial fill, an amend, a merge or sweep that spends the order | the next state is a new UTXO, so the minute starts again; a fill never moves a non-decaying quote (`a_fresh_ask_...`) |
| a custody newer than the order UTXO | the minute starts at the custody's DAA score (`an_ask_counts_from_its_newer_custody`) |
| expiry (soft expiry, the IOC / FOK kill time, the 90-day idle limit, a UTC deadline) | an ask past it is no candidate; one not yet past it was live the whole minute, since these only end an ask (`an_expired_ask_...`) |
| stop and if-done arming, booked exits that merge their entry, curve levels, pair asks | only plain `KobAsk`s of the token's own KAS market count (`only_plain_asks_set_the_sale_floor`) |
| KRON forms | the same states and the same rule; every test runs in both families |
| an unaccepted (mempool) ask | no DAA score, so no exposure (`an_unaccepted_ask_...`) |

**What is left.** An attacker who leaves a real ask of at least half the sale's size buyable at a low price P for a minute
sets the floor at P, and its own bid at 90 % of P then takes the holding. The cost is the risk that someone else buys the
ask at P first. Where executors are active and any bid at or above P rests on the book, the first executor tick fills the
ask against it (the operator's own matcher included), so the attack loses the attacker the difference; and while such a
bid rests, the sale goes to it rather than to the attacker's lower bid. Where there are no executors and no such bid, only a
taker who notices the ask within the minute stands in the way, which in a quiet market is little. So the loss is bounded
by the operator key's holding of tokens the `--inventory-policy` file does not list: the matcher leaves none there by
default (a route delivers every unit it buys), so it is tokens sent to the key, or inventory left after its token was
removed from the policy file. This is why the sale is off by default: an operator who passes `--dust-sell` accepts it. With
the sale on, keep that holding at zero or list such tokens in the policy file (they are then only merged). With too few asks to price the amount nothing is sold, and the UTXOs are merged instead (the merge frees the carriers
as well); the skipped sale is logged with its reason (`sell: no resting asks ...`, `sell: the best bid pays ... below 9000 bps
of the asks' price`). A low bid alone therefore never takes a holding, and an ask posted to lower the reference must itself offer
the whole amount at that price to everyone. `0` turns the floor off (any bid that pays the fee, the earlier rule).

**Surplus inventory is not sold here.** A token listed in the `--inventory-policy` file is inventory the matcher
accumulates on purpose; the owner sells it off-matcher. The sale job skips it (`sell: surplus inventory (the owner sells
it off-matcher)`), whether or not `acceptSurplusTokens` is on, and only merges its UTXOs. This also keeps the inventory
away from the sale entirely; the price floor above covers what the policy file does not list (a token removed from it, or a
run without the file). Unlisted tokens (stray dust) are only merged, or with `--dust-sell` sold under the floor.

### Node

**Chain proofs** (`[chain_proof]`, on by default; `rpc::proof`). One node cannot make the indexer apply a chain block it
forged, whichever node served the batch: every header must hash to its block, link to the chain block before it, meet the
target of its `bits` (kHeavyHash, rusty-kaspa's `kaspa-pow`) and not claim a target easier than `floor_factor` (default
4) times the median of the last `floor_window` (600) headers, nor than a network minimum (`min_difficulty`: 1e13 on
mainnet, 1e4 on testnet-10); every transaction must hash to its id; the native lane, and every user lane on which the batch
spends an output the store tracks (`docs/spec/indexer-lanes.md`; the coinbase lane is never read), must fold into the tip a KIP-21 lane proof (`getSeqCommitLaneProof`) shows against the last chain block's
`accepted_id_merkle_root`, so no native transaction can be hidden or added; and the signature scripts of every
transaction that can matter to KOB must match its merged block, whose transactions must match its `hash_merkle_root`
and which must be in the merge set of the chain block that accepted the transaction (a direct parent, or found below one
of its other parents through headers that hash to the parents named, at most 128).
A batch that fails is refused, logged, not applied, and the node at fault is given up (a public node) or alarmed (a
named one): the node that served a proof, header or block that fails on its own, else the node that served the batch. The
difficulty floor is a heuristic against trivial `bits`, not the node's difficulty adjustment; on testnet-10 the proof of
work itself is cheap. Its targets are stored once a minute (`meta` key `chain_proof_floor`) and read back at the start
when within 36,000 DAA of the cursor, so a restart keeps the floor (`chain_proof.floor_headers` in `/v1/health`). Cost: one kHeavyHash per chain block, one lane proof call per lane per batch, `Full` verbosity
(about 1-4 % more bytes than `High`), one `getBlock` per merged block holding a KOB transaction (over the node's Borsh
endpoint when one is known: `docs/ops/indexer.md`, *Borsh windows*). The calls of a batch go
out together, 8 at a time over as many connections, and a window from another node is compared with the primary
meanwhile, so a batch waits a few round trips to the primary, not one per merged block (one by one, about 0.3 s each to a
remote node, they held the follower to 1-1.5x chain speed on the TN10 soak).
**A tip reorg at a batch's end.** A window that runs to the sink ends at the newest chain block, which a tip reorg can take
off the chain before its lane proof is asked. The node then answers "not in the selected parent chain". The follower
cuts the same batch to its chain blocks at least 10 blue score below that end and proves them at their own last block,
in the same step. It fetches nothing again for that: not the window, not the anchor's lanes and not the merged blocks.
The cut batch is proven as any batch that ends there, and the chain blocks cut off come with the next step. Only when no
chain block lies that deep, or the new end is off the chain too, is the window fetched again from the cursor, ending 10
blue score below the sink, at most twice in a step. Every such answer counts in `chain_proof.lane_proof_failures`.
Merged blocks fetched for a proof that did not finish are kept for the next attempt and checked again against their
hash, not fetched again. Left to the node: a lane other than the
native one that a batch hides entirely (until it next shows up), and the spent outputs attached to inputs, which are
read for untracked trigger evidence only: a spend of a tracked output is read from the store's own output, looked up by
outpoint.

**Lane load** (finding R9C1-H1).
- **The lane rule.** KOB state is created only by native-lane transactions. A transaction on a KIP-21 user lane can only end
  what the index tracks (`docs/spec/indexer-lanes.md`). A user lane is proven only where it spends an order output whose
  template does not pin the native lane, which on the pinned templates never happens. Junk transactions on lanes of
  their own, and spends of plain outputs, strays or holdings, cost the index no lane proofs. A user-lane spend that
  cannot exist on chain (an order of a pinned template, or a live order's custody without the order) changes nothing,
  and kobd logs it at WARN, at most once a minute.
- **What still costs proofs.** Only orders of retired templates that a store still holds, each ending at most once, at two
  lane proofs. The bound is in `docs/ops/api-bounds.md`, *Lanes*.
- **Against a remote node** (the supported setup: RPC only, someone else's server).
  - The node has no batched lane-proof call today, so each lane costs two calls of its own.
  - kobd proves what still needs proofs at about `8 / (2 × call time)` lanes a second: about 13 a second at 0.3 s a call, 4
    a second at 1 s, so each proven lane delays the index by 75 ms or 250 ms.
  - A shorter burst falls behind (`catching_up`, the cursor's true age shown) and recovers at the same rate.
- **Calls in the normal case go down.** A window that shows no user-lane spend of an order of a retired template proves
  the native lane alone: two lane proofs. Before, it proved every lane it showed, two each.
- **Optional: a node next to the index.** An operator may run one on the same host or LAN. Its lane-proof rate is an
  estimate until measured: 2,000 to 8,000 lanes a second at 0.5 to 2 ms a call.
- Consensus allows at most 500 new lanes a second.
- **How an operator tells lane load from a slow node.** `/v1/health` `chain_proof`:
  - `lanes_pending` (lane proofs still to fetch for the piece in progress), `lane_proofs_answered` rising, and
    `lane_proof_failures` flat mean lane load;
  - `lane_budget` (lanes a piece takes, from the measured call time: 4,096 against a fast node, down to 64 against a slow
    one);
  - `user_lanes_proven_total`;
  - `impossible_user_lane_spends_total` stays 0 on an honest node: it counts user-lane spends of pinned orders or their
    custody, which no chain holds and the indexer ignores. Above 0, change the node (the log names the last transaction).
  - the status line says `proving lanes: N pending, M answered, K a piece` while it lasts.
  - A slow node instead shows failures or timeouts and an `authority_pace` of `failing`.

**After a "too deep" gap.** A lane proof the node calls too deep, of a cursor older than the pruning depth, halts the
follower with that message.
1. Point `--rpc-url` (or an extra node) at a node that still proves the cursor, if there is one: an archival node, or one
   whose pruning point is older.
2. Otherwise rebase. The recovering follower does it by itself when the node no longer knows the cursor; else run
   `kobd db rebase` by hand. The store moves to the node's pruning point, and its tracked orders are reconciled with the
   node's UTXO set: those the node no longer has are closed `gap`, successors under the same script are adopted.
3. Orders created inside the skipped stretch and still open are missing until their makers import them (7.5).
4. The rebase takes minutes. Following from the pruning point then means catching up about 30 h of chain, which takes hours
   (not measured). Under continued lane load it falls behind again at the rates above.

Run a rusty-kaspa v2.1.0 node with `--utxoindex` (funding lookup), `--retention-period-days=7`,
`--disable-upnp`, RPC on loopback only, never `--unsaferpc` (the recommended setup), or use public nodes (*Public nodes*
below). The executor speaks JSON wRPC by default (`--rpc-url ws://127.0.0.1:18210` on testnet-10, `:18110` on mainnet), or
Borsh wRPC for every call when the URL is a Borsh endpoint (a path ending in `/borsh`, or a node's default Borsh port
`17110` / `17210` with no path: `--rpclisten-borsh=default`): `rpc::bridge` carries the same calls (`getServerInfo`,
`getBlockDagInfo`, `getSinkBlueScore`, `getBlock`, `getVirtualChainFromBlock`, `getVirtualChainFromBlockV2`,
`getUtxosByAddresses`, `submitTransaction`, `submitTransactionReplacement`, `getFeeEstimate`, `getMempoolEntry`,
`getSeqCommitLaneProof`) with the
node's own request and response types, so every part of the executor (indexer, matcher, keepers, x402 facilitator, setup)
reads the same answers over either encoding. It checks the network id
and the sync state every tick and does nothing while the node is not synced. Transactions go
through `submitTransaction` (the REST API drops per-input compute budgets). Acceptance: accepted, then final after 100 DAA; a
removed chain block moves its transactions back to pending and they are resent (idempotent). Under
the Executor, the indexer's follower supplies acceptance (Part A); with `match` / `keep --book-file` the
process follows it itself with `getVirtualChainFromBlockV2` at `Low` verbosity (a second follower
that only knows the ids it submitted).

**Calls the follower needs, and the node-call check** (`rpc::probe_calls`). A chain authority must serve
`getVirtualChainFromBlockV2` and, with chain proofs on, `getSeqCommitLaneProof`. Before its first step, and again whenever
the authority changes (a promotion, a replaced public node, a failover switch), the follower asks both at the node's sink.
Any answer of the call, an error such as "too deep" included, counts as served. The outcomes:

* The node says it has no such call ("method not found", "not implemented", "not supported", "unavailable in safe mode"):
  the follower stops (`state = stopped`, the status line `indexer STOPPED`), with `halt_reason` `the chain authority lacks a
  call the indexer needs: it does not serve <call> (...); run a node of rusty-kaspa v2.1.0 or later, then restart` (for
  `getSeqCommitLaneProof` also `or set [chain_proof] enabled = false`).
* The node closes the connection on the call twice while it answers `getServerInfo` (an older node, or a flaky link): a
  warning in the log, `the chain authority may lack a call the indexer needs (an older node?); not stopping on it, checked
  again`. The check runs again at the next step; the follower never stops on this.
* No answer, a timeout or IBD: checked again at the next step.

Every other node that may serve windows, cross-check or lead is checked too, within 30 s each. One that lacks a call, or
closes the connection on it, is dropped from the chain roles (it still takes submissions): a public node is given up for
another, a named node raises a node alarm (`node_alarms` in `/v1/health`, `NODE ALARM: <url>: <why>` on the status line).
A dropped node is checked again after 5 min, the wait doubling while it still lacks the call, up to 40 min; once it serves
the calls it is back in its roles and the alarm ends. kobd checks no minimum node version.

**Sync gate.** Nothing is rewound, halted or moved on the word of a node that is not synced (a reset or re-syncing node may
not know the cursor yet). Before a rewind or a gap on a cursor the node disowns (`cannot find header`, `retention root`),
before a halt on a `removed` list that contradicts the store, and before a gap on a lane proof that is too deep,
`getServerInfo` must say synced. While it does not, the follower retries in `node_unavailable` (status line `indexer
waiting for the node (the node is not synced: ...)`). Once the node is synced the question is asked again: a cursor it knows
now is followed on with no rewind and no gap (`the synced node knows the cursor again: <hash>; following on, no gap`), and a
contradiction is fetched again (`the node is synced now; asking it again before halting: ...`); only one that still holds
halts. The recovery past a gap (Part B 7.4, `indexer.md`) likewise moves the store only when the synced node still disowns the cursor
(`the node is not synced: the store is not moved past the gap until it is`). A lane proof the synced node can no longer
serve because the cursor is before its pruning point is a gap (`the node can no longer prove the chain at the cursor: ...`)
that names the ways out: a node that still proves it, `kobd db rebase`, or `[chain_proof] enabled = false`. It is not a
pruned gap, so the recovery does not move the store past it.

**Public nodes** (`rpc_url = "resolver"`, `--rpc-url resolver`; the default: the setup's first choice, and what a configuration
without `rpc_url` uses). The executor asks the Kaspa
resolvers (rusty-kaspa `rpc/wrpc/client/Resolvers.toml`: `*.kaspa.stream`, `*.kaspa.red`, `*.kaspa.green`, `*.kaspa.blue`;
`GET {resolver}/v2/kaspa/{network}/tls/wrpc/borsh`, tried in a random order with a 5 s timeout each) for public nodes, which serve Borsh wRPC over TLS only. It always uses two, on different hosts
(`rpc::resolver`). Observed 2026-10-22: the `json` encoding was `NOT FOUND` on every resolver, for every enabled group, so only `borsh` names nodes.

* `resolver` is the chain authority; a second entry `resolver:2` is added by itself. It fetches windows of transaction
  bodies (checked against the authority as any other node's, Part B 3, *Several nodes*), takes every submission, and vouches
  for the authority's own answers: each single step and each window the authority serves is compared with its acceptance
  data from the same start (the same chain block at every position, the same accepted transactions), and only what both
  report is indexed: chain blocks the other node does not report yet wait for the next poll. Near the tip honest nodes
  differ: another chain block less than `[cross_check] contradiction_depth_daa` (default 600, a minute) below the newest
  block both report, or a shallow reorg one node has seen first, is lag. It is counted apart as `tip_differs`, logged at
  debug, and nothing past it is indexed until the two agree. A real contradiction (another chain block deeper than that,
  other accepted transactions in the same chain block, or the other node not knowing a deep cursor) asks a third node: a
  further `resolver` entry if configured, else the referee (`resolver:99`, a public node of its own resolved on first use).
  If it agrees with the authority, the cross-checking node is given up and the answer is indexed; if it agrees with the
  cross-checking node, the authority is outvoted, nothing of its answer is indexed and the other node takes the role; with no
  third node (or one agreeing with neither) nothing past the contradiction is indexed, and when it persists (three times in a
  row) the cross-checking node is given up for another, then (three more) the authority's. Counted per node
  (`disagreements` in `/v1/health` `nodes`, the status line).
* **The authority's copies of KOB transactions** (finding C-H1). Transaction ids do not cover signature scripts,
  and a block body is valid without valid signatures, so a real block may carry a same-id copy of a KOB transaction with
  other signature scripts, which passes the chain proofs (the merged block is real). So the chain blocks of the authority's
  answer that hold a transaction that can matter to KOB (a tracked order or token, a KOB payload) are fetched from the
  cross-checking node too, and must agree in everything the indexer reads (signature scripts and spent outputs included;
  `ChainSource::confirm_bodies`). A difference applies nothing and asks a third node as above: it has the authority's copy,
  and the cross-checking node is given up; it has another, and the authority is outvoted; none, and nothing applies until
  they agree (three such disagreements in a row give the cross-checking node up for another, three more the authority's
  node; a successful comparison starts the count again). A cross-checking node that cannot give its copies (none can be asked
  now, or its window requests fail or time out while it still answers the id check) holds the batch back like the id check
  does, but only for `single_node_after_secs` (120 s) from the first such failure in a row: after that the authority's copies
  apply on the chain proofs alone, and `/v1/health` shows it (`cross_check_alone: true`, `cross_check_reason` naming the
  node and its last failure, a `cross-check:` entry in `node_alarms`). Its failed copies count as failed windows, so it is
  benched for bodies, and while it backs off or is benched it is not waited for; it is asked again after that, so a node
  that keeps failing costs at most one 30 s timeout per bench (60 s doubling to 15 minutes). Its first comparison ends it
  and starts the clock again, and so does a failure more than 120 s after the previous one (a new streak). A
  difference is never this case: it applies nothing, as above. Only a lying authority gains from unchecked copies. It cannot
  forge a copy, but it can make the windows large (a sequential window doubles while the authority answers fast, up to
  2^20 blue score or 256 MiB), so a comparison that gets no copy shrinks the follower's window as a timeout of the authority
  does (to a quarter). A failed copy also backs the node off (5 s, doubling), so within the 120 s it is asked
  for the window, a quarter and a sixteenth of it (30 s each), and the window grows again only after a comparison succeeded. The 120 s are the
  exposure the id check accepts already. **What can matter, and the extra load** (finding R2C-M2): a transaction matters when it spends a tracked
  output, carries a token output of a traded or allowlisted token, or holds a KOB1 placement record whose output carries the
  record's order script under a covenant binding. Any other KOB1 payload (one that does not decode, a note, a sweep or an
  amend next to no tracked order, an order record no output carries) is read from the payload alone, and an order record no
  output carries is recorded only within the same bound as an undecodable payload (256 per reorg window, as the stand-in
  `KOB1\xff`). So forcing work takes a real placement per transaction, but not more capital: a maker's cancel constrains no
  output, so one transaction can cancel the previous order (a tracked input) and place the next one, reusing the same KAS
  carrier (about 0.1 KAS). Flagging every chain block costs about one network fee per block; the load per window
  stays bounded as follows. In the worst case, a flagged transaction in every chain block of a window: one `getBlock` per merged block that
  holds one (from the authority), and from the cross-checking node at most 4 window requests per window, or, past 4 runs,
  one copy of the window from its first flagged chain block to its last (at most one extra copy of the authority's window,
  each answer at most 256 MiB, asked one after another). The referee is asked the same only on a difference.
  **Whether the chain authority keeps up** (findings R2C-M1, R3C1-M1, R4C1-M1, R5C1-M1, R5C1-M2, R6C1-M1): decided from two
  things only, the header time of the cursor's chain block as it was verified when the block was applied, and the local
  clock. No field of any answer of the authority (its sink, its virtual DAA score, "more follows", an empty answer, how
  long it takes to answer) and no claim of another node enters it. The *lag* is the local wall clock minus that header
  time, and it is judged **every second**, inside a step as well as after it: between two commits the cursor time stays
  as it was, so a lag that rises above the tolerance while the authority holds an answer back is seen while it is there,
  not only at the bottom of its sawtooth right after the next commit (finding R6C1-M1). While it is at most **90 s**
  (`AUTHORITY_LAG_TOLERANCE`), the authority keeps up (an honest node at the tip is seconds behind; the web leaves an
  indexer whose lag is above 120 s and returns to it at 100 s or less, above this tolerance). Above it, the authority must gain on real time: in every **180 s**
  (`AUTHORITY_STALL`) of the time the follower waits on it the lag must fall by at least **90 s**. A *period* begins when
  the lag rises above 90 s and ends once the lag has stayed within 90 s for a whole period (a lag that rises above it
  again before then continues the period). A period that reaches its end without the gain is the authority's failure:
  the step in flight is given up at once (an answer held back does not keep the role) and the authority is handed over
  as below (*A failing chain authority*); with nothing to hand over to, `/v1/health` says so: `authority_pace.state`
  `failing`, `ok` false, `/v1/health/ready` 503, `caught_up` and `within_lag_tolerance` false (the matcher, keepers and
  maintenance plan nothing), `kob_indexer_authority_failing` 1, `CHAIN AUTHORITY NOT KEEPING UP` on the status line, and
  `stale` 10 minutes after the last progress (progress is stamped each second only while the verdict is `keeping_up` or
  `gaining`, so a step of 7 minutes stamps nothing just because it ends). Not configurable. An honest catch-up gains far
  more (14.6 s of chain a second measured; even one at 5 times real time gains 720 s a period), so it is `gaining`, `ok`,
  until it is within 90 s. **Whose time it is:** only time the follower spends waiting on the authority runs the
  period's clock and the budget below. Time it waits on another node (the cross-checking node's copies of KOB
  transactions, and the backoff after kobd's own refusal to apply an answer no cross-checking node vouched for yet,
  which ends after `single_after`, 120 s, at most) or on itself (its database, its own parsing and proof checks, the
  backoff after its own database or storage failure) does not, and the lag it adds moves the period's starting lag up
  by as much, so it is not the authority's either. Whose time it is comes only from kobd's own code, never from what a
  node sent: every error, timeout or malformed answer of a call to the authority is the authority's, whatever its text
  says, and so are the backoff after it and the pause between polls (finding R7C1-M1). While the authority is asked at the same
  time as another node (lane proofs while the copies are compared), the time is the authority's. A wait given up in the
  middle (the step aborted) leaves no label behind (finding R7C1-M2), kobd's own work is never given up half done, and the
  bookkeeping of a batch already in the store (the cursor's time, the health report, the floor, the notices) is
  finished before a step can be given up. **A backstop bounds the mix:** a period that began more than **30
  minutes** ago by the wall clock (`PERIOD_WALL_MAX`), the lag still above 90 s and not fallen by at least 90 s in those
  30 minutes (`PERIOD_WALL_GAIN`: the cursor advanced less than 31.5 minutes of chain), fails whoever's time it was: the
  authority is handed over, or with no other node `/v1/health` says `failing` (and no step is given up for it). It
  judges progress, so an honest catch-up on a slow host, which gains on real time however much of the time is kobd's
  own, passes it. **The chain's own proving load is no failure of the node** (finding R9C1-H1): a period in which
  the lane proofs the node answered rose by at least 48 (what 8 calls in flight answer at the 30 s per-call bound) and
  no lane-proof call failed or timed out is progress although the cursor waits for them, and every proof fetched is
  kept across steps, so a step given up resumes where it stopped. A node slower than the per-call bound times its calls
  out and is judged as before; the 30-minute backstop still applies. The sustained rate of new lanes an index keeps up
  with is about `8 / (2 × call time)` a second (13 at 0.3 s, 4 at 1 s); a burst of more falls behind (`catching_up`,
  the true age shown) and recovers at that rate, within the node's pruning depth (30 h). A gap of more than 30 s (`PAUSE_CAP`), on
  the monotonic clock or between it and the wall clock (the process stopped, the host suspended, a step of the wall
  clock), starts the period again from the lag at that moment, the backstop's clock too; a database task that took that
  long (a disk that hung) starts the period again but not the backstop's clock. A new authority (a handover, a failover
  switch, a restart of kobd) begins with no period. **A step is bounded too:** the small calls a follower makes at every step
  (the sink, the DAG info, a header, a lane proof) have 30 s (`SMALL_CALL_TIMEOUT`), and a timeout counts against the
  node; `rpc_timeout_secs` (180 s) is left for the large windows of a catch-up. **What a node can hold back, at most:**
  the index within 90 s of real time for good (`ok`, the web uses it); above that, one period: about 270 s of lag from
  the tip (90 s to pass the tolerance, 180 s of period), or the lag it found plus 180 s, then it loses the role, whether
  it answers or holds an answer back. **Excursions:** once an authority has kept up (its lag within 90 s), the time the
  follower waits on it with the lag above 90 s is limited to **300 s in any rolling hour** (`EXCURSION_BUDGET`,
  `EXCURSION_WINDOW`); past it, it is `failing` and handed over as for a failed period. Whether it kept up and what it
  spent follow the node, not the stint: a node that gets the role back within the hour (after a dropped connection, or
  after it was deposed) carries them on. A node that swings the lag above the tolerance and back within each period (each swing must be
  followed by a whole period within 90 s) therefore gets two swings at most: before its deposal it holds the lag above
  120 s for at most about 240 s of an hour (two excursions of 180 s and 120 s, each spending its first 30 s rising from
  90 s to 120 s), about 7 %. The catch-up of a stint that began behind is not an excursion (only the period rule applies
  until it first keeps up), and the follower's own time uses none of it: after a 2-minute commit, compaction, stop or a
  full disk, only the seconds the node then takes to catch up are charged. **Strikes:** a deposal counts against the
  deposed node only once its successor shows it was to blame: the successor keeps up (within 90 s, or a period with the
  gain) after serving chain stamped more than 90 s after the cursor block and before the deposal, chain that existed and
  the deposed node did not serve. If the successor fails too, or the deposed node leads again first, nobody is struck: a
  halted network serves no such chain. **Only nodes the resolvers picked are struck:** such a node is not resolved again
  for 10 minutes, doubling with each strike up to 6 hours (`resolver::strike`). A node the operator configured (an own
  node behind `[failover]`, a node of a named pair) is deposed by the rule like any other, but never held off the probes
  or its return: a wrong blame must not keep a trusted setup on the public nodes for hours. With it, a hostile public
  node that is resolved again each time its hold ends gets about 3 stints in its first hour (about 720 s above 120 s,
  20 %), 1 in the second (240 s), then one per hold up to 6 hours (about 1 %).
  **A network that stops making blocks** fails every authority the same way, so the nodes are handed over in turn,
  one period apart, until blocks come again: harmless, the cost of the handovers only (below, *A failing chain
  authority*). **Clock:** the rule assumes a host clock within 30 s of real time (NTP). The lag is taken from the wall
  clock, so a host suspend does not make later lags read low; the running time is the monotonic clock, and a suspend or
  a step of the wall clock shows as a gap between the two, which starts the period again. A clock slow by X
  under-reports the lag by X (an authority may hold the index X more behind; a cursor block stamped more than 162 s ahead
  of the local clock warns at the start and then hourly: `the host clock is slow`); one fast by more than 90 s makes
  every authority look behind: a handover every period and `ok` false.
  **Chain proofs off** (`[chain_proof] enabled = false`): the header time is then the node's word, taken only from a
  header that hashes to its block's hash (a cross-checking node vouches for the hashes), and a time not known counts as
  not keeping up; `/v1/health` `chain_proofs_off: true`, `kob_indexer_chain_proofs_off` 1, `chain proofs OFF` on the
  status line, and a warning at the start. Chain the cross-checking node reports past the authority's answer decides
  nothing and costs nobody anything (finding R4C1-M2). A node other than the authority that claims a window is larger than the
  size it was asked for loses that window: it goes to the next node (the authority last), and the node backs off; only the authority's own answer that is too large splits a window, so another
  node cannot shrink the windows of a catch-up the authority is judged by.
  **A window from another node whose KOB transactions differ from the authority's copy**: when the authority
  is a public node, its copy is only vouched for by ids, so the referee (or a third cross-checking node) decides before
  anyone is given up, as for the authority's own windows; with no third node, nobody is given up yet and the difference
  counts towards replacing the nodes. A named authority drops the other node at once.
  **Window answers** (finding R2C-M5) take at
  most 256 MiB each when the request names no smaller limit (the prefetch does): one chain block's acceptance data is far
  below that, and a larger honest window is split. **Not covered:** a single node (an own node with no `[[nodes]]` cross-checker, or the failover's fallback
  alone), and the time after `single_node_after_secs` (120 s) without any answer of a cross-checking node, when the
  authority goes on alone with the chain proofs only: there a lying authority that also mines one real block can still make
  a KOB spend read as another entry (an order leaves the book or stays as a phantom; no funds move). `/v1/health`
  `cross_checked: false` says when that is the case. An own node of one's own is the answer for a public read server.
* A node that cannot be reached or drops its connection gets one reconnect first (public nodes close connections now and
  then under load): the same node is tried once more with a 5 s connect timeout (`GRACE_CONNECT_TIMEOUT`). When it is the
  authority's, the other node is the authority from the next call on (no resolution, no wait) and the dropped node is
  retried as the cross-checking one. A node that drops again within 2 minutes of its last drop (`DROP_WINDOW`; its retry
  failing included) is given up at once, and a replacement on a host neither in use nor failed lately is resolved in the
  background; the same for the cross-checking node. A cross-checking node that cannot answer (it has 5 s for a single
  step near the tip and 30 s for a window, and its timeouts count against it as below) holds the authority's answers back:
  after `[cross_check] rotate_after_secs` (default 20) its entry gives its node up for another public node, at most three
  times in a row; after `single_node_after_secs` (default 120) without any answer the authority goes on alone with the
  chain proofs only (below), and `/v1/health` shows `cross_checked: false` with `cross_check_reason` (the status line
  says `NOT cross-checked`), `cross_check_alone: true`, a `cross-check:` entry in `node_alarms` and
  `kob_indexer_cross_check_alone` 1, and the seconds of it are counted (`cross_check_alone_secs_total`,
  `kob_indexer_cross_check_alone_seconds_total`: an authority that keeps making itself run alone shows there).
  The first answer of a cross-checking node ends it. With no node left (a network blip of a home link, a
  phone switching networks, a laptop waking up), both are resolved again with a backoff (2 s doubling to 60 s), never held back
  by the rate limit below: the pair is back within about a minute of the link. Every change is logged with the host names, and the status line
  shows both hosts, their state and how often each entry was replaced.
* **Both nodes are judged the same way** (`rpc::judge`; the health watch of `rpc::multi`): every 10 s each is asked
  `getServerInfo` (5 s timeout). A node on another network, without the UTXO index (the Executor reads its funds there),
  reporting not synced for 2 min, with 3 request timeouts within 10 min (it hangs), more than 300 DAA behind the other
  node at six checks in a row (a minute) **and confirmed by itself**, or contradicting the other node is given up at once
  like a failed one, whichever role it has. A DAA is each node's own claim, so a node that over-reports must not put its
  honest partner behind: the most advanced node's sink is taken at the first check of the streak and at the sixth, and the
  node behind is asked for it (`getBlock`) at each check after; once it knows both, each more than 300 DAA above its own DAA
  of that check, the lag counts: the other node's sink is a real block it placed in its own DAG, that far ahead of it (an
  honest lag: its sink is an ancestor of the other's). A sink it does not learn within 30 checks (5 min), or one not that far
  ahead, refutes the lead: nothing is held against the node behind (`a node's lead over the other node of the pair is not
  borne out`, a warning at most every 10 min). A node behind by the other node's answers only is not suspect (it may be
  promoted) until it has confirmed a lead. **A node that stopped advancing** (it may still report synced) is judged by the
  DAG and the local monotonic clock, never by a block's timestamp (a miner sets it): its sink has not changed for 2 min while
  the other node's changed within them (the chain makes about ten blocks a second), or for 10 min when no other node
  answers. Both standing still (the network stalls) is nothing, and a node seen for the first time (a new node, a
  replacement, one that answers again) counts as advancing only once its sink has been seen to change, so a fresh node
  next to a stall does not make the other look frozen. A frozen named node keeps its alarm while its sink stays where it
  was found frozen (the finding is asserted again at every check); it ends a minute after the sink moves again. **A lead the DAG does not back** counts against the node that
  claims it: when the most advanced node's virtual DAA score is more than 300 above its own sink's DAA score, as it reports
  that block and as the node behind (which places it in its own DAG) does, at two checks in a row, it is a contradiction. A
  lead over a sink nobody else ever learns only refutes itself (a residual: such a node is not cut for it, but the node
  behind is not suspect either). When it is the authority, the other node takes the role, unless that one is
  suspect itself (not synced, or behind at the last check): then the authority's entry resolves a node of its own. A
  resolution that fails is tried again with the backoff until the entry has a node. Resolutions are rate-limited: an entry
  resolves at most 3 times within 10 min, then once per 5 min, and all entries together 8 times (`public nodes were
  replaced too often lately`). Only resolutions that named a node count, and the chain authority's entry, any entry while no
  entry has a node, and the setup's *try again* are never held back: the limit stops a node replaced over and over from
  turning into queries on the public resolvers, not a recovery. `/v1/health` `nodes[].cut_reason` names the host
  given up and why (the status line: `replaced Nx, last: ...`; `kob_indexer_node_replaced_total`). An own node and its
  `--extra-node` peers are judged the same way but never replaced: a finding raises an alarm (logged as an error, `node_alarms`
  in `/v1/health`, `NODE ALARM:` on the status line, `kob_indexer_node_alarms`) until it ends (a lag or sync alarm after a
  minute of fine answers, so a node hovering at the bound does not flap), and a cross-checking peer with an alarm is left
  out of the pair meanwhile (one that contradicted the authority is dropped until a restart).
* A further `--extra-node resolver` adds a third public node (`resolver:3`) that fetches windows and takes submissions.
* Advanced: `KOB_RESOLVERS` (comma-separated resolver URLs, e.g. `https://resolver.example,http://127.0.0.1:8888`) replaces
  the built-in list, for an operator who runs a private resolver (rusty-kaspa's resolver service) over its own nodes; the
  API and the pair rules are the same.

**Own node** (`rpc_url = "ws://127.0.0.1:18110"` or any `ws://` / `wss://` URL; the choice of a serious operator and of a
public read server: faster, not shared, nobody between the operator and the chain). It is the one chain authority, with no
cross-check unless `[[nodes]]` add one (Part B 3, *Several nodes*), and a single point of failure unless the failover below
is on. A `[[nodes]]` entry with a fixed public URL is a further body node, checked against the primary and taking
submissions. It becomes the chain authority only when the primary's chain requests keep failing and its `may_lead` is on
(below).

**A slow or flaky body node** (`rpc::multi`, *A slow or flaky body node*). Windows are applied in chain order, so a
window held by a slow node holds up every window behind it: on 2026-11-13 two public TN10 `[[nodes]]` that reset
connections and timed out kept index-a's catch-up at 0.4 to 0.9x chain speed, while its own primary alone ran at 31 to
36x. Now a window on a node other than the authority that is still out after 3 times the median window time of the other
healthy nodes (the lower one of two), plus 2 s (10 s while no other node is measured), is asked of another node too, the
authority always qualifying, and the first answer is used; it is checked against the primary like any other. A window
the node lost this way, or failed on the wire (transport, timeout, an undecodable or oversized answer), is a strike; one
it delivers in time clears them. Three strikes in a row **bench the node for bodies**: no windows for 60 s, doubling at
each bench up to 15 minutes, logged at warn (`a slow or failing node is benched for transaction bodies`). A benched node
keeps its other roles: it takes submissions, and the second node of a resolver pair keeps vouching for the authority's
answers (a fixed-URL `[[nodes]]` entry has no such role). After the bench it gets windows again: its first window in time returns
it (logged at info, `a node serves windows of transaction bodies again`), a strike before that benches it again at once;
20 windows in time in a row start the next bench at 60 s again. The authority is never hedged or benched, and the
handover rules below are unchanged. Not configurable. `/v1/health` `nodes[]` shows `state` `benched`, `bench_secs`
(left), `benched` (times), `bench_reason` and `hedged` (windows another node delivered first); metrics
`kob_indexer_node_benched`, `kob_indexer_node_benched_total` and `kob_indexer_node_hedged_total`; the status line shows
the node as `benched`. So a slow public node can stay listed without slowing the catch-up below the healthy nodes' pace.

**A failing chain authority** (`indexer::follower`, `rpc::multi`; every role, the Executor's indexer included). A node can
answer its small calls (health, sink) while its chain requests (a VSPC batch, the chain hashes, its copy of a window from
another node) time out or lose the connection: on 2026-11-13 such a primary held index-a still for over 18 minutes, its
status `authority, ok`. When **a period of the progress rule ends without the gain** (above, *Whether the chain authority keeps up*), when **2
chain requests in a row fail on the wire and there was no answer for 3 minutes** (the local monotonic clock;
`AUTHORITY_FAILURES`, `AUTHORITY_STALL`, not configurable), or when **5 steps in a row over at least
a minute gave up on a claimed tip reorg** (a lane proof answered "not in the selected parent chain" every time;
`TIP_REORG_STALL_STEPS`, `TIP_REORG_STALL`; the state is `node_unavailable`), the authority is handed over:

* **Own node with `[[nodes]]`:** the first other node, in the order of the list, that may lead (`may_lead`, below), is not
  dropped, has no alarm, is not behind, has not contradicted the authority within 10 minutes and shows within 30 s that
  it is on the right network,
  synced, knows the cursor and has it on its selected chain becomes the chain authority. Since the stored chain is the
  cursor's own chain of selected parents, such a node agrees with everything the store holds; its answers from that
  cursor, until the cursor moves on, may still
  remove at most 100 chain blocks and must know the cursor, or they are refused and nothing is applied. The old primary
  raises a node alarm (`its chain requests keep failing`, in `node_alarms` and `nodes[].cut_reason`) and is cut off
  until its chain requests have answered again for a minute (probed with the health watch). It is then a secondary node:
  the authority does not move back, unless the new one fails the same way.
* **Public pair** (`rpc_url = "resolver"`): the authority's public node is given up, the other node of the pair is the
  authority at once, and a replacement is resolved on a host neither in use nor failed lately (the same node again only
  when the resolvers name no other).
* **Single node:** nothing to hand over. It keeps its node alarm and the follower retries with its backoff, as before;
  the progress rule drives the health only (`authority_pace` `failing`). With `[failover]` the public pair is checked and,
  when it can serve, becomes the chain source.

**How often the same node gets the role again.** A named node leads again only when the node that took over fails the
same way (its alarm ends after a minute of answers; it is never promoted while it has one). A public node given up
joins the hosts the next resolutions avoid (the last 8); one struck (its successor served chain it held back, above) is also kept out of every resolution for 10 minutes,
doubling with each strike up to 6 hours, and forgiven after a day without one (`resolver::strike`). Avoided is not
banned: when the resolvers name no other node, it is taken. The own node behind `[failover]` is never struck: it is probed back
after the probes (`return_after_probes` x `probe_secs`) whatever the blame. So a hostile public node holds the
index back at most one period (plus the tolerance), or its excursion budget, each time it gets the slot, and gets it
again only after 10 minutes, 20, 40 ... up to 6 hours.

**A network that stops making blocks** (every node equally stuck) fails each authority after one period. What a halt of
20 minutes does (the period begins 90 s after the last block; handovers then every 180 s, about 6):

* **Public pair:** about 6 authorities given up (`authority_replaced_total` +6), each replaced at once by the other node
  and its entry resolved again: at most about one resolution per handover (an entry resolves 3 times in 10 minutes,
  then once per 5 minutes; the authority's entry, never held back, resolves only when no other node is left, once per
  period at most). The avoided hosts stay at most 8 and soft. The index never lacks a node and never stops.
* **Named pair:** the two nodes swap the role every period (each swap a node alarm, logged; a node with an alarm not yet
  ended stays a secondary, and the authority then stays with its alarm).
* **Own node with `[failover]`:** the own node is deposed after the first period, the fallback serves, the own node is
  probed back after 3 healthy probes (90 s) and deposed again a period later: a switch every 4.5 minutes or so. No
  deposal is a strike (the fallback serves no chain the own node held back), so a halt soon after a start holds nothing off.
* **Single node:** no handover; `authority_pace` `failing` and `ok` false from 4.5 minutes in, `stale` 10 minutes later.

When blocks come again they are stamped with the time then, so whichever node serves is within the tolerance at its first
answer: the cursor is fresh within one period, and the own node is the chain source again within the probes.

Which nodes may take over is the operator's choice, per `[[nodes]]` entry: `may_lead = true` or `false`. The default is
the entry's `fetch`. A node that serves windows is a full peer the operator listed, and it may lead. A submit-only node
(`fetch = false`) is there to spread transactions, not to decide the chain, so it never leads unless `may_lead = true`.
The primary (`rpc_url`, or the entry with `role = "primary"`) may always lead again. A candidate is checked on its own
answers (network, sync, the cursor on its chain), so the setting is the operator's say in which nodes the store may
follow: set `may_lead = false` on a node listed only for its bandwidth, such as a fixed public node. Another node cannot
make the authority's chain requests fail: they are bounded by the authority's own blue scores, never by a number another
node reports. On `kobd --executor` a candidate must also have a UTXO index, as every node there must; this is checked
at the handover, not only at the next health check.

The handover is logged at warn (`another node is the chain authority now`, with both nodes), counted in
`authority_replaced_total` (`kob_indexer_authority_replaced_total`) and the new authority's `nodes[].promoted`, and the
status line names it (`<node> (authority, ok, took over 1x)`). The Executor's matcher still reads coins and fees from the
configured `rpc_url` node.

**Node failover** (`[failover]`, the Indexer only; `rpc::failover`). An Indexer on an own node can fall back to the public
pair when that node stops answering, and come back when it is healthy again:

```toml
rpc_url = "ws://127.0.0.1:18210"   # the configured node first
[failover]
fallback = "resolver"              # the public Kaspa nodes as a cross-checked pair; the only fallback
# after_failures = 5   after_secs = 60   probe_secs = 30   return_after_probes = 3   max_reorg_blocks = 100   max_behind_blue = 600
```

* The configured node is given up after `after_failures` failed calls in a row (transport, timeout, an undecodable answer,
  IBD) **and** `after_secs` without any answer, or when its chain requests keep failing while the cursor stalls and no
  configured node can take over (*A failing chain authority*, above). The public pair is checked first (the right network,
  synced, it knows the cursor); only then is it the chain source.
* On the pair, the configured node is probed every `probe_secs` (the right network, synced, it knows the cursor, its sink at
  most `max_behind_blue` behind the pair's) and taken back after `return_after_probes` healthy probes in a row.
* No divergent chain is taken silently. Right after a switch the new source's first answer from the cursor may remove at most
  `max_reorg_blocks` chain blocks (a reorg the old node had not seen); a deeper one, or a cursor the new source does not know
  (which would rewind the store), is refused: logged as an error, nothing applied, the indexer waits as it would without a
  failover. A refused return to the configured node goes back to the pair. After that the usual rules hold: a `removed`
  list that contradicts the stored chain stops the indexer (`gap`), and the pair indexes only what both its nodes report.
* `/v1/health` reports `node_source` (`active`: `primary` or `fallback`, `switches`, `last_switch_reason`, `settling`,
  `refused`, `last_refusal`), the metrics `kob_indexer_node_failover_active`, `..._switches_total` and `..._refused_total`,
  and the status line `node source: fallback (N switches)`. Every switch is logged at warn with its reason.
* It is refused (not ignored) with `rpc_url = "resolver"` or a `resolver` entry in `nodes` (the pair fails over within
  itself already), and by the Executor: its matcher reads the operator's coins, the fee estimate and the sync state from the
  configured node and its submissions and pending transactions are bound to the nodes it started with, so a switch of the
  chain source under it would mix two views mid-trade. An Executor that must survive the loss of its node runs on the public
  pair (`rpc_url = "resolver"`, the default), or on its own node with public `[[nodes]]` that also take its submissions (it
  still stops planning while its own node is down).

Public nodes are shared and slower than an own node (and their retention decides how far back a first start can index). A
bad node cannot steal funds: the executor signs only its own inputs and the covenants enforce every order; it could waste
work (a transaction it drops or delays) or hide orders. Exactly what the second node checks: before anything is indexed, the
chain blocks the authority reports (which blocks, in which order, removed ones included) and the ids of the transactions each
of them accepted must be the second node's too (`rpc::verify::agreement`), so leaving out a transaction, and with it an
order, is caught. (**Accepted**, mainnet included: no funds are at risk, since the
covenants and the signature rules hold whatever a node serves; a lying authority can only show phantom orders, which waste
ticks.) What it does not check: the bodies the authority serves under those ids (outputs, payload, the spent
outputs it attaches to inputs). They come at `High` verbosity, which lacks the fields a transaction id is hashed over
(version, lock time, subnetwork, gas), so they cannot be re-hashed against their ids without fetching every window at `Full`
verbosity, whose chain block headers alone are several times larger; only windows a non-authority node served are re-hashed
and compared field by field with the authority's copy. A lying authority could therefore index outputs or payloads that do
not exist under real ids: the read API would show orders that are not on chain and the matcher would plan on them. No funds
are at risk: every transaction is built over the UTXO entries the node reports, signed, and validated by consensus, which
refuses a spend of an output that is not what the transaction claims; the executor only loses races (`MissingInput`). A
node caught contradicting the other is replaced. The x402 facilitator (experimental, below) of the same process reads from
the authority and submits to every node that takes submissions, as the matcher does: the first node that takes a
transaction answers. **Run the facilitator on your own node only.** Its payment facts and finality (the payer's inputs, the
merchant output, acceptance) come from that one node, and the covenants do not protect a merchant: a public node, the
resolver's or the public pair, can invent a payment and the merchant delivers for nothing. `node: "resolver"` is
still accepted by the configuration; do not use it for x402.

v2.1.0 relays transactions up to the block limits. Relays running a later release with the
pre-Toccata standard mass cap refuse transactions above ~25 kB: pass `--max-tx-bytes 24000` there
(larger crossings are then split into more chained steps).

### The book

The matcher plans against an `OrderBookView` (validated orders with their custody and placement
record data). In the Executor it is the indexer's own store
(`indexer::book::StoreBook`, Part A); standalone it
reads a JSON snapshot (`--book-file`, the `MemoryBook` format of
`kobd::matcher::book`), re-read whenever the file changes. An indexer writes it with `kobd db export-book
--out FILE` (read-only next to the running writer; the file is replaced atomically): run it periodically, and keep
`--max-book-lag-daa` (default 300) so that a snapshot no longer refreshed plans nothing (`kob_matcher_book_stale`). The
snapshot must contain only orders the indexer validated (§1.1, §1.2) and must report strays per order (an old snapshot's
`receipts` key is ignored). Its `keeperOnly` array holds the live orders the indexer proves but does not list
(a token outside the allowlist, an order value below the listing minimum, an exit of an unlisted entry, ...): the matcher
never sees them, the keepers kill, refund and close them exactly as they do in the Executor. An indexer's snapshot
(`indexer::book::snapshot`, what `kobd db export-book` writes) carries them; a file without the key has none, and its
keepers then serve the listed orders only. `--offline` prints one JSON line per planned transaction: its fills (each with
`evidence`, the leg index of a triggered fill's evidence, else null) and `updates` (`order`, `update` `arm` / `trail`,
`steps`, `evidence`, `take`).

### Running

```
# Plan once against a snapshot, no node, no key needed (ephemeral key, synthetic funding):
kobd match --book-file book.json --offline

# Live, but build and validate only:
KOB_OPERATOR_KEY_FILE=/etc/kob/operator.key kobd match --book-file book.json \
  --network testnet-10 --rpc-url ws://127.0.0.1:18210 --dry-run

# Indexer, matcher and keepers in one process, one store (Part A; fast start on an empty data directory, A.1.1):
KOB_OPERATOR_KEY_FILE=/etc/kob/operator.key kobd --executor --network testnet-10 --data-dir /var/lib/kob-index \
  --tokens /etc/kob/tokens.json --metrics-file /var/lib/node_exporter/kob.prom

# Matcher and keepers in one process, book from a snapshot file:
kobd match --network testnet-10 --book-file book.json --keep --metrics-file /var/lib/node_exporter/kob.prom

# Keepers alone (a separate host / key is fine):
kobd keep --network testnet-10 --book-file book.json --metrics-file /var/lib/node_exporter/kob-keeper.prom
```

| Flag | Default | Meaning |
|---|---|---|
| `--network` | none (reference build) | network id the node must report (`mainnet`, `testnet-10`; also `$KOB_NETWORK`). Required on the reference build; a deployment build (`--features deploy-mainnet` or `deploy-tn10`) implies its own network and refuses another. Never an implicit testnet-10; not needed with `--offline` |
| `--rpc-url` | the network's local node | the node's JSON wRPC endpoint (also `$KOB_NODE_WRPC`); default `ws://127.0.0.1:18110` on mainnet, `ws://127.0.0.1:18210` on testnet-10 (rusty-kaspa's default JSON wRPC ports) |
| `--tick-ms` | 1000 | tick period |
| `--fee-rate` | 100 | the lowest fee rate, sompi per gram (see Fee policy) |
| `--max-book-lag-daa` | 300 | plan nothing while the snapshot (`--book-file`) is this many DAA behind the node (`kob_matcher_book_stale`); 0: never wait |
| `--no-fee-estimate` | off | always pay `--fee-rate` (no `getFeeEstimate`) |
| `--fee-max-rate`, `--fee-max-tx-kas` | 10000, 1 | the highest rate the estimate may set; the most one transaction pays (0: no cap), never below `--fee-rate` |
| `--fee-refresh-ms`, `--fee-max-age-ms` | 10000, 60000 | how often the estimate is read; how long the last one is used while the node answers none |
| `--min-profit` | 1 | sompi per batch after fee |
| `--max-tx-bytes` | 0 | optional cap on the size of a transaction; 0: the physical limit (250 000 bytes of transient mass, the block mass limits of the built transaction). A KaspaCom-template token (25.5 KB program per token input) sweeps its 8 token slots in one transaction; with a 90 000 cap, 3 asks |
| `--no-chain` | off | do not chain onto unaccepted parents |
| `--no-arm` | off | do not arm or ratchet stops with updates (stops the batch fills next to their evidence still trigger) |
| `--tick-budget-ms`, `--max-candidates-per-group` | 20000, 0 | wall-clock budget of a matcher tick; optional cap on the candidates per (book, class, side), 0: all |
| `--no-weighted-select` | off (the selection is on) | plan deterministically, as the reference planner and keepers: every executor with the same view builds the same transactions ("Competing executors") |
| `--select-alpha` | 1 | weight exponent: a work unit (a due keeper job) is drawn with probability proportional to its profit (tip) per byte to this power; 0: uniform; Kaspa's template selection uses 3 |
| `--select-max-defer-daa` | 30 | the starvation bound: a unit holding an order crossable for this many DAA (a keeper job due for this many) is taken by every executor |
| `--select-min-share` | 0.1 | the lowest share of the optional work per tick the races may push the executor to (room for `1 / share` executors) |
| `--select-seed` | OS randomness | seed of the selection's random source (a reproducible run) |
| `--keep` (match) | off | run the keepers too |
| `--dust-sell` (match) | off | no effect in `kobd match` (it warns): maintenance runs only under `kobd --executor` (C, "Maintenance") |
| `--state-dir` | none | the folder of what must survive a restart, one per process (also `$KOB_STATE_DIR`; created if missing; covered by the start check): the in-flight journal, the keepers' subsidy window, the inventory policy's use (`inventory-use.json`) and the start count (Restarts). Without it they are in memory only: the keepers pay no subsidy and the inventory policy keeps no surplus |
| `--no-refund` (keep) | off | disable refunds, kills and closes |
| `--keeper-subsidy-max-kas` (keep, match) | 0.05 | the most KAS of the operator's funding added to the fee of one kill or refund whose tip pays the floor but not its urgency's rate (0: off; see Fee policy) |
| `--keeper-subsidy-budget-kas`, `--keeper-subsidy-window-daa`, `--keeper-subsidy-max-jobs` (keep, match) | 1, 864000, 8 | the most KAS of subsidy all kills and refunds together (replacements included) take within any rolling window of this many DAA, and the most subsidised jobs per tick; past either, jobs go at the rate their tip pays (0: no subsidy; see Fee policy, Subsidy budget) |
| `--keeper-replace-after-daa`, `--keeper-max-replacements` (keep, match) | 100, 3 | replace a kill or refund of this process still unaccepted after this many DAA at a higher rate, at most this many times (0: never; see Fee policy, Replacement) |
| `--sweep-own-strays` (keep) | off | sweep the strays of the operator's own orders IN PLACE (`SweepOrder`, a `SWEEP` record: the order continues unchanged; own-token, token-B and foreign strays, per token within its program's inputs) |
| `--return-foreign-strays` (keep) | off | carry proven FOREIGN strays (tokens other than the order's own) back to the maker inside the refund, kill or close that ends an order (permissionless: no refund path reads another token; after the order ends nothing could move them). A job that would not pay with them is built without them |
| `--pause-file` | none | kill switch: nothing is built or submitted while the file exists (or cannot be checked); keep it on persistent storage |
| `--dry-run`, `--offline` | off | no submission / no node |

A systemd unit for the keyed role:

```
[Service]
ExecStart=/usr/local/bin/kobd match --network testnet-10 --book-file /var/lib/kob/book.json --keep \
  --rpc-url ws://127.0.0.1:18210 --pause-file /var/lib/kob/pause --state-dir /var/lib/kob-keyed \
  --metrics-file /var/lib/node_exporter/kob.prom
LoadCredential=kob-operator-key:/etc/kob/operator.key
DynamicUser=yes
NoNewPrivileges=yes
ProtectSystem=strict
StateDirectory=kob-keyed
ReadWritePaths=/var/lib/node_exporter
Restart=always
```

Pausing: `touch /var/lib/kob/pause` (acceptance tracking continues; delete the file to resume). The file must be on
persistent storage (not `/run`, which a reboot empties) in a directory the unit can look into: a pause file whose state
cannot be read counts as present (paused, with a warning).

### Monitoring

`--metrics-file` writes a Prometheus textfile-collector file every tick:

| Metric | Alert when |
|---|---|
| `kob_matcher_last_step_seconds` | older than 60 s (process stuck or node unreachable) |
| `kob_matcher_node_synced` | 0 for more than 5 min |
| `kob_matcher_paused` | 1 unexpectedly |
| `kob_operator_low_funds`, `kob_matcher_funding_total_sompi` | 1 / below N days of fees |
| `kob_matcher_rejected_total` | increasing (a stale plan or a bug: investigate the logs) |
| `kob_matcher_conflicts_total` | a sharp rise (a faster competitor; consider the fee rate) |
| `kob_select_share_match`, `kob_select_share_keep` | the share of the optional work the matcher (the keepers) takes per tick: 1 alone, about `1 / n` against `n − 1` competitors. Only races on optional work move it. At `--select-min-share` for long: races on optional work keep being lost, to more competitors than the floor makes room for, to one that takes all the optional work, or to makers who cancel or requote the same orders. It does not show races on mandatory work: those count in `kob_matcher_conflicts_total` only, so a share of 1 with rising conflicts means the races are on mandatory work |
| `kob_select_taken_total`, `kob_select_deferred_total`, `kob_select_overdue_total`, `kob_select_units_total`, `kob_select_sampled_ticks_total` | the matcher's selection: units drawn, left for later, taken by every executor at the starvation bound, judged; ticks that sampled. A rising `overdue` share: the executors leave too much (lower `--select-max-defer-daa`) |
| `kob_select_keeper_taken_total`, `kob_select_keeper_deferred_total`, `kob_select_keeper_overdue_total` | the same for the keepers' due jobs |
| `kob_select_ceded_total` | orders this executor left for later that another transaction took first: races not run (the proxy of the collisions avoided) |
| `kob_select_lost_steps_match_total`, `kob_select_lost_steps_keep_total`, `kob_select_enabled` | steps in which a transaction of optional work (a sampled keeper job) lost a race, the only losses that lower the share; 1 while the selection is on |
| `kob_matcher_pending_txs`, `kob_matcher_oldest_pending_seconds` | the transactions waiting for acceptance and how long the oldest has waited: above 0 for minutes / above 300 s (a node holds it, nothing mines it: a low fee rate under pressure, or a node that does not relay). It stays counted until a block accepts it or the node refuses it (*Pending transactions* below) |
| `kob_matcher_dropped_total` | rising: transactions the node refused when they were checked again, or races lost; the log names each (`refused when checked again`) |
| `kob_matcher_resend_dropped_total` | rising: pending transactions not sent again because they would no longer be valid (a day order's deadline, an order's expiry, a maintenance sale's stale price, a journal entry too old to send blindly; *Pending transactions* below); the log names each (`is not sent again`) |
| `kob_matcher_held_coins`, `kob_matcher_held_coins_total` | above 0: a funding coin is spent by a mempool transaction this process does not track (a second process on the key, a withdraw, a wallet); it is out of the funding for 5 min or until a block takes its spender |
| `kob_matcher_last_submit_seconds` | older than you expect on a busy book (0: nothing since the start) |
| `kob_matcher_tick_errors_total`, `kob_matcher_last_tick_ok` | rising / 0: steps fail (the node unreachable, the network wrong); a failed step writes the metrics too |
| `kob_clock_skew_seconds`, `kob_clock_skew_alarm` | the alarm 1: the local clock is more than 30 s off the chain's; day orders that close to their deadline are not filled meanwhile. The check judges from the first samples after a start (three samples 5 s apart, then one a minute; until three exist only a skew beyond 60 s counts). The error names the likely cause: the local clock behind or ahead (set it: NTP), or every node's newest block behind the local clock while the chain stands still (the nodes are behind the network: check them, not the clock) |
| `kob_executor_restarts_total`, `kob_matcher_journal_entries` | restarts rising (a crash loop: see the log of each start); the transactions a restart would resend |
| `kob_build_info` | its labels (`version`, `commit`, `payload_version`, `template_generation`) differ from the release you meant to run (`docs/ops/release.md`, 7) |
| `kob_newer_release_seen` | 1: a newer KOB release is in use on chain (`newer_release_seen` of `/v1/health` names it, `docs/ops/release.md`, 7a); informational, update when convenient |
| `kob_matcher_finalized_total`, `kob_matcher_finalized_profit_sompi` | income tracking |
| `kob_matcher_skipped_books` | persistent (unsupported programs, unprofitable books) |
| `kob_fee_estimated`, `kob_fee_rate_high` / `_normal` / `_low`, `kob_fee_estimate_failures_total` | 0 for minutes on a node that should answer (the floor is paid: slow acceptance under load); a rate at `--fee-max-rate` for long (the network is busier than the cap allows) |
| `kob_matcher_book_stale`, `kob_matcher_book_lag_daa` | 1 for minutes (the book lags the node: a catching-up, stalled or `gap` indexer, or a stale snapshot file; nothing is planned meanwhile) |
| `kob_matcher_budget_slack_retries_total` | above 0 (a transaction shape the compute-budget table misses: report it; the build was retried with more budget) |

The same series, and the indexer's, are served by `GET /v1/metrics` (the Executor's after the indexer's), and `/v1/health`
carries an `executor` object: `funds_sompi`, `spendable_sompi`, `low_funds`, `paused`, `dry_run`, `pending`,
`oldest_pending_seconds`, `submitted_total`, `finalized_total`, `dropped_total`, `rejected_total`, `held_coins`,
`last_submit_unix`, `last_step_unix`, `last_tick_error`, `clock_skew_seconds`, `clock_alarm`, `restarts`,
`journal_entries`. Both are visible to whoever can reach the API (loopback by default). The balance is left out
(`funds_sompi` and `spendable_sompi` absent, `funds_hidden: true`; no `kob_matcher_funding_sompi` and
`kob_matcher_funding_total_sompi` on `/v1/metrics`; the status line, `kobd address-balance` and the metrics file keep them)
unless `[api] executor_funds = true`, whatever the API listens on: a loopback listener is often the public's through a reverse
proxy or a tunnel on the same host. This unlinks the host from the amount, not the operator's address from its balance, which
the chain shows to anyone who finds the address (its fills name it)
(`[api] metrics = false` removes `/v1/metrics`).

**Pending transactions.** A transaction no chain block accepted within `pending_timeout` (600 DAA, a minute) is resent
(idempotent), and again every minute, and the node's answer settles it: "already in the mempool" (or taken again after an
eviction, logged `sent again`): it stays pending and its inputs stay reserved; "already accepted by the consensus" (a block
this process did not follow, before a restart): done, counted as final; refused (its inputs went elsewhere): dropped
(`kob_matcher_dropped_total`, a warning) and its orders back off. Not while paused or in a dry run. A node keeps the
transactions submitted to it until they are mined or evicted, so forgetting one earlier would free its funding coin for the
next batch, which the node then refuses as a mempool double spend, batch after batch. A mempool double spend that names one of
the operator's own funding coins (a transaction this process does not track spends it) backs off no order: the coin is held out
of the funding (`kob_matcher_held_coins`) and the batch is planned again at once over the others.

A resend is checked first, since the planning gates saw the transaction when it was planned, not now. A transaction that fills
a day order whose deadline (UTC) is reached or within the clock margin (the 30 s bound plus the skew measured), that fills an
order past its soft expiry, a maintenance sale older than 5 min (its price was the book's of its tick; a later sale is planned
anew), or a submission without a verdict older than 10 min (`max_resend_age`, 6000 DAA: a journal entry from before a long
downtime) is **not sent again**: it is retired (`a pending transaction is not sent again (it would no longer be valid)`,
`kob_matcher_resend_dropped_total`). A mempool that still holds it keeps it (nothing replaces it), so its inputs stay reserved
for 5 min (`hold_daa`) and its acceptance is followed; then, once the store has caught up, it is forgotten (`a transaction no
longer sent was not mined`) and its inputs are free again. Earlier, when every node it was sent to says twice in a row, about
10 s apart, that its mempool does not hold it (`getMempoolEntry`: `Transaction <id> not found`), it is forgotten at once (`a
transaction no longer sent is in no node's mempool`); any other answer, or a node that cannot answer, keeps the hold.

**Restarts.** The tracked transactions are kept in `<data_dir>/executor-inflight.jsonl` (one JSON line per change, written
before each submit, compacted at every start and as it grows; no fsync: a killed process loses nothing, a power loss may lose
the last lines). A start tracks them again as submissions without a verdict (`in-flight journal: transactions of the last run
are tracked again`): their inputs are reserved from the first step, the first step resends them (checked as above) and the
node settles each as above, and a kill or refund among them can still be replaced at a higher fee. One the node refuses for a
missing input (its inputs are spent: mined while the executor was down, or a race lost) is not counted as dropped at once: it
waits for the store to catch up, which shows it accepted (it counts as final, with its profit) or not (then it counts as
dropped). A journal that cannot be read fails the start (fix its permissions, or move it away once nothing of this executor is
pending); one whose compaction fails at the start is appended to as it is; one that cannot be written still reserves what it
held (an error says that this run's submissions are not kept). A dry run neither reads nor writes it. Deleting the data
directory deletes it: first wait for `kob_matcher_pending_txs` 0 (the status line's `0 pending`), then stop the executor, or
let the hold above deal with a coin a forgotten transaction spends. `<data_dir>/executor-starts` counts the starts
(`kob_executor_restarts_total`). The standalone `kobd match` and `kobd keep` keep these files, and the keepers' subsidy window,
in their `--state-dir` folder (one per process). Without `--state-dir` they keep them in memory only: a restart forgets what the
last run left in the mempool (the node then refuses a coin planned again), and the keepers pay no subsidy, since each start
would bring a fresh budget. What a restart costs in trading on a busy chain behind a remote node: A.1, *A restart on a busy
chain behind a remote node*.

**Exit for the supervisor.** `kobd --executor` ends with exit status 1 (`exiting so that a supervisor restarts the
executor`) when its indexer stays stopped (`stopped`: its record log could not be written) or cannot write its database
(`storage_error`) for 3 minutes, or at once when its read API stops serving; a read API that cannot take its port fails the
start. Run it under a supervisor that restarts it (A.3; on Windows the archive's `kobd-supervise.cmd`, quickstart 6).
`kobd --indexer` ends with exit status 1 when its follower task ends on its own (a panic), so that it is restarted. When
the follower ends again with the same reason at the same cursor right after a restart (`<data_dir>/follower-died.txt`
notes the last one; a clean stop removes it), a restart would only repeat it: the process then stays up, its read API
serving with `/v1/health` state `stopped` and the reason, until you stop it. A
store halted at a **gap** does not end the process: the follower moves a pruned gap on its own, and a gap it gave up on
(moved 10 times in one run, or a store the node contradicts) needs you (7.4); a restart would only move the store again and
reset that bound, every few minutes. The process stays up and says so (`kob_indexer_halted` 1, the status line, and the
error `indexer still halted, nothing is indexed or traded` again every 10 minutes). A public chain authority whose answer
contradicts the store (its removed chain blocks do not begin at the cursor) is given up for another instead, and the
follower asks that one; a node of your own halts the store there. When the next public authority, on another host,
contradicts the store at the same cursor too (or three authorities did), the two agree with each other against the store:
the cause is the store (a corrupted cursor or a kobd bug), not the nodes, and the store halts there (`gap`, the reason
says `the store is at fault`; 7.4) instead of giving up public node after public node. Each authority given up for a
finding is counted (`kob_indexer_authority_replaced_total`, `authority_replaced_total` in `/v1/health`).

Logs (`RUST_LOG=info`, default) report every submission, conflict, rejection, acceptance, final
transaction and reorg rollback with its transaction id. A batch that triggers or arms stops logs `the batch triggers or
arms stops` with the number of triggered fills and updates.

### Families

KCC-20 books (reference 3/3, 4/5, 8/8, 16/16, P2) are matched with the `kob-protocol` builders.
KRON books (4 token inputs / 5 outputs per transaction, outputs of 1 to 1e9 units) are planned with the same
planner under their own limits and lowered with the KRON builders through `KronAdapter`
(`kobd::matcher::family`). What differs is inside the builders: key-owned KRON tokens (the operator's
own, taker deliveries) are authorised by **address presence** (a P2PK input of the key in the same
transaction, which the operator's funding input provides), every KRON token input carries the next-state
columns of the whole group. The global batch may fill KCC-20 and KRON books, and trigger or arm stops of either, in one
transaction.

The compute budgets of a transaction come from the committed table (`kob_protocol::budget`). An order
covenant's script-unit cost depends on the batch around it (every other custody input in the transaction adds
about 120 units), so the table is generated over every builder shape inside the largest batches the builders
accept, and it is exact: at each role's worst shape one unit less is rejected by the engine
(`kob-protocol/tests/budget_table.rs`). The pair kinds are measured on every program pair and branch (routes of both
sides, netting 1 x 1 and 2 x 2, conditional fills and updates in both evidence modes, if-done fills and re-arms; the pair
shapes of `pair_branch_shapes`), within the builder's limits, which are the planner's (the programs' slots, `MAX_TOK_IN`). The engine validation before submission
remains: should a shape the generator does not produce still come out short (`ExceededCommittedScriptUnits`), the matcher
measures the transaction's inputs in the engine and retries once with the budgets they need (an input's units do not depend
on the budgets around it; `matcher::lower::measured_floors`), the keepers once with one unit of slack; both log a warning and
count it (`budget_slack_retries`, the gauge `kob_matcher_budget_slack_retries_total`: alert on any value above 0); every test
asserts the count stays 0.

### Testing

```
cargo test -p kobd                                   # scenarios (triggers and updates in batches), keepers, loop, fuzz (60 books)
cargo test -p kobd --test executor_e2e            # matcher + keepers on the indexed book, stops armed / triggered in batches, acceptance, reorgs
cargo test -p kobd --test flow_kron               # the KRON family through the indexer (every kind, merges, strays, reorgs)
cargo test -p kobd --test flow_pair               # pair orders end to end through the indexer: custodies, fills, exits, merges, price rule
cargo test -p kobd --test matcher_pair            # pair orders in the batch: routes of both sides, netting 1x1 / 2x2 / 3x1 + route, surplus, FOK / IOC, evidence modes, if-done cycles, random books
cargo test -p kobd --test matcher_pair_route      # pair routes: slot limits (3/3, 8/8, KRON), FOK / IOC, exact amounts received, price priority, auctions
cargo test -p kobd --test matcher_batch           # the global batch: several books + a route + an IOC in one transaction, determinism, splitting, mixed fuzz
cargo test -p kobd --test matcher_batch -- --ignored --nocapture   # 10 000 orders per side, timed
KOB_FUZZ_ITERS=5000 cargo test -p kobd --test matcher_fuzz -- --nocapture
KOB_TN10_WRPC=ws://HOST:18210 cargo test -p kobd --test tn10_node -- --ignored --nocapture
```

Every transaction the tests build is signed and validated in the v2.1.0 engine; the fuzzer asserts
that no plan violates a covenant rule, fills a FOK partially, spends a stray or an order twice,
exceeds 8 token inputs, or breaks the repeat merge rules; every triggered fill and update of every scenario is checked
against the library's own evidence rules (`kob_protocol::build::touch_of`, `Touch::check`; `matcher_common::check_triggers`).
`matcher_scenarios` covers a stop filled next to its evidence and one armed by an update (then auctioned the next tick),
no trigger from a too young, decaying, too small, wrong-side or conditional fill, a thin crossing kept for its updates, a
trailing ratchet, stop entries and a two-family batch; `matcher_pair` pair stops armed (and filled) next to their evidence in both modes. `executor_e2e` runs the same
engine-validated planning against a book indexed from synthetic chain data (Part A, A.5). Every scenario of the matcher and keeper
suites also runs a **KRON twin** of its book (`matcher_common::to_kron`), and the follower property test runs its
random traffic in both families.

## Accepted risks

The executor's product-readiness audit (rounds 1 to 4, closed 2026-11-12) left these Low findings open on purpose. Each was
accepted with the reason given; the rest of its Lows were fixed. The authority's transaction bodies are not all
cross-checked (Part C, *Node*): the bodies that can matter to KOB are compared with the cross-checking node whenever one
vouches (finding C-H1), and the rest is the single-node case Part C names.

| Id | Risk | Why it is accepted |
|---|---|---|
| R4-L-2 | A lying public authority that fabricates its sink, or also lies in `getBlock`, is never held to account: the runner plans nothing while it stays the authority. | DoS only, no loss; it cannot be decided with two nodes; a restart re-rolls the pair. The same class as the single-node case of Part C. |
| R3-L-5 | The data-directory check compares paths lexically only. | It covers the shipped layouts and the documented mistake, with no false positives. |
| R2-L-3 | Request timeouts on a slow link count as strikes against a public node. | A replacement, not a loss (accepted for TN10); revisit with mainnet catch-up measurements. |
| R2-L-6 | A matcher batch gets no fee bump while it waits. | The batch is retired by the resend gates, and its orders return to the book. |
| R2-L-8 | The release has no out-of-band signature. | Attestation pinned, no out-of-band signature (no paid code signing, by decision). |
| R2-L-9 | Persistent per-method errors of a node are not judged. | The node keeps failing the step; timeouts and sync are judged. |
| R2-L-10 | Key file paths in OneDrive or Dropbox folders. | Covered in the docs only. |
| L-4 | Maintenance merges are not gated. | Accepted on mainnet (the pinned program allowlist); the TN10 cost is unverified. |
| L-5 | The plan is computed again every tick. | Bounded latency, not cost. |
| L-6 | `--max-tx-bytes` defaults to 0. | The half-search recovers. |
| L-8 | `kobd withdraw` reads the coins from one public node, not a cross-checked pair. | A forged UTXO only invalidates the signature. |
| L-15 | The token-logo reports (`[logo_reports]`). | Off by default. |

## Fixed findings of the product-readiness audit

These are the fixed findings of the same audit. A comment in the code may cite one as `(audit finding M-2)`. Each row
gives the fix commit and where the rule lives now.

| Id | Fix | Commit | Code |
|---|---|---|---|
| M-2 | A pending transaction is never forgotten while a mempool holds it; a mempool double spend of the operator's own funding coin holds that coin instead of backing off orders. | `ad643b6f7` | `matcher/submit.rs` |
| M-3 | The in-flight journal: a restart does not forget what the node's mempool holds. | `ad643b6f7` | `matcher/journal.rs` |
| M-4 | A halted indexer, or a read API that stopped, ends `kobd --executor` so that its supervisor restarts it. | `b1ee61e98` | `matcher/run.rs` (`Runner::run`) |
| M-11 | On Windows a key file that another account, a named one included, may read is refused by default. | `6f2c518f8` | `matcher/wallet.rs` |
| M-14 | The clock check takes the node tip nearest the local clock and judges the median of its samples; while the clock is off, day orders near their deadline are kept out of every plan. | `e950ac8a2` | `matcher/run.rs` (`check_clock`) |
| L-2 | The default keeper subsidy window is 864,000 DAA (24 hours). | `83ecd85c3` | `keepers/mod.rs` |
| L-5 | Backoffs that ran out long ago are forgotten. | `ad643b6f7` | `matcher/submit.rs` |
| L-11 | A primary node's refusal does not drop a transaction that another node already holds. | `ad643b6f7` | `matcher/node.rs` |
| R2-M-2 | A resend is checked first against the day-order deadline and the soft expiry of its orders. | `64414f4ed` | `matcher/submit.rs` (`Tracker::stale`) |
| R2-L-1 | A journal that cannot be rewritten at the start is appended to. | `64414f4ed` | `matcher/journal.rs` |
| R2-L-2 | A restored journal entry refused for a missing input waits for the store before it counts as dropped. | `64414f4ed` | `matcher/submit.rs` |
| R3-L-4 | A retired transaction that no node's mempool holds, twice in a row, frees its inputs before its hold ends. | `7b903793b` | `matcher/submit.rs`, `matcher/run.rs` |
| R4-L-5 | The clock check judges from the first samples after a start and names the nodes when every one is behind. | `8c4799247` | `matcher/run.rs` |
| M-5 | The health and the metrics carry the data directory's free bytes and the database's size (measured once a minute); a full disk, an I/O error or a corrupt file is the state `storage_error`, not "node unavailable". | `b1ee61e98` | `disk.rs`, `indexer/status.rs` |
| M-10 | A key file inside the data directory is refused; a pause file there is refused when the directory is gone and warned about while it exists. | `012884030` | `executor.rs` (`refuse_files_in_data_dir`) |
| M-13, M-16 | `/v1/health` and `/v1/metrics` name the build, its template generation and, under `kobd --executor`, the Executor's funds, submissions and series. | `ad643b6f7`, `b1ee61e98` | `matcher/run.rs`, `indexer/status.rs`, `api/tests.rs` |
| L-12 | A host whose first address does not answer (an IPv6 one on an IPv4-only link) is reached on the next address; the whole GET ends within 5 s and one resolution within 60 s. | `67cfaaa2f` | `rpc/tls.rs` (`connect_any`), `rpc/resolver.rs` |
| L-16 | `kobd health` asks the read API and is healthy only on 200 with `"ok": true`; the Docker image uses it as its HEALTHCHECK. | `71a5d6eac` | `cli.rs` |
| R3-L-2 | A halted follower says "indexer still halted" every 10 minutes; a public chain authority whose answer contradicts the store is given up for another. | `d1a2536b8` | `indexer/follower.rs`, `rpc/multi.rs` |
| R3-M-1 | Only a resolution that named a node counts against the rate limit, so a network blip heals within the backoff; an empty authority or pair is never held back. | `92d3f2bf6` | `rpc/resolver.rs` |
| R4-L-1 | When a second authority on another host contradicts the store at the same cursor, the store halts there as a gap whose reason says the store is at fault. | `15a421bc3` | `rpc/multi.rs` |
| R4-L-3, R4-L-4 | A named node found frozen keeps its alarm while its sink stays where it was found; only a node whose sink was seen to change counts as advancing. | `471ba7c12` | `rpc/multi.rs` |
| R4-L-7 | A closed console pipe never takes the process down: the console is dropped at its first failed write, with one warning in the log file; the start banner and the exit error never panic. | `8415c0efb`, `8e700577c` | `logging.rs` |

Paths are under `crates/kobd/src`. The keeper rule that a job which loses money only through its funding input or the foreign
strays it returns is rebuilt without them predates the public history.
