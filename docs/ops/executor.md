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
| `kobd db <tool>` | the database tools of a data directory (`info`, `migrate`, `replay`, `export-orders`, `export-book`, `import-orders`, `rebase`); `kobd db info [--json]` is read-only and offline and works next to a running executor | none | the data directory |
| `kobd logo-reports` | the token-logo reports of a data directory (`list`, `restore`, `hide`, `export`, `import`) | none | the data directory |
| `match`, `keep` | matcher, keepers | operator hot key | a book snapshot file (`--book-file`) |
| `x402` | x402 facilitator (verify, settle) | none | no book; finality from the node's UTXO set |
| `setup` | the interactive first run: writes `kobd.toml` next to the binary, then starts it | makes or names the hot key | - |

`kobd --executor --x402-config <file>` adds the x402 facilitator to the one process (A.6).

The guide has three parts: **A** runs everything in one process (`kobd --executor`); **B** is the indexer
(node, resources, storage, API, runbook); **C** is the Executor's matcher and keepers (economics, keys,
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
  order of a supported program is listed by the API (B 4, *Token allowlist*; the web app's market list keeps the tokens with no ticker and no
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
  tick on the TN10 soak before it was bounded by the live set, section B 5.5). What is listed is what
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
instead of ignoring them; an index-only host that must follow at once sets `start = "sink"`, see *Fresh database* in Part B 4, and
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
`--start`, `--fast-start`, `--lean`, `--listen`, `--no-api`, `--usd-price`, `--no-record-log`, `--reorg-window-hours`; B 4) and the
matcher and keeper options (C, "Running"):

| Flag | Default | Meaning |
|---|---|---|
| `--key-file` | `$KOB_OPERATOR_KEY_FILE` | operator key file (C, "Keys and funds") |
| `--status-secs` | 10 | log a one-line status (indexer lag, sent / final / pending, profit, funds, warnings) this often; 0 = never (also on `--indexer`) |
| `--log-file`, `--log-max-mb`, `--log-files` | none (console only), 10, 5 | every command: also write the log to this file (`log_file`, `log_max_mb`, `log_files` of the configuration; `$KOB_LOG_FILE`), rotated by size to `<file>.1`, `.2`, ... keeping that many; the file is a copy: the console keeps showing the log too (a terminal, a pipe, the journal, `docker logs`), and ANSI colour codes only on a terminal (never in the file, never with `NO_COLOR`). The start banner prints `Log file: <absolute path> (a new file at N MB, K old ones kept)`. Quick start, *Logs* |
| `--no-match`, `--no-keep` | off | switch a role off (not both: that is `kobd --indexer`) |
| `--max-book-lag-daa` | `max_lag_secs` x 10 (300) | plan nothing while the book is this far behind the node; 0 = never wait |
| `--tick-ms`, `--fee-rate`, `--dry-run`, `--pause-file`, `--metrics-file`, `--low-funds-kas` | as C | |
| `--no-fee-estimate`, `--fee-max-rate`, `--fee-max-tx-kas`, `--fee-refresh-ms`, `--fee-max-age-ms` | off, 1000, 1, 10000, 60000 | the fee policy (C, "Fee policy"): each transaction pays its urgency's bucket of the node's fee estimate within these bounds, the x402 facilitator's intent executions and expiries included |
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
  in the config's `[api]`, B 4), fund the key with
  a few days of fees only, and keep `--pause-file` at hand.
* **Public API and key apart:** `kobd --indexer` on the public host (no key); on a private host a second
  `kobd --executor --no-api` with its own data directory (its own follower and store). `match --keep
  --book-file` also works with a snapshot exported by an indexer, but that mode has no acceptance
  feed: it follows acceptance itself with a second VSPC follower (C, "Node").
* The node: B 2 (`--utxoindex` for the operator's funding lookup and the recovery tools,
  `--retention-period-days=7`, loopback RPC, never `--unsaferpc`). The process holds two loopback
  wRPC connections to it: the follower's and the matcher's (submission, funding).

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

Both sets apply: `/v1/health` and its alarms (B 6), and the textfile metrics (C, "Monitoring").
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

**x402 is experimental.** x402 (the `kob-x402` crate, the facilitator in `kobd`, the client SDK `packages/kob-x402` and `docs/spec/x402-*.md`) is outside the mainnet launch review of 2026-11-23 and has no payment UI in the web app (it only has a read-only watch of an invoice's status, in the notification panel); it gets a dedicated audit of its own before it is recommended for real funds or its KCC-20 profile is proposed as a standard. Open findings: [docs/security/x402-open-findings.md](../security/x402-open-findings.md). Run it on your own node only: a public node can invent a payment and the merchant delivers for nothing (audit X-2).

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

### 1. What it does

```
node (wRPC JSON)  ->  follower  ->  extract  ->  ingest (one atomic SQLite commit / batch)  ->  read API
   getVirtualChainFromBlockV2        KOB records only     record log appended + fsynced first      REST + WS
   verbosity High                    (nothing raw kept)
```

* One `getVirtualChainFromBlockV2` call per poll from the stored cursor, verbosity `High` (the
  lowest level that carries payloads, previous outpoints and signature scripts) [F]. The node
  returns **accepted** transactions only, in mergeset order; `removed_chain_block_hashes` is
  tip-first; `added` is capped (2,480 chain blocks at 10 BPS, and shorter when the batch is large)
  so the cursor always follows the returned `added` list [F].
* `removed` blocks are reverted tip-first, `added` blocks are applied in the order returned, and
  the cursor, the derived rows, the block-window pruning and the record-log position are committed
  in one transaction. The cursor never advances on an error [F, tested with an in-memory node and
  a property test that compares the incrementally maintained database with a from-scratch build
  and with a rebuild from the record log, under random traffic and random reorgs].
* **Discovery.** An order exists only if its KOB1 **placement record** (`matcher.md` 1.1) passes
  `kob_protocol::payload::recover_orders`: the pinned template hash, the canonical state, the P2SH
  of `prefix || state || suffix` equal to the output, a fresh covenant whose id is the consensus
  genesis id, and (ask side) a custody output holding exactly `amountLeft` base units owned by that id.
  Each record is validated alone, so one bad record in a payload hides only itself. The payload is
  never trusted; a missing or wrong record leaves the order invisible (a `rejects` row for wrong
  ones). An order under a template this build does not pin never becomes an order (`docs/spec/template-retirement.md`):
  a payload of version 3 or a version-2 `ORDER` record does not decode (a `payload:` reject), and an output that is not
  the P2SH of a pinned template is never recovered. Orders a database carried over a template change still holds (indexed
  by an older build) are left out of every read: the books, their counts and the stats, the pair books, `/v1/orders`, and
  the matcher's and keepers' live orders; `GET /v1/orders/{id}` (and its events) answers 404, so the web wallet resolves
  such an order from its own placement record and marks it `old-template`. The exception is a retired template of the
  cancel-only table (`kob_protocol::retired`): `GET /v1/orders/{id}` serves such an order marked `cancel_only`, so that its
  maker can cancel it; it is still left out of every list, book and plan.
* **Lineage.** Every later spend is classified from the input's own signature script (the revealed
  redeem script must hash to the spent output and match a pinned template; the dispatch tag selects
  the entry, the arguments give the amount in base units). The continuation's state is *proven*, not assumed: the
  spent script's mutable windows (`kob_protocol::state::mutable_windows`: `amountLeft`, `armed`,
  `stopPrice`, `rptAmount`) are spliced with the values the entry could have written and the P2SH
  must equal the output's script. If no candidate matches, the state is stored as unknown (and the
  next spend reveals it).

#### Order kinds and what is indexed

| Kind | Indexed |
|---|---|
| `KobAsk`, `KobBid` | limit, GTD, timed, IOC / FOK, market and Dutch / rising auctions, TWAP / DCA; fills, cancel, refund |
| `KobCondAsk`, `KobCondBid` | stop, stop-limit, trailing, take-profit, OCO: **arm** and **trail** events (next to the plain resting fill that is their evidence, `detail.evidence`; the new stop is proven from the quotes of the plain orders the transaction fills), triggered fills (a stop leg filled at its trigger next to its evidence, `detail.evidence`), stop-band fills, cancel, refund |
| `KobIfdBid`, `KobIfdAsk` | IFD / IFO entries incl. **stop entries** (arm, triggered fills next to their evidence, band fills); every entry fill creates its **exit** from the entry's committed `exitState` with no new placement record; entry and exits are linked (`parent`, `children`) |
| repeat IFD / IFO | `rptAmount`, booked exits (`parent`, `rptPrice`, `rptPre`, `rptUntil`), the **merge** of a take-profit into its entry (`rearm` event on the entry, `merged_into` on the exit's fill), sell-first custody created or grown by a merge, an empty repeating entry (`amountLeft = 0`, no custody), `close()` of an empty entry, cancel-all of a position |
| `KobPair`, `KobCondPair`, `KobIfdPair` | pair orders (token A for token B, either family each, below): placement with one or two custodies, fills (route, netting, inventory) with the pair fields, the GTC rest, the IOC return, sell-out, refund / kill, cancel, arms and trails in both evidence modes, if-done exits, bookings and repeat merges, strays of either token |
| KRON kinds (`KobAskKron`, `KobBidKron`, `KobCondAskKron`, `KobCondBidKron`, `KobIfdBidKron`, `KobIfdAskKron`) | everything above, in the KRON family: placement records with the 2-byte custody part, `id_type` 2 custody, booked exits and repeat merges, triggers read from the KRON plain orders |
| KCC-20 and KRON tokens | custody and **strays** (below), the token identities seen |

* **Exact custody (C7).** For every token-holding kind the expected custody is
  `amountLeft` base units. Token outputs owned (scheme `0x04`; KRON `id_type` 2) by an order id are read from the
  KCC-20 transfer leader's `next_states` argument (KRON: the columns of a KRON token input; each state is checked
  against its output's script public key). The **custody** is the ONE token output owned by the order id
  that is exactly what the covenant rules require of the order's state after the transaction: its own token, `amountLeft`
  base units, plain (borrowing disabled, covenant-owned by the id), the order's extension commitment, created by the transaction that
  created or spent the order (the first such output; an exit's custody is the delivery of the fill that created it). Any other token
  UTXO owned by an order id is a **stray** (`matcher.md` 1.2). The ask covenants only guard token INPUTS, never outputs, so a taker can
  add extra outputs owned by an order id in an ordinary fill; the classification by amount keeps the order listed, the extra units
  are reported as strays and never count as liquidity (regression test `crates/kobd/tests/custody_exactness.rs`). `GET /v1/orders/{id}` returns `custody { expected_amount, utxo, ok }` and
  `strays`, each token UTXO with its proven `state` (the JSON the builders take; absent for a token the indexer does not track), and
  the order's `extension_commitment` (an if-done exit stores its entry's: the entry covenant writes it into the exit's custody), so a
  client can build the cancel, cancel-replace or refund of every kind from the view alone; the books list an ask only while exactly one live custody UTXO holds the expected
  amount; strays never count as liquidity; `GET /v1/strays` lists live ones (`lost: true` when the
  order has terminated and the maker's cancel can no longer sweep it: nothing can, no input will carry the id again). A
  token UTXO of ANY other token owned by an order id is a FOREIGN stray: flagged `foreign: true` with its proven `state` and
  `program` (the extractor reads the transfer leader of every token transfer that is not an order's own continuation to find
  them). A maker's SWEEP in place (`kob1-payload.md`) keeps the order live: event `sweep`, the same state at the new
  outpoint. Bid-side kinds own no tokens, except a mode-1 delivery bid's **bought-custody** (role `bought`: the one token
  UTXO owned by the order id holding exactly `bought` base units, served as `bought_custody { expected_amount, utxo, ok }`);
  every other token owned by their id is a stray.
* **Auctions.** `GET /v1/orders/{id}` (and each order of an unaggregated book) carries `auction`
  with `kind` (`decay`, `rise`, `stop`, `entry`), `origin_daa`, `start_price`, `end_price`,
  `current_price` at the node's DAA score and whether it is `complete`; `quote` is the price now
  (`price` stays the limit). The fill event's `price` is the covenant's bound at the call's time
  argument `t`.
* **IOC / FOK.** `kill_daa` is the kill time (`max(UTXO DAA, activeFrom) + 600`, or the expiry if
  earlier). The unfilled rest of an IOC fill that returns in the same transaction, and a keeper's
  kill after the window, are `kill` events; the order's status is `killed`. A FOK fill of the whole
  order is `filled`.
* **Day orders.** The placement record's `deadline` (UTC unix seconds) is stored and returned with
  `deadline_passed`; it never changes what the covenant accepts (soft expiry).
* **Listing** (books) is policy on top of indexing: an order is `listed` only if its token is in the
  allowlist and it meets the listing rules (standard scale, minimum order value, 90-day expiry).
  Unlisted orders are still indexed and queryable by covenant id (makers can always find them).

#### Pair orders (`KobPair`, `KobCondPair`, `KobIfdPair`)

A pair order trades a base token A (the order's `token`) against a quote token B (`quote_cov_id`), each of either family, at a
price in **B base units per whole A** (`scale(A)` base units); its tips, keeper tips and carriers are KAS. One template per kind
serves both sides: `side` 1 (ASK) sells A for B, 2 (BID) buys A with B; a buy-first `KobIfdPair` is a BID, a sell-first one an
ASK. Option (2) of the founder rules: a pair order enforces only its own guarantees, so a filler may route it through the KAS books,
net it against opposite pair orders of the same pair, or fill it from inventory (Part C).

* **Discovery**: the placement record (payload v4 kinds `0x08` / `0x09` / `0x0a`), validated by `recover_orders` like any
  order. Its custody parts follow `AnyState::custodies`, each in its own token's family: a `KobPair` / `KobCondPair` holds
  ONE custody of the token it sells (S: A for an ASK, B for a BID's escrow); a buy-first `KobIfdPair` its B escrow; a
  sell-first one its A (exactly `amountLeft`) and its B **prefund** (the record's `prefund` part). Both are stored as custody
  rows of their own token. The `orders` row: `token_cov_id` A, `quote_cov_id` B, `side` from the state, `in_book` 0, `price`
  null (no KAS price), `tip` the KAS tip per whole A, `ext_commit` the first custody's extension commitment (an exit: its entry's
  `aExt` / `bExt`). The token registry records both identities.
* **Listing**: token A passes the rules of an ask (allowlist / registry and its supported programs, family, extension commitment,
  standard scale, 90-day expiry, carrier; no KAS minimum order value); token B the same rules with its own scale, a refusal being
  `unlisted_reason = quote_<reason>`. Exits inherit their entry's decision. The numeric gate applies.
* **Exact custody**: an output owned by the order id is a custody only when it is exactly one of the custodies the order's state
  after the transaction holds (that token, that amount, plain, covenant-owned, the token's family, a KCC-20 extension commitment the
  order's custody of that token carried before or the state names for it) and the order has no other live custody of that token;
  anything else of EITHER pair token owned by the id is a stray of the order itself (never foreign).
* **Lineage**: continuations are proven by splicing the mutable windows (`KobPair`: `amountLeft`, `custody`; `KobCondPair`:
  `stopPrice`, `armed`, `amountLeft`, `custody`; `KobIfdPair`: `armed`, `amountLeft`, `custody`, `rptAmount`). The rests sit at
  their custody inputs' indices. `settle` / `fill` with `nb > 0` is a fill; with `nb < 0` a repeat merge; with `nb = 0` an
  update (`upd = 1`: arm or trail) or a refund / kill (`upd = 0`); `cancel` is the maker's cancel. A `KobIfdPair` fill creates a
  fresh `KobCondPair` exit (`IfdPairState::exit_for`, booked with `parent` / `rptPrice` / `rptPre` / `rptUntil` while
  `rptAmount > n`), whose custody is the leg's positional output (buy-first: n of A; sell-first: the proceeds plus the prefund of
  the fill, in B). A booked exit's take-profit merges its entry (`rearm` on the entry: its custodies grow, new ones at the
  covenant's `tokOut`; `merged_into` on the exit's fill).
* **Events**: `fill` / `kill` / `refund` / `cancel` / `arm` / `trail` / `rearm` as for the KAS kinds. A pair fill's event has NO
  price (`price` null, never a KAS trade); `detail.pair` carries `side` (`ask` / `bid`), `base`, `quote`, `a_scale`, `amount_a`,
  `amount_b` (B the maker received, an ask, or paid, a bid: the call's `tOut` / `sOut`, an entry's `amt`), `price` (the order's
  quote at the fill, B per whole A) with `price_num` / `price_den` (per A base unit), `tip_kas`, `counterparty` and
  `price_source: "none"`. `counterparty` is `route` when the transaction also fills KAS-book orders of A or B (those fills record
  their own KAS trades), `netting` when an opposite pair order of the same pair fills in it (and no KAS-book order of A or B),
  `inventory` otherwise. The arms, trails and triggered fills of pair conditionals carry `detail.evidence`: `mode` 0 (two KAS-book
  fills: `inputs` [A, B], `orders`, the quotes `a` and `b`) or 1 (a resting `KobPair` of the pair: `inputs` [k], `orders`, its
  `price`).
* **Price rule (founder)**: trades, candles, last prices and statistics are per token in KAS and come ONLY from KAS-book fills.
  Each pair fill is a `pair_fills` row (volume of the pair (A, B) in base units of both, the order's quote, the counterparty,
  `price_source` none; reverted with its block) and never a price. The pair charts are derived from the two KAS series (5.4).
* **Change feed**: a change of a pair order notifies `order:<id>`, `book:<A>` and `book:<B>` (clients refetch the pair views).

#### What is exact and what is estimated

| Field | Source | Exact? |
|---|---|---|
| order terms (price, scale, minimum fill, expiry, maker, token, deadline) | placement record, verified against the P2SH | exact |
| fill amount `n` (base units), refund / cancel / update / merge | the entry and arguments of the input's signature script | exact (verified spend) |
| maker payout of a sell-side fill | value of the output at the input's index (positional rule) | exact |
| cost of a buy-side fill | `detail.escrow_before` (the spent order output), `detail.escrow_after` (its continuation; absent when the bid sold out) and `detail.delivery_value` (the maker's delivery output at the input's position: carrier plus, below 1 KAS, a rising bid's surplus) and `detail.refund_value` (a terminal fill's plain output to the maker at output `M - 1 - input`, present from 1 KAS of spare budget on; absent otherwise); cost = before - after - delivery - refund | exact |
| current state (`amountLeft`, `armed`, trailing `stopPrice`, `rptAmount`) | proven splice of the mutable windows | exact when proven, else `state_known = false` |
| `placed_state` (only when there is no current `state`: a closed or unproven order) | the placement record's state | exact at placement; shows the order's type and terms, never the basis of a spend |
| remaining amount of asks, conditional orders and entries | `amountLeft` of the proven state | exact (`amount_estimated: false`) |
| remaining amount of a bid | its buying power: the largest `n` whose budget `ceil(n × (pMax + tip) / scale)` leaves `deliveryCarrier + reserve` of the escrow (`BidState::buying_power`), the most ONE fill can buy (every further fill moves one more carrier): an upper bound | estimate (`amount_estimated: true`) |
| `auction.current_price` | protocol arithmetic at the node's DAA score | exact for that score |
| custody / strays / holdings | leader `next_states`, verified against output scripts | exact |

The node reports `blockDaaScore: null` on every spent UTXO entry of a VSPC v2 response [F: TN10,
2026-09-29], so the indexer keeps the DAA score of the block that created each tracked UTXO itself
(needed for `armed`, `rptUntil`, auction origins and kill times).

#### Storage policy

A `High` VSPC response is about 18.2 KB per chain block on TN10, about **15.7 GB per day** at 10
BPS [F, section 3]: signature scripts carry whole KCC-20 programs. **None of it is stored.** What is
kept:

| Data | Kept | Where | Size |
|---|---|---|---|
| KOB1 genesis transactions (placement records), every transaction that touches a KOB covenant, token custody / stray outputs, transfers of every token of a pinned program (holdings), reorgs, operator operations | forever, as compact extracted records | record log (`records/seg-*.kobrec`) | about 1 KB per KOB transaction, about 1 to 2 KB per order lifecycle |
| Orders, UTXOs, events, custody, token registry events | forever, derived | `index.sqlite3` | about 2.6 KB per order |
| Chain-block rows (hash, DAA) | the reorg / finality window only (`reorg_window_hours`, 12) | `blocks` | 98 B per block, about 42 MB in steady state at 10 BPS |
| Everything else in the node's responses | never | | 0 |

**Lean storage** (`lean = true`, `--lean`; the setup and the Android app write it for the Executor): an executor needs the live
book, not the history, so the store keeps open and partly filled orders with everything the matcher, the keepers, the
maintenance jobs and the live book of the read API read, the reorg window, and `lean_retention_days` (30; never less than
`reorg_window_hours`) of closed orders, and deletes the rest in small periodic batches (A.1.2); a size cap
(`lean_max_db_mb`, 500) deletes the oldest closed orders first, but only while the store is larger. The record log is off.
The history is an archive indexer's job (`lean = false`).

**Archive pruning** (an opt-in: `archive_pruning = true` on a store with `lean = false`; schema 12, `indexer::archive`). The default is
`archive_pruning = false`: an indexer keeps every row of its history for ever, and its store gets smaller only by lossless means (the
record log's sealed segments are compressed, 7.6). An operator who turns the pruning on has an indexer that keeps the history but deletes
the rows that no read of the API and no later write needs, once they are final (spent in a chain block out of the reorg window,
`MIN(blocks.seq)`, the same rule as the lean pruning), in the same small batches in the follower's loop (one write transaction of steps,
12 ms of work, at most every 30 s while idle and only while the store follows the node):

* the **spent order UTXOs and spent token UTXOs of orders that are no longer live** (`order_utxos`, `token_utxos`): every read and every
  write reads an order's UTXOs only while they are unspent (its tip, its custody, the outpoints a block spends). An order's rows go when the
  spend that closed it is final; a live order keeps all of them, and so do the rows a gap closed (a recovery import can revive the order at
  them). The KAS of the genesis output, which a re-listing reads, is kept on the order (`orders.genesis_value`). Each spent row is visited
  once, by the block that spent it (`meta.archive_seq`: the first block not yet visited);
* the **in-place amends of final blocks** (`order_amends`): what a revert of their block would restore, read by nothing else;
* the **spent token holdings created more than `spent_holdings_retention_days` (30) ago** (`token_holdings`), except the custody of a live
  order: `GET /v1/token-utxos?spent=true` lists the spent holdings of that window (api-reference 3.14). The proof of a token's program stays.

Orders, events, fills, candles, pair fills and the activity totals are never touched: every other answer of the API is the same as a store
that keeps everything (`tests/archive_prune.rs` compares the main endpoints of a pruning store and a full one after every few rounds of
traffic, after a reorg inside the window and after a rebuild from the log). `kobd db replay` follows the same setting: with the pruning
on it prunes the same way once its frames are in, and by default it prunes nothing. The file does not shrink by itself: SQLite uses the
freed pages again for new rows, so it stops growing for a while; give them back once with
`kobd db vacuum` (7.6b) after the first pruning of a big store. Measured on a copy of the soak's archive indexer (index-a, 2026-11-12): the
spent order UTXOs of closed orders 829 MB, the spent token UTXOs 279 MB, the amends 52 MB, and the spent holdings past 30 days the most of
the rest (`token_holdings` of the custody of closed orders and of key owners). `archive_pruning = false` (the default) keeps every row.

The database is a *derived view* of the record log: `kobd db replay` rebuilds it from the
records and the follower re-syncs the tail from the node (section 7.6). Measured numbers are in
section 3; they come from `cargo test -p kobd --test storage -- --nocapture`.

**Compact layout (schemas 7 to 9, 2026-11).** After two weeks of heavy bot trading one executor held an 8.5 GB `index.sqlite3` (7.1 KB per
fill and 7.4 KB per order, counting the whole file by the 1.19 million fills and 1.14 million orders in it) and a 3.1 GB record log. Most of
it was the same bytes stored again, and none of it is lost now:

* **State spans as differences** (`indexer::packed`). The state of an order covenant's every UTXO (`order_utxos.state`, 341 bytes) differs
  from the order's `genesis_state` in a few bytes (a fill changes `amountLeft`), and a token holding's 112-byte state
  (`token_holdings.state`) is its `amount`, `owner` and `owner_kind` columns plus zero fields. Each is stored as the common prefix and
  suffix with its base and the bytes between (about 5 bytes for an order that was placed and left; the span itself when it starts with a
  non-zero byte, as every earlier build wrote it).
* **Genesis states and event details deflated against frozen dictionaries.** `orders.genesis_state` (383 bytes, 56 % of an order row)
  and `order_events.detail` (JSON text, 110 bytes) are stored as the raw deflate of the value with a dictionary: a representative of the
  order's contract or the event's kind (`indexer::packed_dicts`, generated by `scripts/build-state-dicts.mjs` and append-only: a stored value
  names its dictionary by id), and for a genesis state the order's own maker, token, token program and quote token, which its state repeats.
  60 and 27 bytes on average. A CRC-32 of the value is stored with it, so a dictionary column that ever changed is an error and never another
  state; a value no dictionary shortens is kept as it is.
* **Four pairs of SQL functions**, registered on every connection (`kob_pack` / `kob_ustate`, `kob_hpack` / `kob_hstate`, `kob_gpack` /
  `kob_gstate`, `kob_dpack` / `kob_dtext`), are how the queries read and write those columns. `kobd db migrate` (7.6a) checks, batch by batch,
  that every value it rewrites reads back the same.
* **Indexes.** `order_events_fills` and `order_events_fill_ts` hold the fills only (a third of the events); `token_holdings_owner` is
  dropped (the owner's page index served every read it served: the query plans are unchanged); the `(token, program)` index over every
  holding (190 MB) is the table `holding_programs`, kept by triggers, which holds what its two reads wanted (the programs a token has,
  and whether it has one).
* **Integer ids (schemas 8 and 9, `indexer::ids`).** The same 32-byte ids were stored again in every row and in every index entry that named them
  (the covenant id of an order in each of its events, UTXOs and amends; the token id in each fill and holding; the owner of a holding in two
  of its three indexes). An order is now `orders.id` (an `INTEGER PRIMARY KEY AUTOINCREMENT`: never reused; the covenant id stays in
  `orders`, which the order lists are ordered by), and a token's covenant id and a holding's owner are rows of `ids` (`id`, `h`; added when
  first seen, never deleted). `order_utxos`, `order_events`, `order_amends`, `order_state`, `token_utxos` (`order_id`, `token_id`),
  `token_holdings` (`token_id`, `owner_id`) and `holding_programs` (`token_id`) hold the integers; every statement resolves a hash with
  one index seek (`order_of!` / `id_of!`) and every read that returns one joins back, so **the API, the order lists' ordering and every
  event id are unchanged byte for byte**. The covenant ids of `pair_fills`, `order_flags`, `candles`, `candle_meta`, `token_events` and
  the KCC-23 tables stay as they are (their rows are few or already keyed by them). Schema 9 does the same for the columns of `orders` itself:
  its maker, template hash, token, token program, extension commitment and quote token (`maker_id`, `template_id`, `token_id`, `token_tpl_id`,
  `ext_id`, `quote_id`) are `ids` rows, and the few dozen values the orders name (42 makers, 39 tokens, 59 templates on the soak store) have the
  first ids, the most used first, so that a row and an index entry hold them in one or two bytes. The covenant id, the genesis transaction and the
  parent stay as 32 bytes, and the order-list indexes keep the covenant id as their last column (imported history is all genesis block 0: a sort of
  that block would sort tens of thousands of orders, 5 to 12 ms a read of a token that has imported orders, measured). The holdings' page indexes
  (`token_holdings_token_page`, `_owner_page`, `_live_token`, `_live_owner`) end at `created_block`: the rowid is the tail of every entry, and a page
  sorts the holdings of the block it ends in (52 at most on the soak store) instead of every entry carrying the 32-byte transaction id. Two reads
  keep their results but not their cut-offs: past its scan cap the open token list keeps the first-seen listed (token, program) rows, not the lowest
  hashes, and `claimed_programs` reads at most 1,024 programs of a token's orders (both only matter beyond the caps, far above what a store holds).
  **This build refuses a store of schema 8 or older** (`OldLayout`, the file untouched) until `kobd db migrate` (7.6a) has rebuilt it, and an older
  build refuses a schema-9 store.
* **The sealed segments of the record log are kept compressed** (gzip then; zstd since 2026-11-19, 7.6c, 9).

Measured on a copy of the TN10 soak executor (8.48 GB, 2.32 million order UTXOs, 3.74 million holdings, 1.14 million orders, 3.53 million events):

| | before | schema 7 | schema 8 | schema 9 |
|---|---|---|---|---|
| `index.sqlite3` | 8,482,902,016 B | 5,043,793,920 B (-40.5 %) | 3,929,993,216 B (-53.7 %) | **3,110,780,928 B (-63.3 %)** |
| per fill / per order (file / count) | 7,127 / 7,413 B | 4,238 / 4,407 B | 3,301 / 3,434 B | **2,613 / 2,718 B** |
| `order_utxos` (table + its indexes) | 1,759 MB | 733 MB | 605 MB | 605 MB |
| `token_holdings` | 2,807 MB | 1,652 MB | 1,183 MB | 881 MB |
| `orders` | 1,507 MB | 1,031 MB | 1,038 MB | 528 MB |
| `order_events` | 1,660 MB | 1,004 MB | 608 MB | 602 MB |
| `token_utxos` | 330 MB | 300 MB | 207 MB | 206 MB |
| `order_state` | 222 MB | 143 MB | 58 MB | 58 MB |
| `ids` (new in 8) | | | 65 MB (749,662 rows) | 65 MB (749,728 rows) |
| sealed record-log segments | 2,953 MB | 900 MB | 900 MB | 900 MB |

With the soak's recent rate of 46,000 orders and 51,000
fills a day, the file grows by about 0.13 GB a day instead of 0.34 GB (schema 7: 0.20 GB, schema 8: 0.16 GB; scaled by the file sizes), and the log by 0.04 GB instead of 0.13 GB. **The `sqlite3` shell no
longer shows the packed columns as they were** (it lacks the functions): use the API (`/v1/orders`, `/v1/orders/{id}/events`,
`/v1/token-utxos`), `kobd db export-orders`, or a client that registers this build's functions.

**Token registry events.** The first sighting of a `(token covenant id, token program, extension
commitment)` identity is recorded as a `seen` event (`GET /v1/token-events`). It is derived from
placement records, so it is rebuilt from the log like everything else.

#### Storage: why SQLite (WAL)

The indexer needs one atomic commit of (cursor + order delta + undo stamps + record-log position),
ad-hoc queries for the API (book by token and price, orders by maker, recent fills), and files an
operator can inspect and back up. SQLite gives that with one small C dependency: `sqlite3
index.sqlite3` opens the live database, `VACUUM INTO` is a consistent online backup, WAL readers
never block the writer, and `synchronous=FULL` makes a committed batch survive power loss. RocksDB
(a key-value store) would need hand-built secondary indexes for every API query and a C++
toolchain; flat JSON files (the legacy scanner) are not atomic. The data is small (KOB orders, not
the chain), so SQLite is nowhere near a bottleneck; the follower's cost is the node's response time
and the link.

**Checkpoints.** The cursor (last applied chain block hash and DAA score) is stored in the same
transaction as every batch, so every commit is a checkpoint. Undo data is not a separate log: every
row carries the chain block that created or spent it (`seq`, never reused), and reverting a block
deletes its rows, un-spends what it spent and re-derives the affected orders. A block row is deleted
once it is older than the reorg window; the rows it stamped are final (12 h is consensus finality).
Two cases are not reverted by a later reorg, both bounded by that window: a reorg that removes a chain block the store
no longer holds (deeper than the window; finality excludes it) is applied for the blocks it can revert and logged as a
warning (`Applied::unknown_removed`), and the rows an operator import writes (gap adopt, `import_revive`, 7.5) carry
block 0: they are the node-verified outputs at the cursor, not the effect of a block, so no block revert removes them. A
listed output that a reorg made unspendable is refused by the node when a matcher spends it (the matcher backs off that
order); imports are made only of outputs the node holds, so this needs a reorg of the block that created the output
after the import, within the window.

### 2. Node

Run a dedicated node per indexer (do not share the keeper's node with public API load):

```
kaspad --utxoindex --retention-period-days=7 --disable-upnp \
       --rpclisten-json=127.0.0.1:18210 --maxinpeers=32
# testnet-10: add --testnet --netsuffix=10
```

* `--retention-period-days=7` (N >= 2) keeps acceptance data and transaction bodies for 7 days
  without `--archival` [F: `kaspad/src/daemon.rs`]. Without it the node prunes after about 30 h
  [F]. Because the indexer keeps its own extracted records, the node's retention is only the
  **downtime the indexer may survive**: after an outage (or after a rebuild from the record log) the
  follower resumes from the stored cursor and needs the node to still have the chain from there
  (section 7.4). Keep it at 7 days, and at least 2; a shorter retention only shortens the
  survivable outage, it never loses recorded orders. Do **not** run `--archival` for the indexer.
* `--utxoindex` is needed only for the recovery tools (`getUtxosByAddresses`). The follower itself
  does not need it; enabling it costs disk and CPU [U: measure at 10 BPS].
* `--unsaferpc` is **not** needed and must not be set: VSPC v2, `getUtxosByAddresses`,
  `getBlock` and `getBlockDagInfo` all work in safe mode [F]. CI should grep the unit file.
* wRPC JSON is plain `ws://`; keep it on loopback or a private network and never expose it.
  Firewall everything except P2P (16111 on mainnet, 16211 on testnet-10).
* The node DB upgrade is one-way and a missed fork splits the node: upgrade TN10 first, then the
  standby, then the primary. `getServerInfo.serverVersion` is exposed in `/v1/health`
  (`node_version`); alert when it trails the newest release.
* Official minimum hardware for a node: 8 cores, 16 GB RAM, 640 GB SSD [F]. With 7-day retention
  size the disk from the node's formula, worst case about 1.6 TB if every block were full [I]. The
  indexer's own disk is small (section 3); the node is the big consumer.

### 3. Resources

| Component | Estimate | Basis |
|---|---|---|
| Indexer RSS | 0.3 to 1 GB typical; a full-size `High` batch is parsed in memory, budget up to 4 GB on mainnet [I]. While catching up with parallel fetch, up to `prefetch_max_mb` (default 128 MiB, wire bytes, a hard bound; about 3x that in RSS at the peak) of windows ahead of the cursor on top; the writer keeps 64 MiB of SQLite page cache | one TN10 batch of 1,716 chain blocks is 31.2 MB of JSON (see below) [F]; 259 MB held ahead at a 256 MiB budget on TN10, 341 MB before the bound was hard [F] |
| Message size cap | 1 GiB per response (`WrpcConfig::max_message_bytes`) | full blocks are 250 KB x up to 2,480 blocks in the worst case |
| CPU | one core at most (the write path is single-threaded): **10 to 12 us per accepted transaction** of a realistic mix (1.2 % KOB), 2 to 4 % of one core at 3,000 tx/s; about **0.25 to 0.3 ms per KOB transaction** (3,500 KOB tx/s per core at the tip); see *Processing capacity* below | [F] `capacity` benchmark |
| Chain-block rows | 98 B per block; 12 h at 10 BPS is 432,000 blocks, **about 42 MB**, constant (older rows are deleted) | [F] `storage` test |
| Record log | about **1 KB per KOB transaction** (982 B average over the lifecycles below), **1 to 2 KB per order lifecycle**; 8.5 % of the raw JSON of the same transactions; plus one checkpoint frame per hour (about 110 B, 2.6 KB per day) | [F] `storage` test |
| Derived SQLite database | about **2.6 KB per order** (300 orders, 450 transactions: 786 KB), plus the block rows above | [F] `storage` test |
| Traffic from the node | **about 1.35 KB of JSON per accepted transaction** at `High` (1.35 MB/s at 1,000 tx/s), none of it stored; quiet TN10 was about 180 KB/s (15.7 GB/day). Run the node and the indexer on the same host (loopback) or LAN: see *Bandwidth* below | [F] TN10 measurements below |

**Per order under load: size a disk with the soak numbers, not the table above.** The 2.6 KB and 1 KB are the synthetic lifecycles
of the `storage` test. The TN10 soak, whose orders carry many events and fills, measured 1.6 GB of database for 295,000 orders
(5.4 KB each), 2.85 GB for 501,000 (5.7 KB) and a 1.2 GB record log for 306,000 orders (3.9 KB): about 10 KB per order in the full
index (database plus log), plus the constant 42 MB block window. A lean store (A.1.2) is capped by `lean_max_db_mb` and keeps no log.

**Storage per day on TN10** (2026-09-29). The provisional design retained the raw responses (15.7 GB/day
at `High`); the storage policy below removed that. Now: TN10 carries no
KOB1 payloads and no KOB orders yet (a live sample of 941 chain blocks, 8,611 transactions, 83
covenant outputs from other projects, produced no order and no reject; the live follower test, which
uses the production write path, followed 1,289 chain blocks including several real reorgs and left a
record log of 114 bytes, 1,279 chain-block rows and a 300 KB database), so the permanent growth is
the hourly checkpoint frames, **about 2.6 KB per day**, on top of the constant 42 MB block window. Every
order adds about 1 to 2 KB to the log and 2.6 KB to the database; a TN10 day with 1,000 orders
placed and partly filled would add about 1.5 MB to the log and 2.6 MB to the database. The savings
compared with keeping the response are three to four orders of magnitude.

**Storage per order** (real transactions built with the protocol builders of 2026-09-29, records versus the
raw wire JSON of the same transactions):

| Lifecycle | txs | record log | raw JSON | of which signature scripts | log / raw |
|---|---|---|---|---|---|
| limit ask: create + partial fill + cancel | 3 | 2,419 B | 33,329 B | 13,728 B | 7.3 % |
| limit bid: create + partial fill | 2 | 1,472 B | 13,357 B | 5,017 B | 11.0 % |
| repeat IFD: create + fill (booked exit) + take-profit merge | 3 | 3,967 B | 45,667 B | 19,347 B | 8.7 % |

A create transaction costs its placement payload (323 to 683 bytes, `kob1-payload.md`) plus the
outpoints and outputs; a fill costs the revealed state span (243 to 603 bytes) plus arguments. The
signature scripts, redeem scripts, token programs and every non-KOB transaction are dropped.

**TN10 measurement** (2026-09-29, a project-operated v2.1.0 TN10 node, over a WAN link with about 300 ms RTT, one
connection) [F]: `getVirtualChainFromBlockV2` from 1,716 chain blocks behind the sink returns 31.2 MB at
`High` (37 s), 25.7 MB at `Low` (18 s) and 14.4 MB at `None` (7 s). `High` is only 21 % larger than
`Low`, so nothing is gained from a lighter level. In a second sample 852 chain blocks carried 8,182
transactions (118 covenant outputs, all from other projects) and every input carried its spent UTXO
(with `blockDaaScore: null`). One call returns at most about 2,480 chain blocks, and fewer when the batch
is large. At about 10 chain blocks/s, a follower one hour behind needs 15 to 20 calls and one 30 hours
behind about 450. Catch-up over the WAN ran at 18 to 50 chain blocks/s in two runs (2 to 5 times real
time), dominated by the fetch: for a 997-block, 9,890-transaction batch the follower measured fetch 6.2
s, parse 48 ms and database commit 15 ms. Local processing is therefore not the bottleneck; the node's
response time and the link are, so co-locating node and indexer matters [U: measure on loopback]. The
follower logs `fetch_ms`, `parse_ms` and `commit_ms` for every batch of 100 or more chain blocks.

Still to measure on mainnet: record-log growth per day under real KOB traffic and the effective pruning cliff [U] (RSS
under a TN10 flood: *Parallel fetch*, "Why the bound is hard now").

#### Bandwidth: what following the chain costs per transaction, and why the indexer runs next to its node

The follower's traffic scales with the chain's **accepted transactions**, not with KOB's: every accepted transaction
arrives in full, whether it touches KOB or not. Measured on TN10 on 2026-10-02 during the flood (a v2.1.0 node over the
WAN, one bounded batch of 71 chain blocks and 8,661 accepted transactions, mostly transfers with ~200-byte payloads) [F]:

| Verbosity | bytes per accepted transaction | carries |
|---|---|---|
| `Low` (the standalone matcher's acceptance follower) | 1,182 | ids, outputs, signature scripts; **no previous outpoints, no payloads** |
| `High` (the indexer) | 1,354 | + previous outpoints, spent UTXO entries, payloads |
| `Full` | 1,354 | same as `High` on v2.1.0 |

`/v1/health` reports the running figure as `bytes_per_tx` (`wire_bytes_total / txs_fetched_total`, also
`kob_indexer_bytes_per_tx` in `/v1/metrics`). Bandwidth needed per indexer, at 1.35 KB per transaction:

| chain load | to follow | to catch up 1 h of lag in 1 h (2x) | in 15 min (5x) |
|---|---|---|---|
| 100 tx/s | 135 KB/s (1.1 Mbit/s) | 270 KB/s | 0.7 MB/s |
| 1,000 tx/s (the 10-01 flood) | 1.35 MB/s (11 Mbit/s) | 2.7 MB/s | 6.8 MB/s |
| 3,000 tx/s | 4.1 MB/s (32 Mbit/s) | 8.1 MB/s | 20 MB/s |

A follower on a link of bandwidth `B` behind a chain producing `R` bytes/s catches up at `B / R - 1` times real time, and
never when `B <= R`. That is what happened on 10-01: the soak PC gets 1.2 to 1.8 MB/s from the remote node, the flood
produced about 1.35 MB/s per indexer and two indexers shared the link, so a follower that fell behind could not catch up
even with bounded batches. **Production indexers run on the node's host (loopback) or on its LAN**; a remote node is for
development only. Give the link at least 3x the chain's peak byte rate.

**Cheaper request shapes (none available on v2.1.0)** [F: `rpc/service/src/service.rs`,
`rpc/core/src/convert/verbosity.rs`]: `getVirtualChainFromBlockV2` takes a start hash, one verbosity level and
`minConfirmationCount`; it has no filter by script, covenant or payload prefix, and no size or count limit. `High` is
the lowest level that carries what the indexer needs (previous outpoints to see a tracked output spent, payloads for
KOB1 records); `Low` saves 13 % and lacks both. Acceptance data without blocks is what VSPC v2 already is (the merged
blocks themselves are never fetched). Fetching only KOB transactions would need either a node-side filter (a node
change: outputs by covenant id or KOB script template, inputs by tracked outpoint, payloads by `KOB1`) or a two-pass
scheme (ids at `Low`, then the KOB transactions by id), which the node cannot serve without a transaction index. The
binary encoding (Borsh wRPC) drops the hex doubling and the field names: see *Borsh windows* below (`borsh = true`, about
2.5x fewer bytes). Co-location stays the answer for production.

#### Borsh windows: the same answers in a third of the bytes

With `borsh = true` (`--borsh`) the windows of transaction bodies (`getVirtualChainFromBlockV2`) and the primary's
accepted transaction ids (`getVirtualChainFromBlock` with ids) travel over the node's **Borsh wRPC** endpoint instead of
JSON (`rpc::borsh`). Every other call (status, blue scores, chain hashes, submissions) stays JSON on the configured URL.
The bodies are decoded with the node's own RPC types (`kaspa-rpc-core`, the release the node runs) and converted to the
same wire types as the JSON path, so the follower, the checks of other nodes (`rpc::verify`) and the extractor see
identical data (a unit test decodes one answer both ways; `tests/tn10_borsh.rs` compares live JSON and Borsh windows and
verifies a Borsh `Full` window from a public node against the primary's ids over Borsh). Message size limits, timeouts,
the size accounting of the prefetch and the multi-node checks are unchanged; `wire_bytes` and `bytes_per_tx` are Borsh
bytes then.

Measured on TN10 on 10-07 during a flood of plain transfers (2,200 accepted tx/s, a v2.1.0 node over the WAN, one window
each) [F]:

| encoding, verbosity | bytes per accepted transaction |
|---|---|
| JSON `High` | 1,423 |
| Borsh `High` | 577 |
| Borsh `Low` | 464 |
| Borsh `Full` | 594 |

Transactions with many inputs gain more (an input is ~660 bytes in JSON, ~230 in Borsh [U: estimated from the encoding]). `Low` is not worth a second pass
in Borsh (20 % less, and it still lacks outpoints and payloads). On 10-07 the soak PC's link carried about 6.5 MB/s in all;
the flood produced about 7 MB/s of JSON per indexer, so neither of two JSON indexers could keep up, whatever the
connections and the prefetch budget; in Borsh the same chain is under 3 MB/s per indexer.

Endpoints: a node's Borsh URL is derived from its JSON URL (a path ending in `/json` becomes `/borsh`:
`wss://<node>/kaspa/testnet-10/wrpc/borsh` on the public nodes; else the default JSON port `18xxx` becomes the Borsh
port `17xxx`: `ws://<host>:17210` on TN10, `17110` on mainnet, which the node opens with `--rpclisten-borsh`); a
`[[nodes]]` entry's `borsh_url` overrides it (also for the primary: an entry with `role = "primary"`). A node with no
Borsh endpoint known stays JSON (logged at start). Borsh needs VSPC connections of their own (`fetch_parallel` above 1);
with `fetch_parallel = 1` everything stays JSON.

#### Batch size under load (the 10-01 livelock)

The node bounds a VSPC response only by chain blocks (`mergeset_size_limit * 10`, 2,480 on TN10) and merged blocks,
never by bytes. Under the 10-01 flood a follower that fell behind asked for an ever larger batch (up to 198k
transactions, about 300 MB) until none arrived within `rpc_timeout_secs`, and the old follower retried the same request
forever (60 identical timeouts, cursor frozen for 3.4 h). The follower now bounds every request to a window of **blue
score** ahead of its cursor through `minConfirmationCount`: the node keeps an added chain block only while
`sink_blue - block_blue > minConfirmationCount`, so `minConfirmationCount = sink_blue - (cursor_blue + window)` returns
the chain blocks with blue score in `(cursor_blue, cursor_blue + window)` (about one block per blue score at 10 BPS).
The window adapts (`rpc::window::BatchWindow`):

* it starts at 600 blue score and aims for one batch per `rpc_timeout_secs / 6` (30 s at the default 180 s): it halves
  after a slower batch and doubles after one faster than half of that;
* a batch that **times out is split**: the next request asks for a quarter of it (never below a window that came back
  empty from the same cursor; between the two it bisects). When the window cannot shrink further (the next single chain
  block is larger than the link carries within one timeout) the request timeout doubles instead, up to 8x. A timed-out
  request is never sent again unchanged; `vspc_timeouts_total` counts the splits;
* a bounded request that returns no chain block (the next one lies beyond the window) widens the window and asks again
  at once;
* near the sink (lag below the window) the request is unbounded, as before.

A bounded batch leaves the state `catching_up`, so `caught_up` stays false and the matcher, the keepers and the
maintenance jobs plan nothing (`the book lags the node`) until the cursor is within `max_lag_secs` (default 30 s) of the sink
(`within_lag_tolerance`; they plan against that slightly old book) or reaches it. The window, the lag in blue
score, the last batch (blocks, transactions, bytes, fetch time) and the timeouts are in `/v1/health`
(`batch_window_blue`, `lag_blue`, `last_batch_blocks`, `last_batch_txs`, `last_batch_bytes`, `last_fetch_ms`,
`vspc_timeouts_total`, `consecutive_failures`) and in `GET /v1/metrics` (Prometheus text; `kobd --executor` also
appends them to its `--metrics-file`). Every bounded batch, and every batch of 100 or more chain blocks, is logged with
its bytes and window. A bounded request costs the node one block read per stripped chain block, which happens only
while the follower is behind. The standalone matcher's acceptance follower (`match` without the Executor) bounds its `Low`
requests the same way.

#### Parallel fetch: catching up over several connections

One WAN connection carries far less than the link: TCP over a long round trip is window-bound, and every VSPC request
also costs the node a fixed amount of work (it walks up to 2,480 chain blocks and reads one block per chain block it
strips for `minConfirmationCount`, `rpc/service/src/service.rs`). Measured from the reference PC (Japan) to the TN10 node
(Germany, ~250 ms RTT) on 10-02: one HTTP download from a server in the same data centre ran at **1.0 MB/s**, four at once
at about **4 MB/s** together [F]. So while it is far behind, the follower fetches several windows at once
(`indexer::prefetch`):

* it asks the node for the selected chain as **hashes only** (`getVirtualChainFromBlock` without transaction ids: up to
  2,480 chain blocks for about 170 KB) and cuts it into windows of whole chain blocks `(start, end]`;
* each window is one `getVirtualChainFromBlockV2(start, High)`, bounded through `minConfirmationCount` to end at `end`,
  on its **own connection** (`fetch_parallel` connections for VSPC plus one for the small calls, so a status call never
  waits behind a batch); the windows are **applied strictly in chain order**, each in its own commit, while the next ones
  are still arriving;
* a window is used only if it continues the planned chain exactly (no removed blocks, its added hashes a prefix of the
  plan). A **reorg** reported by any window or by the next hash list drops every window that holds or starts after a
  removed block, fetched or not, and keeps the ones before the fork; the follower then takes one ordinary step from its
  cursor, which handles the reorg as before. Windows already applied when the chain moves are reverted by that step like
  any batch (`prefetch_discards_total` counts the dropped plans). A window the node cut short (merged-block limit) is
  applied and the rest fetched again;
* per window, the batch rules above apply in chain blocks: a window that times out is split in half (a single chain block
  gets a longer timeout instead, up to 8x), the window size halves after a fetch slower than its target and doubles after
  a fast one; with windows sharing the link the target is `rpc_timeout_secs / 6` times `min(fetch_parallel, 3)`;
* memory is bounded by `prefetch_max_mb` (default 128 MiB), **hard**: windows fetched and not yet applied count with their
  wire size, windows in flight with the **allowance** they were sent with, and a window is sent only while the sum stays
  within the budget. The allowance is the window's estimate (wire bytes per chain block, plus a quarter) and is also the
  request's own size limit: the websocket client refuses a larger answer as its frame header arrives, before buffering the
  payload (an answer from a source without that check is dropped the same way). An oversized window raises the estimate
  per chain block to what it reported at once (the windows after it are smaller), and is split in half, or, a single chain
  block, sent again with an allowance of its reported size (`prefetch_oversize_total` counts them). The window at the
  cursor always goes: with the room the budget leaves, and when that is too little the windows behind it are dropped
  (fetched again later) so it gets the whole budget. The one excess left: a single chain block larger than the whole
  budget is fetched alone, with nothing else held (TN10 flood chain blocks are about 2 MB). The window size is capped so
  that `fetch_parallel` windows fit;
* near the sink (lag at most `prefetch_min_lag_blue`, default 1,200 blue score, about two minutes) the follower is back to
  single steps. One step is one connection: under a flood that one connection cannot carry (on 10-07 in the soak, about
  1.2 MB/s per connection against 1.5 to 1.8 MB/s of Borsh bodies per second of chain), the lag settles near the threshold
  instead of reaching the tip; `prefetch_min_lag_blue = 30` keeps the windows parallel to within a few seconds of it.
* **a plan ends at the sink.** A plan starts only when the chain from the cursor holds at least a first window (64 chain
  blocks) and the cursor is more than `prefetch_min_lag_blue` behind. It extends itself whenever its planned chain runs
  out; an extension shorter than a first window means its tail has reached the sink, and once an applied window leaves the
  cursor within `prefetch_min_lag_blue`, the windows not sent yet are dropped. Either way the windows fetched or in flight
  are applied and the single steps follow the sink from there (one request from the cursor to the sink per poll). Before,
  a plan kept extending itself at the sink: on a live chain every extension finds a few new chain blocks (10 a second,
  extended every round trip), so it cut windows of one or two chain blocks, applied one per step and at most
  `fetch_parallel` per window round trip (1 to 6 s to the soak's remote node, more when a large block was refused and
  fetched again): slower than the chain, never back within the threshold. The TN10 soak's exec-a trailed the sink by 30 to
  110 s that way (95 windows queued, `last_batch_blocks` 1 to 2) on the same nodes and build as exec-b, which followed
  within a second in single steps until it started a plan of its own. `tests/flow_follower.rs`
  (`a_follower_that_caught_up_leaves_parallel_fetch_instead_of_trailing_the_sink_in_tiny_windows`: a 3,000-block backlog,
  a chain growing 66 blocks a second, a 200 ms window round trip) trailed by about 140 chain blocks with 31 windows
  queued before, and follows within one round trip in single steps now.

Config: `fetch_parallel` (default **4**, 1 turns it off), `prefetch_max_mb` (default 128; 256 until the hard bound),
`prefetch_min_lag_blue` (default 1,200),
`borsh` (the windows over Borsh wRPC, *Borsh windows* above). Health: `prefetch_windows`,
`prefetch_in_flight`, `prefetch_bytes`, `prefetch_bytes_peak`, `prefetch_window_blocks`, `prefetch_discards_total`,
`prefetch_oversize_total`.

**Why the bound is hard now.** On 10-02 the soak's two indexers caught up through the tail of the TN10 flood with the
estimate-based bound: their peaks were **341 MB and 327 MB against the 256 MiB (268 MB) budget**, 27 % over, because the
estimate for windows in flight was the average size per chain block so far and the flood's chain blocks were 10x the calm
ones (RSS 955 and 769 MB). The quarter of margin could not cover that. With the allowance as the
request's size limit no answer can exceed its share, and `tests/flow_follower.rs`
(`prefetch_holds_its_budget_when_windows_come_back_two_to_three_times_larger_than_estimated`) holds the peak within the budget
when the chain blocks grow 2x and 3x after the estimate was learnt, with the transport's check and without it. The process
holds about three times the budget at the peak (the parsed windows next to their JSON), so the default came down to 128 MiB
(two indexers on one small host stay near 0.5 GB each); take 256 or more on a dedicated host with a fast link.

**Measured** (`tests/tn10_capacity.rs`, read only: the follower starts 4 to 5 hours behind the TN10 sink at the same chain
block in every run, production write path, 150 s per run, default budget; the remote node above; two soak indexers
followed the same node over the same link meanwhile) [F]:

| `fetch_parallel` | run 1 (10-02 ~06:45 UTC) | run 2 (~07:25 UTC) | run 3 (~07:45 UTC, final code) |
|---|---|---|---|
| 1 | 2.22 MB/s, 1,582 tx/s, 4.4x real time | 0.82 MB/s, 582 tx/s, 1.6x | 1.21 MB/s, 867 tx/s, 2.4x |
| 2 | 2.41 MB/s, 1,697 tx/s, 4.8x | | |
| 4 | **3.85 MB/s, 2,709 tx/s, 7.5x** | 1.88 MB/s, 1,335 tx/s, 3.7x | 2.79 MB/s, 1,977 tx/s, 5.5x |
| 8 | 3.32 MB/s, 2,280 tx/s, 6.4x | 2.94 MB/s, 2,074 tx/s, 5.8x | 2.71 MB/s, 1,905 tx/s, 5.3x |

The link changes by the hour (one connection: 2.2 then 0.8 MB/s), so compare within a run: 4 windows gave 1.7x, 2.3x and
2.3x of one, 8 gave 1.5x, 3.6x and 2.2x. The best run reached the link's own aggregate (about 4 MB/s): at 1.4 KB per accepted
transaction a remote indexer on this link follows at most about 2,700 tx/s, short of a 3,000 tx/s chain. No window timed
out. The most held ahead was 262 to 292 MB at the 256 MiB (268 MB) budget before the estimate margin was added, 267.9 MB
after it (run 3). Run 1 used a fixed 30 s window target, run 2 the scaled target without the margin, run 3 the final
code.

**Recommendations.**

* **Co-located node (loopback or LAN, the production setup):** `fetch_parallel = 2` to `4`. The link is not the limit
  there; parallel windows overlap the node's per-request work with the transfer and the indexer's commit. The indexer
  processes a realistic mix at about 100,000 tx/s on one core (below), so catch-up is bounded by the node [U: not
  measured on loopback].
* **Remote node (development, WAN):** `fetch_parallel = 4` (default) to `8`; more than 8 only adds windows that wait.
  Each extra window costs one connection on the node and up to `prefetch_max_mb / fetch_parallel` of memory. Even then a
  WAN link of a few MB/s cannot follow a 3,000 tx/s chain: give the link at least 3x the chain's byte rate (section
  *Bandwidth*).
* `prefetch_max_mb`: the default holds about 4 windows of 30 to 60 s of TN10 flood chain; raise it only with
  `fetch_parallel` above 4 on a fast link and memory to spare (about 3x the budget at the peak), lower it (64) on very
  small hosts. A smaller budget only means smaller windows (fewer chain blocks per request), not a slower link.

#### Several nodes: bodies from every node, the chain from one

One node over a WAN link is limited by its link and by its own load (on 10-04 the project's TN10 node, serving the soak's
two indexers, gave 0.11 MB/s on one connection while public TN10 nodes gave 1 to 2 MB/s each, see below). The indexer can
therefore read the transaction bodies of the parallel fetch from several nodes at once while one node, the **primary**,
stays the authority for the selected chain (`rpc::multi`):

* everything the follower decides on comes from the primary: the cursor's position, the chain hashes the windows are
  planned on, every single step near the sink, every reorg. The other nodes only ever serve windows `(start, end]` of a
  chain the primary planned;
* a window goes to the node with a free connection that delivered the most bytes per second lately (a node not measured
  yet counts as fast; a node below a quarter of the best rate gets windows only when no faster one can take it, since in
  chain order a slow window holds up every window behind it; an idle node is measured again after five minutes);
* a window from another node is asked for at `Full` verbosity (the whole header and every transaction field, about 10 %
  more bytes than `High`) and **checked before the follower sees it** (`rpc::verify`), against the primary's acceptance
  data for the same start (`getVirtualChainFromBlock` with transaction ids, bounded to the window like the VSPC request,
  about 4 % of the bodies' bytes, fetched from the primary at the same time on connections of its own):
  * its chain blocks are the primary's, with no removed block (otherwise the node is behind or on another side of a reorg:
    *out of sync*, set aside for 10 s);
  * every header hashes to the block hash it was asked for (DAA score, blue score and timestamp are the real ones);
  * every chain block accepted exactly the transactions the primary reports, in the same order;
  * every transaction hashes to its id (outpoints, outputs with covenant bindings, payload, version, lock time);
* two parts of a transaction are outside every hash: its signature scripts and the spent outputs the node attaches to its
  inputs. The indexer reads both for the transactions it tracks, so before a window from another node is applied, every
  chain block holding a transaction that can matter to KOB is fetched from the primary and must agree with it in
  everything the indexer reads (`indexer::trust`). A transaction can matter when it holds a KOB1 placement record whose
  output carries the record's order script under a covenant binding, an input spends an output the store tracks (or an output of such a transaction earlier in the window), or an
  output carries the binding of a token some order trades or the allowlist tracks: all decided by the hashed parts and
  the store, never by what the other node says alone. On TN10 that is a few percent of the chain blocks;
* a node that contradicts a hash or the primary is **dropped** until the process restarts (logged as an error, `lies` in
  its health); its window goes to the next node. A node that fails a window otherwise (transport, timeout, it does not know
  the window yet) backs off (5 s, doubling to 80 s) and the window goes to the next node, the primary last. A window that
  is late on a node is asked of another node too, and a node that keeps being late or failing is benched for bodies (Part
  C, *Node*, *A slow or flaky body node*);
* transactions of the executor (the matcher, the keepers) are submitted to every node that takes submissions at once; the
  first node that takes one answers, the others go on for propagation. When none takes it, the primary's rejection counts
  (it decides double spends and missing inputs), unless the primary failed on the wire and another node gave a verdict.
  A node that already holds the transaction keeps it pending at its first submission, but when a pending transaction is
  checked again the primary's double spend or missing input drops it, so a stalled node holding a losing copy cannot keep
  its funding coin reserved forever. The x402 facilitator still submits to the primary only.
* **A bad extra node costs the matcher at most one wait of 3 s per minute.** A submission, the re-check of a pending
  transaction, a mempool lookup, the fee estimate and the clock check wait for the nodes other than the primary for at
  most 3 s (`EXTRA_NODE_WAIT`, not configurable, and not `rpc_timeout_secs`); then the primary's answer decides. When
  the primary's answer settles the call (it took the transaction or already holds it; at a re-check its double spend or
  missing input), nobody else is waited for. One call of an extra node slower than 1 s, a missed wait, or 4 open calls
  end the node's good standing: its calls still go out, but nobody waits for them until they were all fast (1 s at most)
  for 60 s, and at least 3 of them. So a slow or flapping extra node costs at most 3 s per 60 s, and a tick at most 3 s
  per extra node. A node with an alarm (it hangs, lags, is not synced, ...: `NODE ALARM`, state `cut`) gets no call
  from the matcher at all until the alarm ends. No load is added: a hanging node gets at most 4 open calls. While an extra node is left out you lose its
  broadcast, its "already known" over the primary's double spend at a first submission (the order backs off instead),
  its vote in the fee estimate and the clock check, and early release of retired transactions (a mempool lookup that
  cannot ask every node is unsure, so the transaction is held until its hold ends). The chain cross-check of a resolver
  pair is a separate path and does not change.

What a lying node can still do: hide a token transfer of a token nobody trades sent to an order id (a "foreign stray", which
the indexer only flags for information), and slow the indexer down until it is dropped. It cannot add, remove or alter an
accepted transaction, a chain block or anything of a transaction the indexer tracks.

Config (`rpc_url` stays the primary unless an entry says `role = "primary"`):

```toml
rpc_url = "ws://127.0.0.1:18210"   # the primary: chain authority (and a body node unless primary_fetch = false)
primary_fetch = true               # false: the primary serves windows only when no other node can (it stays the authority)
[[nodes]]
url = "wss://boson-10.kaspa.red/kaspa/testnet-10/wrpc/json"
# role = "secondary"   fetch = true   submit = true   connections = <fetch_parallel>   may_lead = <fetch>
[[nodes]]
url = "wss://alpha-10.kaspa.stream/kaspa/testnet-10/wrpc/json"
```

or on the command line `--extra-node <url>` (repeatable; or `KOB_INDEX_NODES`, comma-separated) and `--no-primary-fetch`. On `kobd --executor`
and `kobd --indexer` (and `kobd db import-orders` and `rebase`) the node itself, the primary, is `--rpc-url` (`rpc_url`, `$KOB_NODE_WRPC`,
default `resolver`) and `--extra-node` names a further one; the `--node` of earlier builds is refused there with a usage error (exit
status 2: "--node is now --extra-node for a second node; the node itself is --rpc-url (or rpc_url in kobd.toml)").
`ws://` and `wss://` (rustls, webpki roots) both work. A URL that carries a password (`wss://user:pass@host/...`) or an
API key (in its path or `?apikey=...`) belongs in the config file (readable by the service user only) or in the
environment, not in `--extra-node` / `--rpc-url`: command-line arguments are visible to every local user (`ps`). The windows in flight are `fetch_parallel` on the primary plus each other node's `connections`, sharing one
`prefetch_max_mb`. Public TN10 nodes: the Kaspa resolver (`https://<resolver>/v2/kaspa/testnet-10/tls/wrpc/borsh`, the
resolvers of rusty-kaspa's `rpc/wrpc/client/Resolvers.toml`) hands out `wss://<node>/kaspa/testnet-10/wrpc/borsh`; the same
node serves JSON at `.../wrpc/json`.

Health: `nodes` lists every node (`role`, `state` `ok` / `backoff` / `benched` / `dropped`, windows, chain blocks,
transactions, bytes, `bytes_per_sec`, timeouts, `out_of_sync`, `lies`, `dropped_reason`, `hedged`, `benched`, `bench_secs`,
`bench_reason`, `submits_ok` / `submits_failed`), plus
`untrusted_windows_total`, `untrusted_blocks_total`, `confirmed_blocks_total` (chain blocks compared with the primary's
copy) and `lies_total`; metrics `kob_indexer_node_*{node=...}`. Health, metrics and logs show a node as
`scheme://host:port` only: user name, password, path and query are left out (`/...` marks a removed path or query), so a
node's credentials never reach these public routes.

#### Processing capacity: CPU per transaction (the 3,000 tx/s benchmark)

`tests/capacity.rs` generates accepted-chain data at 10 BPS with 300 transactions per block (3,000 tx/s) and feeds it to
the processing pipeline without a network: the JSON of a `getVirtualChainFromBlockV2` response at `High` (non-KOB
transactions with exactly the field set of a captured TN10 transfer, about 1,380 B each), parsed as the client parses it,
checked and committed (`Ingest::apply_batch`: file database in WAL mode with `synchronous = FULL`, record log with
fsync). KOB traffic is real: asks placed, filled in part (4 of 10) and cancelled with the protocol builders, and x402-style
token payments of an allowlisted token whose ids the facilitator watches. 60 s of chain per run, generation not timed.
Reference host: **8 cores (16 threads), 16 GB RAM, NVMe SSD, Windows, release build**, measured on
2026-10-03 while the same host ran a TN10 node, a CPU miner and the soak (so these are lower bounds) [F]:

| mix (per block of 300) | follow the tip (5 blocks per commit) | catch up (100 blocks per commit) | CPU at 3,000 tx/s | disk writes |
|---|---|---|---|---|
| no KOB (5 % foreign covenant outputs) | 259,000 tx/s, 3.6 us/tx | 301,000 tx/s, 3.2 us/tx | 1 % of one core | block rows only |
| default: 1 placement, 1 fill, 0.5 cancel, 1 payment (1.2 % KOB) | **103,500 tx/s**, 10.2 us/tx (CPU) | **170,300 tx/s**, 6.4 us/tx | 2 to 3 % | 164 KB/s (DB 8.3 MB + log 1.5 MB per minute) |
| busy: 10, 10, 5, 5 (10 % KOB) | 21,400 tx/s, 40 us/tx | 35,800 tx/s, 30 us/tx | 9 to 12 % | 1.0 MB/s |
| KOB only: 100, 100, 50, 50 (10 s of chain) | **3,490 tx/s**, 287 us/tx | **4,290 tx/s**, 254 us/tx | 76 to 86 % | 10 to 15 MB/s |

The write path runs about 60 distinct SQL statements per KOB transaction cycle; every connection keeps 256 prepared
statements, so none is parsed and planned again. The pure work of a batch (signature-script parsing, script hashing, placement verification:
`indexer::record::precompute`, about 35 us per KOB transaction) runs on `verify_threads` threads (default: the cores, at
most 4) before the single-threaded database pass, which consults its results; `capacity.rs` checks that both paths give the
same rows. A KOB-only chain of 3,000 tx/s is followed at the tip with 1.2x headroom on one core of this (busy) PC.

Parsing costs 2.6 to 3.2 us per transaction (about 500 MB/s of JSON); a non-KOB transaction is dropped by the extractor
before any database work (no `KOB1` payload, no covenant input or output). A KOB transaction costs about **0.25 to 0.3 ms** of
one core: state derivation and its rows (the placement verification and script hashing run before, on other cores), in
no single dominant step. The database pass is single-threaded: its ceiling is about 3,500 KOB tx/s at the tip and 4,300
while catching up on this host; at 10 % KOB a 3,000 tx/s chain is followed with 7x headroom at the tip.
Memory: 32 MB peak at the tip, about 200 MB while committing 100-block windows (one 40 MB response parsed).

The per-order queries go through the order's own events, never the market index `order_events (kind, token, ts)` (a
unit test pins their query plans; through the market index the fill sum of `refresh_order_state` grew with the chain, from
0.5 ms to 2.9 ms per KOB transaction over 60 s of the busy mix), and the writer keeps 64 MiB of page cache: the busy mix
runs at 14,600 to 20,300 tx/s after 60 s.

**Per tx/s of chain load**, at `High`: **1.4 KB/s of link** (1,400 to 1,454 B per accepted transaction on TN10 on 10-02),
**3 to 10 us of one core** for a realistic mix plus **0.25 to 0.3 ms per KOB transaction**, and about 1 KB of disk per KOB
transaction (record log plus rows; non-KOB transactions write nothing but the per-block row). At 3,000 tx/s: 4.2 MB/s
(34 Mbit/s) of link and 3 to 4 % of one core for the default mix.

### 4. Running it

```
kobd --indexer \
  --network testnet-10 --rpc-url ws://127.0.0.1:18210 \
  --data-dir /var/lib/kob-index --tokens /etc/kob/tokens.json \
  --listen 127.0.0.1:8090
```

The network is never implied by the reference build of the executor: `--network` (or `network` in the file, or `$KOB_NETWORK`) is required
there, for every executor command that talks to a node (`--indexer`, `--executor`, `match`, `keep`, the facilitator's `network`). The command line `kob`
(`kob recover`, `kob token create`, the trading commands `kob place`, `replace`, `cancel`, `sweep`, `refund`, `take`, `send`, `merge`, the
views `kob book`, `orders`, `balances` and `kob watch`) defaults to mainnet like kaspad and takes `--testnet` / `--netsuffix=10` / `--network testnet-10`; its
plans and confirmations name the network and the node must run it. A deployment build (`--features deploy-mainnet` or `deploy-tn10`) implies its own network
and refuses another. `--rpc-url` (`rpc_url`) of `--indexer`, `--executor` and `kobd withdraw` defaults to `resolver`: the
public Kaspa nodes of that network as a cross-checked pair (Part C, *Node*), never a testnet node on mainnet. An own node is
named with its URL and takes precedence (rusty-kaspa's local JSON wRPC ports: `ws://127.0.0.1:18110` on mainnet,
`ws://127.0.0.1:18210` on testnet-10). The stand-alone tools `match`, `keep` and `kobd x402` still default to the local
node's port.

**Secrets in URLs.** Command-line arguments are visible to every local user (`ps`, `/proc/<pid>/cmdline`), so a node URL
that carries a password (`wss://user:pass@host/...`) or an API key (in its path or `?apikey=...`) never goes in a flag.
Every flag that takes one has an alternative: `--rpc-url` of `--indexer`, `--executor`, `match` and `keep` is also `$KOB_NODE_WRPC`
(and `rpc_url` in the indexer's `--config` file); the indexer's `--extra-node` is also `$KOB_INDEX_NODES` (comma-separated) or
`[[nodes]]` in that file; the facilitator's `--node` (`kobd x402`) is also `$KOB_NODE_WRPC` or `node` in its
`--config` file (itself also `$KOB_X402_CONFIG`); `--node` of `kob recover`, `kob token create` and the trading
commands is also `$KOB_NODE_WRPC`, their `--indexer` also `$KOB_INDEXER_URL`, and `kob recover`, `kob token create` and the trading commands (`kob place`, `cancel`, `sweep`, `take`, ...) take their signing key only from a file
(`--key-file PATH`) or the environment (`--key-env NAME`, else `$KOB_KEY`); `--key` was removed (every command refuses it with a usage error, exit 2), because a raw hex key given on a command line is visible in the process list and the shell history: use the file or the variable (`crates/kob-cli/README.md`). A flag wins over its variable, the variable over the file. Keep the file readable by the service user
only and put the variable in a root-owned `EnvironmentFile=` (mode 0600). Logs, error messages, the
health and metrics routes and `kob recover`'s report show a node as `scheme://host[:port]` only (`/...` marks a removed
path or query): user name, password, path, query and fragment are never printed.

`--config file.toml` holds the same settings (flags override the file). Every key is optional (`network` on the reference
build aside, above); an unknown key (a misspelt one included) is refused at start (`unknown field`), except the retired
`[receipts]` table, which is ignored with a warning:

```toml
network = "testnet-10"
rpc_url = "ws://127.0.0.1:18210"
data_dir = "/var/lib/kob-index"
start = "pruning_point"          # or "sink", or { hash = "<chain block hash>" }; the file takes pruning_point, --start takes pruning-point (or pruning_point)
fast_start = false               # `kobd --executor`, empty data dir: trade at once on a tip store, index the history meanwhile; A.1.1
lean = false                     # keep the live book and lean_retention_days of closed orders, no record log, a shrinking file; A.1.2
lean_retention_days = 30         # lean: days a closed order (and its fills and events) stays readable
lean_max_db_mb = 500             # lean: above this size the oldest closed orders go first (0: no cap)
archive_pruning = false          # default: keep every row. true (opt-in, lean = false): delete the final spent UTXO rows of closed orders, final amends, old spent holdings; Storage policy
spent_holdings_retention_days = 30 # archive_pruning = true only: days a spent token holding stays (GET /v1/token-utxos?spent=true)
poll_interval_ms = 500
rpc_timeout_secs = 180
fetch_parallel = 4               # VSPC windows fetched at once while far behind (1: one at a time); section 3, *Parallel fetch*
primary_fetch = true             # with [[nodes]]: the primary (rpc_url) serves windows too; section 3, *Several nodes*
verify_threads = 0               # threads of the pure per-batch work before the single database pass (0: cores, at most 4)
prefetch_max_mb = 128            # memory budget (hard) of the windows held ahead of the cursor; the process holds ~3x at the peak
max_lag_secs = 30                # `kobd --executor` plans while the store is caught up or at most this many seconds behind (0: only caught up); A.1
verify_live_orders_min_lag_secs = 10  # `kobd --executor` asks the node which listed orders it still holds only while the store is this many seconds behind (0: every tick); A.1
settle_depth_daa = 100           # "settled" = accepted + N DAA (about 10 s at 10 BPS)
reorg_window_hours = 12          # chain-block rows older than this are deleted (consensus finality)
checkpoint_secs = 3600           # log an otherwise empty batch when the cursor moved this far
declaration_window_hours = 72    # a KCC-23 preparation no genesis spent is kept this long (docs/spec/token-metadata.md)
tokens_path = "/etc/kob/tokens.json"
log_file = "/var/log/kob/executor.log"  # also write a rotated copy of the log here (relative: from this file's directory); absent: the console only
log_max_mb = 10                  # rotate the log file at this size (0: never)
log_files = 5                    # rotated files kept (0: start over when full)

[rules]                          # listing policy
require_allowlist = true
min_order_value_sompi = 100000000  # 1 KAS: an order's amount at its quote (a bid: its escrow)
max_expiry_span_daa = 77760000   # 90 days at 10 BPS
expiry_slack_daa = 864000

[records]                        # the permanent record log (formerly [rawlog], still accepted)
enabled = true
segment_bytes = 268435456

[api]
listen = "127.0.0.1:8090"               # behind a reverse proxy on this host (A.3)
trusted_proxies = ["127.0.0.1"]         # that proxy: the address it connects from
client_ip_header = "x-forwarded-for"    # or "cf-connecting-ip", "x-real-ip"
metrics = true                          # serve GET /v1/metrics; false: the route answers 404 (below)
[api.rate_limit]
per_ip_rps = 20.0
per_ip_burst = 60
global_rps = 500.0
global_burst = 1000
```

**Metrics on a public listener.** `GET /v1/metrics` (the follower's state in the Prometheus text format) is part of `/v1/`: a proxy
or tunnel that passes `/v1/` publishes it, with the node hosts the indexer uses (`kob_indexer_node_*{node="..."}`), as `/v1/health`
publishes them in `nodes[].node`. Nothing in the app reads it. A host the public reaches whose operator scrapes nothing sets
`metrics = false` in `[api]` (the route is then not served: 404), or blocks `/v1/metrics` at the proxy (Cloudflare: a WAF custom
rule or a tunnel ingress rule, `docs/ops/chart-server.md` section 2). Metrics for a local Prometheus come from `--metrics-file` (C,
*Monitoring*) or from the loopback listener.

**Behind a reverse proxy.** The per-client limits (`rate_limit`, `max_connections_per_ip`, `max_ws_per_ip`) key a client
by the address it connects from; a proxy's forwarded-client header is believed only from `trusted_proxies`. With a proxy
on the same host and `listen` on loopback, list the loopback address (`["127.0.0.1"]`, `["::1"]`), or every client arrives
as 127.0.0.1 and all of them share one client's limits. A proxy or CDN elsewhere: `listen` on the address it reaches and
its egress ranges in `trusted_proxies` (only those ranges, never a whole private network the proxy is not in). The indexer
warns at start when it listens on an address other hosts can reach (not loopback) with no trusted proxy. A loopback
listener without one is not warned about: it is the default (and what `kobd setup` writes), where only this host's
own programs connect and one shared set of limits is right; with a proxy in front of it, list the proxy as above.

Flags of note: `--reorg-window-hours` (default 12, consensus finality), `--no-record-log` (disables
the permanent record log: then a lost or outdated database can only be rebuilt from what the node
still retains; not recommended). `kobd --indexer` follows and serves (the indexer alone); the database tools are `kobd db replay`, `export-orders`,
`export-book` (the matcher's `--book-file` snapshot), `import-orders`, `rebase`, `migrate`; the logo reports are `kobd logo-reports`.
`kobd --executor` (Part A) embeds this indexer together with the matcher and the keepers and takes
the same options.

**KAS price in USD (`[api] usd_price`, `--usd-price`, `KOB_USD_PRICE=1`).** The web app can show values in approximate US dollars (Settings, Display currency). The browser asks only this
indexer for the price, never a price site, so the page's CSP stays closed: with the option on, `GET /v1/price/kas-usd` serves `{usd, at, source}` (docs/api-reference.md, 3.22). Off by
default: the route is `404` and this process makes no call to any third party. On, it asks CoinGecko and four exchanges' public tickers (HTTPS, no key) at most once a minute and only while
a viewer has USD selected, backs off an upstream that fails (twice as long each time, up to 10 minutes) and keeps serving the last good value with its time (the web app stops using one
older than 10 minutes). Turn it on in `kobd.toml` (`[api]`, `usd_price = true`), with the flag, or with `KOB_USD_PRICE=1`, and restart; a CDN in front keeps the answer for a minute
(ops/chart-server.md).

**Token-logo reports (`[logo_reports]`, `logo-reports`).** KOB shows a token's logo straight from the address its creator gave, in
the viewer's browser, and keeps no image. With `[logo_reports] enabled = true` this server also takes reports of such logos and
serves the list of hidden ones (`POST /v1/logo-reports`, `GET /v1/logo-blocklist`; the keys are in docs/api-reference.md, section 6, the routes
in 3.19 and 3.20). The first report of a token hides its logo at once; you review it. At most `max_pending` (default 20) logos stay
hidden unreviewed: past that, new reports that would hide another are refused until you `restore` or `hide` some, so review them:

```
kobd logo-reports --config kobd.toml list              # hidden ones not yet reviewed first (add --json)
kobd logo-reports --config kobd.toml restore <covenant id>         # shown again; new reports only recorded for cooldown_secs
kobd logo-reports --config kobd.toml hide <covenant id>            # hidden for good (restore --force undoes it)
kobd logo-reports --config kobd.toml export > logo-reports.json         # before a `kobd db replay` ...
kobd logo-reports --config kobd.toml import logo-reports.json           # ... and after it (an empty store only)
```

These open the database next to a running executor (a short write, like the API's own; no lock, and there is no administrative route
on the network). With `[logo_votes] enabled = true` wallets can also vote on logos (`POST` and `GET /v1/logo-votes`, api-reference
3.19b, docs/design/logo-votes.md): a signed message, no fee, one vote per wallet a day; the web app hides a logo by default once 3 or
more voted it to a net -1. Votes never hide anything in the report list, and the export above carries them. The reports and the list live in the indexer's database but are not derived from the chain: `kobd db replay` builds a
new database without them. GitHub Issue reports reach the same list when the repository variable `KOB_LOGO_REPORT_URL` is the
address of `POST /v1/logo-reports` of the public server.

Fresh database: it starts at `start` (default: the node's pruning point, i.e. everything the node
still retains). `--start sink` skips history (only new orders, plus imports): this is the **fast route** of an index-only host, which
follows the chain within a second of the start (`kobd --indexer` has no `fast_start`; A.1.1). Such a store (and one moved
past unread chain by a gap or a rebase) is not complete for good: `/v1/health` reports `book_complete: false` and
`history_from_daa` (where its history begins, in DAA; 0 until the start block's score is known), the status line says "history from
about N ago (older orders are not in this store)", and `kob_indexer_book_complete` is 0; a store rebuilt by `kobd db replay` from
the record log does not carry the marker (the log holds what the store read). **Catching up**: while the state is
`catching_up`, `/v1/health` carries `catch_up` (`rate_daa_per_sec`, the DAA of chain indexed per second of wall time over the
last minute, the chain itself moves at 10; `eta_seconds`, absent while the lag does not shrink) and the status line adds
"indexing 15x chain speed, caught up in about 2 h 24 min" (or "catch-up time: estimating" for the first seconds). Measured on
testnet-10 over the Kaspa resolver nodes: 36 h of lag at the start, about 14.6 s of chain per second, about 2.4 h to follow, about
54 MB of store per 1.4 h of history (about 1.4 GB for the 36 h). The Indexer (`kobd --indexer`, follow and serve) also refuses, with a
message, a configuration whose `[launch]` table sets `key_file`, `pause_file` or `x402_config` (options of the Executor), as the
launcher does. Run it under systemd
with `Restart=on-failure`; state is durable across restarts. The template versions are the ones
`kob-protocol` pins (there is no template directory any more).

#### Token allowlist

`--tokens registry/tokens.json` (a `deploy-mainnet` build without `--tokens` uses the registry it embeds and pins, A.3). The file is either the token registry itself (`schema_version` +
`templates`; it is validated by `kob_protocol::registry` and every token entry enters the list, with its
template hash, family, extension commitment and `decimals`: facts, not a listing decision) or a bare array / `{"tokens": [...]}` with
snake_case or camelCase keys, where only the covenant id is mandatory. Optional `templateHash`,
`extensionCommitment`, `family` and `decimals` tighten the rule for that token (an unknown or misspelt key is refused at startup, so a pin is never dropped silently). The per-token judgements of older files (a registry token's `status`, `official` and `warning`, a list entry's `official`) are read and ignored, so an operator's file of the earlier shape keeps loading and lists exactly what it would list without them.

**Supported programs, open tokens.** A registry document also carries the program allowlist (its `reviewed` templates: the
token programs this build supports for trading; `registry/README.md`). With one loaded, the list is OPEN: every order whose token
program (template hash and family) is a supported one is listed, whether or not its token has an entry (a lookalike ticker is
harmless: identity is the covenant id plus template hash); an order on any other program is unlisted with
`token_template_not_strict`. The registry never refuses a token for what it is: KOB makes no per-token listing decision (an operator's own `ListingRules`, such as `require_genesis_verified`, or a bare list are that operator's policy). A registry entry
adds facts: the ticker, the decimals (the standard scale, enforced only for entries that set `decimals`), the template hash and
extension commitment an order of the token must match, and the genesis record. Every token the executor lists is tracked
(custody, holdings). A bare list without templates keeps the old behaviour (only its entries are listed); without `--tokens`
nothing is listed. Third-party KCC-20-compatible programs (KaspaCom's KCC20 0.2.5) are accepted by adding their template to the
registry, never by code.

**Possibly frozen.** KOB has no freeze / seize mechanism: a token program that freezes a balance or blacklists an address just
rejects the transaction. The matcher pre-executes every transaction in the rusty-kaspa engine; when the TOKEN program rejects a
plan, the order it is attributed to (its custody input failed, or dropping it made the plan pass) is flagged in the store
(`order_flags`, per order UTXO, so the flag lapses when the order moves), left out of the books, depth and counts, and
returned with `possibly_frozen: true` and `frozen_reason` by the order endpoints. The matcher probes it again every 5
minutes; a probe that passes clears the flag. The flag is raised by the co-located matcher (`kobd --executor`), not by a
standalone `kobd --indexer`. Templates whose registry `capabilities` include `freeze`, `seize` or `blacklist` are labelled (`powers`).

**One scale per token: `scale = 10^decimals`, at most `10^9`** (`kob_protocol::defaults::default_scale`; `GET /v1/tokens`
`scale`). An order is an amount of BASE UNITS at a price in sompi per WHOLE token, `scale` base units of its token; orders of
one token are comparable only at one scale, so an order of a token whose entry has `decimals` is listed only at its standard
scale (`non_standard_scale` otherwise). Rules evaluated per order: token allowlisted, template hash, family and extension
match (for a KCC-20 token, the extension its holdings prove: `extension_not_proven` otherwise), standard scale (skipped when the entry has no `decimals`), minimum order value (`min_order_value_sompi`: the order's
amount at its quote, `quoteOf(amountLeft, price, scale)` rounded down, a conditional order at its take-profit leg; a bid, whose
quantity is its escrow, the KAS of its output: `order_value_below_minimum` otherwise), expiry at most 90 days (plus slack)
after the accepting chain block, minimum carrier (`min_carrier_sompi`, default 0: the wallet default carrier is 1 KAS,
`DEFAULT_ORDER_CARRIER`, and nothing the matcher or a keeper pays depends on it: their relay fees do not price storage mass,
a refund keeper is paid by the order's `refundTip`). The reason an order is unlisted is stored in `orders.unlisted_reason` and
returned by the API.

### 5. Read API

The reference for developers (every route and parameter, the response fields, the WebSocket messages, errors and limits) is
`docs/api.md`; this section is the operator's view. Everything under `/v1`, JSON, read only. Sompi-denominated fields and token base-unit quantities (`amount`, `amount_left`,
`filled_amount`, `initial_amount`, `min_fill`) are decimal strings (JS-safe); scales, DAA scores and counts are numbers. Prices
and tips are sompi per whole token (`scale` base units of the order's token). Every order, event and fill carries `confirmations`
(node DAA minus event DAA) and `settled` (>= `settle_depth_daa`), so consumers pick a tier:
**tentative** (any accepted event, may still reorg) or **settled** (documented depth). Facilitators
should default to settled. The mempool tier is not served by the indexer.

| Endpoint | Purpose |
|---|---|
| `GET /v1/health` | full status: the build (`version`: the crate version, the release tag without the `v`, `0.0.0` before the first release; `commit`: the git commit it was built from, `null` when the build did not set `KOB_GIT_COMMIT`; `payload_version`: the `KOB1` payload version it reads and writes; `docs/ops/release.md`, 7), follower state, cursor, node DAA, lag (`lag_daa`, `lag_seconds`), `alarms` for the 1/6/12/24 h thresholds, reorg and applied-block counters, record-log position (`records_next_n`), the minimum order value it lists (`min_order_value_sompi`, sompi as a string: the web app warns below it) |
| `GET /v1/health/ready` | 200 only when following or catching up with lag below the smallest alarm threshold (1 h; load balancers); 503 also when the node position is unknown. It is also 200 while catching up as long as the lag is under that threshold, so it is not "caught up" (that is `state = following`) |
| `GET /v1/tokens` | registry tokens plus, with a program allowlist loaded, every token of a supported program that an order placement named (listed or not): paged (`?cursor=&limit=`, at most 2000 open tokens a page, `next_cursor` and `truncated: true` while a next page exists): the registry's tokens, then the tokens the chain proves (a holding exists) by market presence (the KAS of their fillable fixed-price bids), then the other proven ones by age, then the tokens only placements name; `GET /v1/tokens/{covenant_id}` answers one token's view wherever its place is (the route for a token just created): `ticker` (empty without a registry entry), `covenant_id`, `template_hash`, `template_id`, `extension_commitment` (without an entry: the one commitment the token's order placements named, the all-zero one of the standard class included; null when they named several, or none: a pair placement whose state does not carry a token's commitment names none for it), `family`, `decimals`, `scale` (the standard scale `10^decimals`, at most `10^9`; null without an entry: clients take it from the token's orders, and the first order names it), `market_scale` (without an entry: the scale of the token's earliest listed order, open or ended (one index seek, whatever unlisted orders came before it), or, while the token has no listed order, of the earliest of its 16 oldest orders; the first order set it and it stays the market's, so a client prices new orders at it and refuses decimals of another scale; null with an entry and before any order), `genesis_verified` (registry fact, `null` when it does not say), `warnings` (derived from facts: `genesis_unverified`, `live_mint_authority`), `registry` (`source`, `sha256` of the document loaded), `powers` (program capabilities: `freeze`, `seize`, `blacklist`, `mint-authority`, ...), `open_asks`, `open_bids`, `declaration` (`true` when the indexer holds a verified KCC-23 declaration for the covenant id, served by the next endpoint; absent otherwise) |
| `GET /v1/tokens/{covenant_id}/declaration` | the token's KCC-23 metadata declaration as a launch proof (`kob_protocol::kcc23::LaunchProof`): `{"format": "kob-kcc23-proof/1", "covenantId", "preparation", "genesis"}`, each transaction in the fields its version 1 id commits to (`version`, `inputs` [`transactionId`, `index`, `sequence`], `outputs` [`value`, `scriptPublicKey` {`version`, `script`}, `covenant` {`authorizingInput`, `covenantId`} or null], `lockTime`, `subnetworkId`, `gas`, `payload`; bytes as hex, 64-bit numbers as decimal strings). The preparation's payload is `0x00` and the declaration JSON. The indexer keeps a proof only after `LaunchProof::verify` accepted it (both transaction ids and the covenant id recomputed) and a client verifies it again: an indexer can withhold a declaration, never forge one. It captures a preparation accepted with the standard version 1, lock time 0, native subnetwork and gas 0 (the fields a `High` answer leaves out) whose genesis is accepted within `declaration_window_hours` (72) of it. `404 not_found` when it holds none, `400 bad_request` for an id that is not 32 bytes of hex; one primary-key lookup on the light lane, rate cost 1 |
| `GET /v1/token-utxos?owner=&token=&spent=&limit=&cursor=` | token UTXOs of tracked tokens with proven states, by owner and / or token (section 5.1) |
| `GET /v1/token-events?token=&limit=` | token identities seen in placement records |
| `GET /v1/books/{token}?depth=&aggregate=` | asks ascending, bids descending by **price per base unit** (`price / scale`); aggregated levels (section 5.2) or per order (with `quote`, `auction`, `deadline`, `scale`, `min_fill`, `amount_left`). KAS books only: pair orders are in none, and an unarmed stop entry (if-done entry with `entryStop`) is a stop order, in no book until armed. Only orders a conforming matcher may fill at the node's DAA score are levels, as in the pair books: not one before its `activeFrom`, past its soft expiry, idle for 90 days, an IOC / FOK past its kill time, or a day order past its deadline (`matcher.md` 2.2, 2.3; they stay in `/v1/orders`, flagged `expired`, until a keeper refunds them). Resting liquidity only, as in the pair books: no IOC / FOK order (a taker in flight), a TWAP / DCA order only once its slice is due and for that slice (`maxFill`), an auction at its quote now (levels and the per-order order). `/v1/depth` and the stats' best bid and ask, depth and `open_asks` / `open_bids` read the same book |
| `GET /v1/pairs?token=` | oriented pairs (base A / quote B) with listed live pair orders, optionally those naming one token (section 5.4) |
| `GET /v1/pairs/{base}/{quote}/book?depth=` | the pair book: `direct` (`KobPair`) and `entry` (`KobIfdPair` at its limit) levels and the implied quotes of the KAS route (section 5.4) |
| `GET /v1/pairs/{base}/{quote}/candles?interval=&from=&to=&limit=` | pair candles derived from the KAS series of A and of B (never from pair fills; section 5.4) |
| `GET /v1/pairs/{base}/{quote}/fills?limit=&before=` | pair-order fills (volume, `counterparty`, `price_source: none`) and the 24 h pair volume (section 5.4) |
| `GET /v1/orders/{covenant_id}` | order terms, status, current outpoint and decoded `state`, `auction`, `quote`, `kill_daa`, `refund_due_daa`, `deadline`, `repeat`, `custody`, `strays`, parent/children, `warnings` (`genesis_unverified` unless every token it trades is `genesis_verified`, `live_mint_authority` when a genesis record of one lists a live minter, as on `GET /v1/tokens`); pair orders add `pair` (5.4) |
| `GET /v1/orders?maker=&token=&status=&limit=&cursor=` | orders of a maker or token (a pair order is listed under both its tokens), newest first, keyset paging; every filter is optional (no filter lists all orders, 50 per page by default) |
| `GET /v1/orders/{covenant_id}/events` | lifecycle events (`?limit=&after=`): `create`, `fill`, `arm`, `trail`, `rearm`, `amend`, `sweep`, `update`, `cancel`, `refund`, `kill`, `unknown`; `arm`, `trail` and the `fill` of a triggered stop carry `detail.evidence` (`input`, `order`: the evidence order's covenant id, `side` 1 ask / 2 bid, `price`: its quote) |
| `GET /v1/fills?token=&side=&limit=&before=` | recent fills |
| `GET /v1/strays?maker=&limit=` | live stray token UTXOs with the order they are stuck on |
| `GET /v1/trades/{token}?limit=&before=` | trades (the fills of one transaction on one token), newest first (section 5.3) |
| `GET /v1/candles/{token}?interval=&from=&to=&limit=` | OHLCV candles (`interval` 1m, 5m, 1h or 1d), ascending, empty buckets omitted (5.3) |
| `GET /v1/stats?since=` | activity totals of the store: orders placed, fills, traders, executors, the executors' income and network fees (schema 11), the priority tips, KAS locked in live orders; kept by triggers, a few hundred bucket rows per read (api-reference 3.21) |
| `GET /v1/stats/{token}` | 24 h last / open / high / low / change, volume, trade count, best bid / ask, spread, open orders (5.3) |
| `GET /v1/depth/{token}?levels=` | cumulative depth snapshot of the listed book, levels merged by price (5.3) |
| `GET /v1/ws` | WebSocket: subscribe to `health`, `reorg`, `fills`, `fills:<token>`, `book:<token>`, `order:<id>` (a pair order's change is a `book` notice for both its tokens); `kob watch` (crates/kob-cli/README.md) follows it from a terminal |

#### 5.0 Units and field names

Every quantity is token base units and every price and tip sompi per whole token (`scale` base units of the order's token; a
pair order's price is token B base units per whole A). Amounts are decimal strings unless noted:

| View | Fields |
|---|---|
| `GET /v1/tokens` | `scale` (number: `10^decimals`, at most `10^9`) |
| book level (`aggregate=true`) | `amount`, `amount_estimated`, `scale` (number) |
| book order (`aggregate=false`) | `tip`, `min_fill`, `scale` (number), `amount_left`, `amount_estimated` |
| order (`/v1/orders`, `/v1/orders/{id}`) | `scale` (number), `min_fill`, `tip`, `budget_rate`, `initial_amount`, `filled_amount`, `amount_left`, `amount_estimated` |
| order `repeat` | `rpt_amount`, `rearm_amount`, `rpt_price` |
| order `state` | the contract's field names (`scale`, `minFill`, `amountLeft`, `tip`, `maxFill`, `minTouch`, `rptAmount`, `rptPrice`, `prefund`, `price`, `priceEnd`, ...) |
| event (`/v1/orders/{id}/events`, `/v1/fills`) | `amount`; an amend's `detail.previous.tip` |
| WebSocket `fills` notice | `price`, `amount`, `payout` (decimal strings, like REST; `price` and `payout` are `null` when there is none; `side` and `daa` are numbers). Breaking change on testnet-10: earlier builds sent JSON numbers, which lose precision above 2^53 (supplies reach 2.9e18); a consumer reads strings (`BigInt(x)`) |
| trades, candles, stats, depth | `price_basis` = the token's standard scale (sompi per whole token), `decimals` |
| `unlisted_reason` | `non_standard_scale`, `order_value_below_minimum` (among others) |

An allowlist entry's `lot_size` and `tick` keys (older registry files) are read and ignored.

#### 5.2 Aggregated book levels

`price` is sompi per whole token, `scale` base units of the order's token. The listed orders of a token with `decimals` all
have its standard scale; a token without `decimals` may have orders of several scales, whose `price` values quote different
whole tokens. A level therefore groups by `(price, scale)`:

```json
{ "price": "250000", "amount": "11000", "amount_estimated": false, "orders": 2, "scale": 1000 }
```

(`price` and `amount`, base units summed in 128 bits, are decimal strings; `orders` and `scale` numbers; `amount_estimated` marks a
level holding a bid, whose amount is its buying power.) `price` is the orders' quote at the node's DAA score (an auction's current
price, not its limit) and a TWAP order counts its one due slice; IOC / FOK takers are never levels (section 5.4, resting liquidity). Levels are ordered exactly by the price per base unit `price / scale`
(asks ascending, bids descending; ties by `price`, then `scale`), and `depth` cuts on that order. Two levels of one price per
base unit are two rows; a client that wants one row per price merges equal `price / scale` itself. Per-order rows
(`aggregate=false`) carry `scale`, `min_fill`, `tip` and `amount_left`.

#### 5.3 Market data: trades, candles, 24 h statistics, depth

Derived from the fill events and the listed book (`indexer::market`); trades, statistics and depth at request time, candles from aggregates
kept with the fills (`indexer::candles`, below). All prices are **sompi
per `price_basis` token base units** (every response carries `price_basis`: the token's standard scale `10^decimals`, i.e. sompi per
whole token, when the registry knows its decimals, else the scale of the token's first order; and `decimals`, `null` without a
registry entry, so a client can show whole tokens), amounts are token base units, `quote` values sompi, all decimal strings;
timestamps are the chain block's unix milliseconds.

* **Trade** = every fill event of ONE transaction on ONE token. `amount` is the ask side's filled base units (the bid side's when
  no ask filled: a wallet took a resting bid directly, as swap-and-pay does), `quote` the same fills' `quoteOf(amount, price, scale)`
  rounded down per fill (a fill of another scale is converted to the basis: `price × price_basis / scale`). The
  **resting** side is the side whose orders are older (smaller DAA of its current terms: its placement, or its latest in-place amend before the fill, because an amend restarts the age; a tie goes to the asks): its volume-weighted price is the trade
  price, and `side` names the **aggressor** (`buy` when the asks rested). The two sides of a fill can quote different prices (a bid pays its all-in quote, an ask receives its own, and the crossing spread is the matcher's): each side's fill event keeps its own quote, the trade is the resting side's. `id` is the smallest fill event id of the trade (paging:
  `before`). Integer arithmetic, rounded down.
* **Candles**: bucket = `floor(ts / interval) * interval` (UTC), `o h l c volume quote_volume trades`; buckets without trades are omitted
  (clients carry the close forward). Without `from` the window is the `limit` intervals (default 500, at most 1500) ending with the
  newest trade's bucket. The candles of the four intervals are **maintained**: the table `candles` holds one row per bucket, written in the
  transaction that writes (or reverts) the fills it holds, so a chart of 500 candles is 500 rows however long the history is (soak-sized
  history of 1,000,000 fills of one token: 0.1 to 0.8 ms for every interval, against 80 ms to 1.1 s from the fills). A reorg, a replay and an
  import recompute the affected 1-minute bucket from the fills and roll it up into the 5 m, 1 h and 1 d buckets, so the rows are exactly what
  the fills say; a window that starts or ends inside a bucket reads that partial bucket from the fills. The price basis changes a trade's
  rounding, so a token's rows are tagged with the basis they were built at: while the basis differs (its decimals became known) the chart is
  read from the fills as before, and the token's next fill rebuilds its rows. A lean store keeps no aggregates (it prunes the fills).
  **Upgrade:** the first start of this build builds the rows of every token that has fills, one transaction per token (1,000,000 fills of one
  token: 1.1 s on the test machine; count on a few seconds per million on a live disk), logged as `built the candle aggregates`; an interrupted
  start resumes, and until a token's rows exist its charts are read from the fills. An earlier build opens the upgraded database and ignores the
  three tables (it does not maintain them): the next start of this build sees that the newest fill event is not the one the aggregates
  were last maintained at (`meta.candles_event`) and rebuilds all of them, so a rollback and a second upgrade never serve a stale chart.
* **Stats**: the 24 h window ends at `ts`, the newer of the newest chain block time the indexer recorded and its wall clock, so a
  quiet market's figures age out (the last price stays; a stalled follower ages out too, and `/v1/health` says it stalled); `change_24h_bps` = (last - open) / open, `open_24h` the price 24 h ago (the last trade at or before the window's start; the window's first trade only for a token with no earlier trade). `best_bid` / `best_ask` /
  `spread_bps` come from the listed book, and so does `depth_2pct_quote` (sompi worth of asks within +2 % of the mid and bids within -2 %, one scan of the live orders with the touch; `depth_2pct_bid_sompi` / `depth_2pct_ask_sompi` are its two sides, `"0"` for a missing side); any value that does not exist yet is `null`.
* **Depth**: the listed book's aggregated levels converted to the basis, equal prices merged, best first, with `cum_amount` and
  `cum_quote`; `estimated` marks bid levels whose amounts are buying-power upper bounds.

#### 5.4 Pairs: `GET /v1/pairs`, `/v1/pairs/{base}/{quote}/book`, `/candles`, `/fills`

A pair `base/quote` (two token covenant ids, hex32) is **oriented**: its pair orders are those whose base token A is `base` and
quote token B is `quote` (their prices are B base units per whole A); an order of B/A is in the B/A views, never inverted into
these (`indexer::pairs`). Every book price is `price_num / price_den` **quote base units per base base unit**, a reduced
fraction in decimal strings; amounts are **base** base units (decimal strings). Only listed live orders count: open or partially
filled, exact custodies (one live custody UTXO per custody of the state, at its amount), not flagged possibly frozen, active at
the node's DAA score, not past their refund time (expiry, 90 days idle, IOC / FOK kill) or UTC deadline.

`GET /v1/pairs/{base}/{quote}/book?depth=` (`depth` levels per side, default 20, at most `max_page_size`; `base == quote` is a
400, an unknown pair an empty book):

```json
{ "base": "<hex32>", "quote": "<hex32>", "daa_score": 123,
  "asks": [ { "source": "direct", "price_num": "1", "price_den": "1", "amount": "10000", "orders": 1 },
            { "source": "entry", "price_num": "1", "price_den": "1", "amount": "10000", "orders": 1 } ],
  "bids": [ { "source": "route", "price_num": "2601", "price_den": "1999", "amount": "3074", "orders": 2 } ] }
```

* `asks` are ways to **buy** base with quote, ascending price; `bids` ways to **sell** base for quote, descending. At one price
  the pair orders come first (`direct`, then `entry`, then `route`). `daa_score` is the DAA score the quotes are evaluated at
  (the node's, else the indexer cursor's).
* **direct**: `KobPair` orders. An ASK is an ask, a BID a bid, at its quote now (`price`, or a decaying ask's / rising bid's
  auction price at `daa_score`) divided by `scale(A)`; `amount = amountLeft`. Orders of one exact price form one level.
* **entry**: `KobIfdPair` entries resting at a limit (a limit entry, or a stop entry once armed: its auction price now); a
  sell-first entry is an ask, a buy-first one a bid; `amount = amountLeft`.
* **Left out**: every `KobCondPair` (stops, take-profits, OCO and the exits of entries) and unarmed stop entries, as the KAS
  books leave out their KAS counterparts (nothing fills a stop before its trigger; a take-profit leg is not resting liquidity).
* **Resting liquidity only** (direct and route): an **IOC / FOK** order (`tif` 1 / 2: market, IOC and FOK takers, KAS or pair)
  is a taker in flight, filled against the books or killed, never a level; a **TWAP / DCA** order (`interval` > 0) is a level
  only once its next slice is due (its UTXO `interval` DAA old), for at most one slice (`maxFill`). A taker waits for a matcher
  about the indexer's lag; as a level it crossed the pair book for that long (soak 2026-10-11, up to 6 %).
* **Listed legs only**: the live-set scans walk every open order of the store whatever the token (300,000 bids of one token
  cost 0.7 s a scan, and a route makes four scans), so a book is built only when the base token has a listed order, and its
  route levels only when the quote token has one too.
* **route**: route bids (sell base → KAS → quote) walk the base token's plain KAS bids (best first by all-in sompi per base unit,
  `(quote + tip) / scale`) against the quote token's plain KAS asks (cheapest first, all-in `(quote − tip) / scale` per quote
  unit); route asks (buy base with quote) walk the quote token's KAS bids against the base token's KAS asks (resting orders
  only, as above). Quotes are taken at
  `daa_score`. Each step pairs the current bid and ask and consumes the smaller of their KAS amounts (`floor(amount × all-in /
  scale)`, a bid's amount its buying power); its price is the ratio of the two all-in prices per base unit, its amount the base
  units that KAS buys or sells. Consecutive steps at one price merge (`orders` counts the KAS orders of the level). Indicative:
  they ignore minimum fills, per-fill rounding, fees, token slot limits and the matcher's profit rule.
* **Rounding**: prices are exact reduced fractions whenever both terms fit in 64 bits; otherwise they are rounded to terms that
  do, **down for bids and up for asks**. Route amounts are floored. Integer arithmetic throughout.

`GET /v1/pairs?token=` returns a JSON **array**, one entry per oriented pair with at least one listed live pair order (exact
custodies, active, not due for a refund), optionally only pairs naming `token` as base or quote, sorted by (base, quote):

```json
[ { "base": "<hex32>", "quote": "<hex32>", "direct_asks": 1, "direct_bids": 0, "entry_asks": 0, "entry_bids": 1, "conditionals": 2 } ]
```

(`direct_asks` / `direct_bids`: live `KobPair` ASKs / BIDs; `entry_asks` / `entry_bids`: sell-first / buy-first `KobIfdPair`
entries; `conditionals`: live `KobCondPair` orders.)

`GET /v1/pairs/{base}/{quote}/candles?interval=&from=&to=&limit=` (`interval` 1m, 5m, 1h, 1d; `limit` default 500, at most 1 500):
pair candles **derived from the two KAS series** (the founder price rule: a pair fill never makes a price). For every bucket in
which A or B traded in KAS (5.3 candles, prices per each token's `price_basis`): `o` = open(A) / open(B), `c` = close(A) /
close(B), `h` = high(A) / low(B) and `l` = low(A) / high(B) (the bounds of the implied rate the two series allow in the bucket,
not observed trades). A side without a KAS trade in the bucket carries its last close forward (also from before the window;
`a_traded` / `b_traded` say which side traded); buckets before both tokens have a KAS price are omitted. Without `from`, the
window is the `limit` intervals ending with the bucket of the newest KAS trade of either token. Each rate is

```json
{ "value": "2153", "num": "28000", "den": "13" }
```

**B base units per `price_basis` base units of A** (`pa × basis(B) / pb` for A's KAS price `pa` per `basis(A)` and B's `pb` per
`basis(B)`): `num / den` the exact reduced fraction, `value` its floor (rounded down). The view carries `price_basis` (A's),
`quote_price_basis` (B's), both tokens' `decimals`, `price_source: "kas_books"` and per candle the pair volume of the bucket
(`pair_volume_a`, `pair_volume_b`: base units of A and B of the pair fills, `pair_fills`: the transactions; each transaction once, so a
netting fill, which both its orders record, counts once: per transaction the larger of its ask and bid sides).

`GET /v1/pairs/{base}/{quote}/fills?limit=&before=` (`limit` default 50, at most `max_page_size`; `before` a fill id): the pair
fills of the pair, newest first, `next_cursor` for the next page, and `volume_24h` (`amount_a`, `amount_b`, `fills`: each transaction once, as the candles, over the
24 h ending at the newer of the newest chain block time the indexer knows and its wall clock):

```json
{ "id": 7, "txid": "<hex32>", "ts": 1790000000000, "daa": 123, "order": "<hex32>", "contract": "KobPair", "side": "ask",
  "amount_a": "4000", "amount_b": "4000", "price": "1000", "price_num": "1", "price_den": "1", "a_scale": 1000,
  "tip_kas": "40000", "counterparty": "route", "price_source": "none", "confirmations": 12, "settled": false }
```

A pair order's `GET /v1/orders/{id}` view: `token` is A, `side` 1 (ask) or 2 (bid), `in_book` false, `price` / `quote` null,
`custody` the first custody (`ok` only when every custody is exact), `strays` of both tokens (`foreign` false), and

```json
"pair": { "base": "<A>", "quote": "<B>", "base_family": "kcc20", "quote_family": "kron",
          "base_template_hash": "<hex32>", "quote_template_hash": "<hex32>", "base_scale": 1000, "quote_scale": 1000,
          "side": "ask", "price": "1000", "price_num": "1", "price_den": "1", "stop_price": "1100", "quote_now": "1000",
          "amount_left": "6000", "prefund": "200", "delivery_carrier": "100000000",
          "custodies": [ { "token": "<A>", "role": "base", "expected_amount": "6000", "utxo": { ... }, "ok": true },
                         { "token": "<B>", "role": "quote", "expected_amount": "1209", "utxo": { ... }, "ok": true } ] }
```

(`price` is B base units per whole A: a `KobPair`'s price (a decay's start), a `KobIfdPair`'s limit, a `KobCondPair`'s take-profit
/ limit leg (null without one); `stop_price` a conditional's stop or an entry's `entryStop` (absent otherwise); `quote_now` the
auction price now, else `price`; `prefund` a sell-first entry's B prefund per whole A; `custodies` the custodies of the current
state in record order, `utxo` / `ok` on single-order lookups and the live orders of a `maker=` list; `amount_left` and
`custodies` are empty once closed. The order's `auction` kinds are `pair_decay`, `pair_rise`, `pair_stop`, `pair_entry`, prices in B
per whole A.)

#### 5.1 `GET /v1/token-utxos`: token holdings

Query: `owner` is a 32-byte x-only public key **or** covenant id in hex (an order id lists its custody and strays), or a Kaspa
P2PK address (a script-hash address is a 400); `token` is the token's covenant id (hex32). At least one of the two is required
(400 otherwise). `spent=false` (default) lists live UTXOs, `spent=true` also the spent ones. `limit` (default 100, at most
`max_page_size`) and `cursor` (the previous `next_cursor`) page oldest first. Response `{"items": [...], "next_cursor": null | "<cursor>"}`.

One item (the leading fields are those of the custody / stray token UTXO views, the rest is added):

```json
{ "txid": "<hex32>", "index": 1, "token": "<token covenant id hex32>", "family": "kcc20",
  "program": "KCC20Ref", "template_hash": "<hex32>",
  "owner": "<hex32>", "owner_kind": 0,
  "amount": "300", "value": "1000000000", "role": "owned",
  "state": { "amount": "300", "owner": "<hex32>", "owner_scheme": 0, "borrow_scheme": 0,
             "borrow_guard": "<hex32>", "extension_commitment": "<hex32>" },
  "state_hex": "<112 bytes hex>",
  "created_daa": 123456, "spent": false, "spent_txid": null, "confirmations": 12, "settled": false }
```

* `family` is `kcc20` or `kron`; `program` is the token program template (`KCC20Ref`, `KCC20Ref_8x8`, `KronToken2433`,
  `KronToken2732`, ...), the argument of kob-wasm's `tokenScriptPublicKey` and of the builders' token requests.
* `owner_kind`: KCC-20 `owner_scheme` (0 key, 4 covenant id); KRON `id_type` (0 key, 1 script hash, 2 covenant id, 3 address
  presence). A key-owned UTXO the builders can spend is KCC-20 kind 0 or KRON kind 3. The query matches the 32-byte owner
  whatever the kind, so filter on `owner_kind` when spending.
* `state` is the token state JSON exactly as `kob_protocol::state::TokenState` serialises it (KCC-20: the fields above; KRON:
  `{"owner","id_type","amount","is_minter"}`), the shape kob-wasm's builders take back in `tokens[].state`; `amount` and
  `value` are decimal strings, `state_hex` is the state span (112 bytes KCC-20, 46 bytes KRON).
* `role`: `owned` (any holder that is not a KOB order), `custody` or `stray` (owned by an order id, as in `custody` /
  `strays` of `GET /v1/orders/{id}`).
* A burned output is not listed (never stored): a KCC-20 state of owner scheme 3 at the burn owner the transaction's kUSDT
  redemption payload names for that output (`kob_protocol::kusdt::is_burned`; its owner is the hash of a script that starts
  with `OP_RETURN`, so the tokens can never move). Decided when the transaction is extracted: an output an older build wrote to
  the record log stays `owned` (a replay reads the log, not the transaction).

**What is indexed, and why it can be trusted.** A token output is a P2SH output: its script hash commits to the whole state, so
the state is not readable from the output. It is read from the transaction that *created* it (the KCC-20 transfer leader's
`next_states`; the columns of a KRON token input, which every input of the token carries; the `recipient_state` of a
public-mint app's `PublicMint::mint` / `TokenSeed::create`) and kept only if the P2SH of that state under the pinned token
program equals the output's script public key (the same proof custody and strays already use). Every token of a pinned
program is tracked, listed or not and traded by an order or not (tokens received from another trading app, a launchpad or a
bridge): the allowlist decides what is listed, not what a wallet holds. An output of a program this build does not pin,
or of a look-alike template, proves nothing and is not kept; `program` says which pinned program it is (a consumer marks
the programs whose profile is not `reviewed`). A transaction that creates such an output, or spends a tracked one, is a relevant transaction
and is written to the record log; a rebuild by `kobd db replay` reproduces the holdings. Reorgs revert them like every
other row (created rows deleted, spent rows live again).

**Limits (answers are never guessed):**

* **Genesis outputs of a KOB creation are listed; those of an older one and of other issuers are not.** The outputs of an issuance
  transaction have no leader (no transfer's `next_states`): no transaction reveals their state until they are spent, and the spend
  is the moment they stop being unspent. A genesis built by KOB (the web app's Create token page, `kob token create`) therefore names
  the states of its outputs in its own payload (`KOBG` | version 1 | count | length-prefixed state spans, `docs/spec/token-metadata.md`
  section 3, `kob_protocol::genesis_states`): the indexer keeps each state whose P2SH under a pinned program is the output's script
  public key (the same proof as every other holding), so the issuer's wallet in any browser, and the CLI, find the issued outputs from
  the block of the genesis (the covenant id does not commit to the payload; an indexer started after the genesis needs a rebuild from
  an earlier `--start` to see it). The same holds, still unlisted, for any output whose creating transaction did not reveal its state
  (a genesis made before this payload existed, another issuer's genesis, a token program the indexer does not pin, an unrecognised
  leader). For an older KOB creation the web app keeps its local tracker for the issuer's own genesis outputs, and **Settings, Token
  tracker, Find a token you created earlier** finds them again from the token and the amount the creation gave the key (the node
  confirms the output); the tracker's export is the backup, see `docs/spec/token-metadata.md` section 3, *What the issuer must keep*.
* Tokens sent before the indexer started (`--start sink`, or blocks older than its start) are unknown until they move; so
  are holdings created while an older build tracked only allowlisted / traded tokens (they are not in the record log, so
  `kobd db replay` cannot add them; a fresh sync from an earlier `--start` on a node that still has those blocks can). The
  holder makes them visible by sending them to themselves. The UTXO set cannot be scanned for them: the address commits to
  the whole state, amount included, so neither the node nor the indexer can read a holding from the output alone.
* A holding is listed once its transaction is in a chain block the indexer applied (`confirmations` and `settled` say how
  deep); the mempool is not served. Spent-ness is exact only for spends the indexer saw: a holding spent
  inside a gap (section 7.4) stays listed as live (only the custody rows of closed orders are marked spent), and a stale
  row can never be corrected by a rebuild. Consumers must therefore check a UTXO against the node before spending it (the web
  app verifies every candidate on the node); an indexer answer is a lead, not a lock.
* Volume: every transfer of a token of a pinned program becomes a record (about 1 KB), so the log grows with the token
  traffic of the network, not only with KOB's.

Order status: `open`, `partial`, `filled`, `cancelled`, `refunded`, `killed` (IOC / FOK: the
unfilled rest returned, by the same transaction or by a keeper), `closed` (spent by something the
indexer could not classify, or closed by gap reconciliation). `expired: true` marks an open order
past `expiry_daa` whose refund is pending. A repeating entry that sold out stays `partial` with
`amount_left: "0"` until it is refunded (`close`) or cancelled.

#### 5.5 What a read costs

The store keeps every order ever placed (295,000 after the first weeks of the TN10 soak); a few hundred of them are live.
Every read the API, the matcher and the keepers repeat is bounded by the live set or by the page asked for, not by the
history:

| Read | Read through | Grows with |
|---|---|---|
| books, depth, the stats' best bid / ask and open counts, the `/v1/tokens` counts, pair books, `/v1/pairs`, the matcher's and keepers' book | `order_state_status` (`open`, `partial`: an order has a current UTXO exactly then), joined to the orders (`reads::LIVE_FROM`: `order_state` first, `CROSS JOIN` keeps that order; joined the other way, the planner read every order of the token (`orders_book`) or of the whole history to find them: 0.2 to 2 s per read on a store of 300,000 orders) | the live orders |
| `/v1/orders?token=` | `orders_token_genesis` and `orders_quote_genesis` in `(genesis_block, covenant_id)` order, merged (a pair order is listed under both its tokens) | the page |
| `/v1/orders?maker=` | `orders_maker_genesis` | the page |
| `/v1/orders` with no filter (newest first, the default ordering; `limit` 50, at most `max_page_size`) | `orders_genesis_page` `(genesis_block, covenant_id)`: the index is the whole sort order, so a page is read in order and stops at its end, however many orders share a genesis block (with the plain `(genesis_block)` index of earlier builds SQLite sorted every order of the newest block: 504 after 10 s on a 770,000-order store when most of them shared one block) | the page |
| `/v1/orders` with `status=active`, `open`, `partial` (or any status few orders have: `n² <= (limit + 1) × orders`) | the orders of that status, sorted | the live orders |
| the open part of `/v1/tokens` | `orders_listed_tokens`, one seek per distinct (token, program, family) of the listed orders (a loose index scan: a row-value `>` seek steps over every duplicate, 0.7 s on 700,000 orders) | the tokens |
| `/v1/token-utxos` (`spent=false`) | `token_holdings_live_owner` / `token_holdings_live_token` (indexes of the unspent rows only; `token_holdings_owner` on (owner, token) also holds every spent row of the pair, and reading it took 22,000 rows for 10 on the TN10 soak) | the page |
| `/v1/health` counters | `counters`, kept by triggers in the transaction of every write (batch, revert, replay, import) | nothing |

Still more than a page: the 24 h
statistics read the fills of the last day (at most 20,000); `/v1/token-utxos?spent=true` and `/v1/orders?maker=&token=`
read every row of that owner or maker that the filter does not take (a page is found among them, in order); a status with
many orders filtered to a maker or token that has none of them reads that maker's or token's orders.

**Measured** on a copy of the TN10 soak indexer (1.6 GB: 295,000 orders, 816,000 events, 270,000 fills, 320 live orders),
release build, warm cache, best of three; every answer compared byte for byte with the earlier build's:

| Read | Before | After |
|---|---|---|
| `/v1/orders?token=` (any page) | 0.6 to 1.0 s | 4 ms |
| `/v1/orders?token=&status=active` | 851 ms | 17 ms |
| `/v1/orders?status=cancelled` (first page) | 1.2 s | 7 ms |
| `/v1/orders?maker=` (first page) | 670 ms | 7 ms |
| `/v1/orders?maker=&token=&status=active` | 207 ms | 9 ms |
| `/v1/books/{token}` (levels / orders) | 240 to 350 ms | 8 to 14 ms |
| `/v1/depth/{token}` | 255 to 316 ms | 8 to 10 ms |
| `/v1/stats/{token}` | 0.66 to 1.0 s | 62 to 70 ms (the 24 h fills) |
| `/v1/tokens` | 1.49 s | 54 ms |
| `/v1/health` counters | 270 to 360 ms | 0.06 ms |
| `/v1/token-utxos?owner=&token=` (unspent) | 81 ms | 0.4 ms |
| `/v1/token-utxos?token=` (unspent, every owner) | 917 ms | 2.4 ms |
| `/v1/pairs/{base}/{quote}/book` | 1.47 s | 28 ms |
| the matcher's book (`book::snapshot`, every tick) | 3.0 s | 47 ms |
| the operator's own tokens (maintenance, every tick) | 350 ms | 0.4 ms |
| `/v1/candles/{token}` (500 hourly or daily candles: 65,000 fills) | 0.55 to 0.8 s | the same |

**Candles** were a read of the window's fills (0.55 to 0.8 s for 500 hourly candles at 65,000 fills, 1 to 3 s at the soak's 980,000
fills, a 504 on a slow executor). They are now rows of the maintained table `candles` (5.3): the cost of a chart does not grow with the
history, and the aggregates are checked against the fills by `indexer::candles` tests (random histories, reverts, unaligned windows, a
million fills: `KOB_CANDLE_FILLS=1000000 cargo test -p kobd --lib candles::tests::a_large -- --nocapture`).

**Response cache.** `/v1/stats`, `/v1/books`, `/v1/depth`, `/v1/tokens` and `/v1/candles` answers are kept per **data
generation** of the store (`api::cache`): the generation moves after every committed batch, revert, operator import and
possibly-frozen flag, so between two commits every client of a market gets the same body without another read. The key is
the request's parameters and, for the reads that depend on the clock, the node's DAA score and the wall-clock second, so a
kept body is byte for byte what the request would have read. Concurrent requests of one key wait for one read; a read that
fails or whose client went away is not kept. Memory: at most 1,024 bodies and 32 MiB per generation, the previous
generation's dropped; a new key past either bound evicts the least recently used bodies, so distinct parameters never
flush the hot reads. Measured through the API router on the soak copy, sixteen concurrent identical requests: 500 hourly
candles 0.61 s for all (16 distinct ones: 4.2 s), stats 71 ms, tokens 51 ms, books 4 ms (16 distinct depths: 71 ms).

**Read pool.** `api.read_pool_size` connections (default 4) serve every read; one more, the **light lane**
(`ReadPool::with_light`), serves the reads bounded by a few index lookups whatever the request (the `/v1/health` counters,
`/v1/orders/{id}` and its events), so they never queue behind the heavy ones: on the soak copy the health counters waited
0.9 s behind four 500-candle reads and 3.2 s behind sixteen, 0.3 ms on the light lane. A request whose client goes away
(the request timeout, a disconnect) stops costing its connection: a read not started yet is not run, a running statement
is interrupted (`sqlite3_interrupt`) and the connection goes back to the pool at once (before, it ran to its end, or to the
20 s watchdog).
**Per client** (R3C2-1, while the per-client rate limit is on): one client (a rate-limit key: an IPv4 address or an IPv6
prefix) has at most 1 read on the light lane and 2 on the heavy lane at once, waiting or running, and at most 32 requests in
flight (`503 overloaded` past it), so its extra reads wait on its own permits, never in a lane's queue, and a few clients
cannot hold the 256 request permits. `/v1/health` serves the store counters from memory: one light read refreshes them at
most once a second or per commit, and a request waits for it at most 250 ms, so a busy light lane delays the counters, never
the health answer. The order view reads its children and live strays in index order (`orders_parent_page`,
`token_utxos_strays_live`, created in place at the first open of a writer of this build, schema 14 unchanged) and counts
each up to 10,000. The pair candles read the pair fills of the buckets they show only (at most 200,000), and a creator
lock's proof is decoded and verified once per process (4,096 kept), so `?due=` costs a seek per row.

**WAL size.** A checkpoint can reset the write-ahead log only at a moment no read holds an older snapshot; the history-wide
reads of earlier builds overlapped without a gap and the TN10 soak's WAL grew to 785 MB. A simulation (one writer, four
readers): reads of about a second back to back grew the WAL by every commit (21 MB in 20 s), reads of milliseconds held it
at 4.2 MB (the 1,000-page auto-checkpoint). The WAL file keeps its largest size even after resets resume, so the writer sets
`journal_size_limit` to 64 MiB: the file is cut back to that at the next reset (simulated: a 15.8 MB WAL cut to 8.4 MB under
an 8 MiB limit once the long reads stopped). No periodic `wal_checkpoint(TRUNCATE)` is run: it waits for the readers and
would stall the writer for as long, and the auto-checkpoint keeps up while reads are short.

**Upgrade.** The first start of this build on an existing database builds the new indexes and counts the counters once
(`db::migrate`; the database stays schema 5): 7 s on the 1.6 GB soak copy, which grew by 56 MB. Every later start takes
about 2 s on it (it took 13 s before: a start-up backfill, `backfill_unknown_pair_extensions`, decoded every order of a
token once per token identity it checks, 25 on the copy; it now decodes the orders of the identity's own transaction first, and the
whole token only for an identity it corrects). An earlier build still opens the database: it re-creates the two indexes
this build drops (`orders_maker`, `orders_quote`, about 1 s each), and the triggers keep the counters right under it.
`kobd db replay` builds the new indexes, the counters and their triggers with the schema, before the first frame. The
indexes and triggers cost the write path nothing measurable: the KOB-only capacity mix (*Processing capacity*, 10 s of
chain) ran at 2,778 tx/s at the tip and 3,460 catching up, against 2,773 and 3,135 for the earlier build on the same PC
under the same load.

**Upgrade (audit 2026-10-30 I9).** This build adds the indexes the per-order and per-request scans of a large store needed
(`token_holdings_token_program`, `token_holdings_token_page`, `token_holdings_owner_page`, `token_utxos_custody_live`, `orders_token_tpl`,
`token_events_token_tpl`) and drops `token_holdings_token`, which no read used. They are built at the first start, before the API
answers: **10 s on a synthetic store of 1.1 million holdings of one token with 750,000 orders (1.2 GB; the file grew by 0.25 GB)**;
count on a minute or two on a 6 GB store on a slow disk, and do not kill the process meanwhile (a killed build starts the index over; no
data is at risk). `proven_programs`, which took 18 s per call on the soak, is a skip-scan of the first (0.1 ms). An earlier build opens
the upgraded database and re-creates `token_holdings_token` (a few seconds); nothing else changes under it. The test
`reads_scale_tests` builds such a store and times every read (`KOB_SCALE_ROWS=1100000 cargo test -p kobd --lib reads_scale -- --nocapture`).

#### Hostile input: what one order, payload or request can and cannot do

Every operator runs this code and anybody may run an executor, so a single hostile order, payload or request must not crash,
stall or drain any executor:

* **Numeric gate (`sanity.rs`).** A decoded order state passes the protocol's numeric gate (`AnyState::check_numbers`: `scale` a
  power of ten in `1..=10^9`, every full fill at every rate the order carries worth less than 2^62), the covenant's own acceptance
  rules (`minFill >= 0`, a bid's `minFill > 0`, `tip >= 0`, `slope >= 0`, `decayStep > 0` when decaying, `tif` 0..2, a stop at most
  `MAX_STOP_PRICE`, ...) and bounds on every field (prices to 2^60 sompi per whole token, notional to 2^61 sompi, carriers over
  every possible fill to 2^61, amounts and deliveries to an `i64`) that keep every sum the matcher forms inside its integers.
  Last, the token program(s) the state pins must resolve exactly as the builders resolve them (`kob_protocol::build::order_programs`:
  a supported template hash, its prefix and suffix lengths, the family the order kind trades; a pair order both tokens), so no
  order the planner accepts is one the builder refuses (`bad_state:tokenProgram:not_the_pinned_program`).
  A state that fails is indexed (status, cancel) but unlisted with `unlisted_reason = bad_state:<field>:<why>`, including exits
  (they used to inherit the parent's listing). The gate runs again when the book is read and in the candidate generator, so a
  snapshot file cannot bypass it.
* **The matcher never panics by construction and survives if it does.** Affordable fills are solved in closed form (no
  O(`amountLeft`) loops: a bisection over the covenant's affordability test), quantities and prices are compared exactly in
  128-bit cross-multiplication, the tick has a wall-clock budget (`--tick-budget-ms`, default 20 s;
  one batch's planning gets 5 s) and each batch is planned under `catch_unwind`: on a panic the offending order is found by removing one order
  at a time (those of the plan that panicked, else those of the books whose planning panics alone), quarantined for an hour (logged,
  `StepReport.quarantined`) and the rest of the view is still matched.
  A builder refusal that names the order at fault (`order of leg <i>: ...`: its token programs, its family) quarantines that
  order the same way (`refused by the builder: ...`) and the batch is planned again without it, so one order the builder cannot
  spend never drops the other fills of the batch or stops the other books.
  The keeper tick is guarded the same way and never builds from an order that fails the gate.
* **Planner cost.** The global batch planner sorts the candidates once per plan, stops each walk where nothing further can
  cross it and, once a transaction is full, only extends the legs already in it; the tick budget bounds a hostile book. No candidate
  cap by default (`--max-candidates-per-group` 0; an operator may still set one per book, class and side). A book of 1 000 bids and
  1 000 asks crossing at a loss used to cost 48 s per tick; 10 000 × 10 000 now plans in about 0.13 s (`matcher.md` §9).
* **No probes.** The matcher never buys to source a trigger; a stop arms only next to a crossing the batch fills anyway
  (C, "Stops: triggered and armed in the batch").
* **Keepers.** A refund whose fixed `refundTip` is below a cheap lower bound of its fee is not built; one found unprofitable
  is remembered per (order, outpoint); at most `max_attempts` (128) jobs are built per tick.
* **The record log** keeps facts, not the sender's bytes: an undecodable KOB1 payload becomes a five-byte stand-in
  (`payload:undecodable` in `rejects`); a decodable one keeps only its placement records, at most one per output.
* **The read API.** A cancelled request keeps its pool permit until its blocking read ends, and a pooled read
  is interrupted after 20 s. The 24 h stats read at most 20 000 fill rows through a `(kind, token, ts)` index (`window_truncated`
  says when the window was cut). Candles (KAS and pair) stream every fill of their window through the same index and hold only
  the newest `limit` candles, so a chart always reaches back to the first trade of its window (a row cap there cut the charts at
  the 20 000th newest fill: `tests/market_row_bound.rs`). Scanning routes (candles, stats, depth, trades, books, strays, holdings,
  pairs, the order list, fills, token events) cost `api.rate_limit.heavy_route_cost` (5) bucket tokens; a client that is already
  limited does not drain the global bucket, and a busy one (above a quarter of its own rate) stops at half of it;
  `api.rate_limit.ipv6_prefix_bits` (64) can be set to 48 against an attacker rotating addresses through a large prefix, and the
  /64s of one IPv6 site (`api.rate_limit.ipv6_site_prefix_bits`, 48; 0 = off) also share a site bucket
  (`per_site_rps` 100, `per_site_burst` 300), so rotating through the /64s of one allocation cannot drain the global bucket; a
  WebSocket frame that cannot be sent in 10 s ends the session, and a session that sends no application message (a subscription
  change or `{"op":"ping"}`; protocol Ping / Pong frames do not count) for `api.ws_idle_timeout_ms` (60 000) is closed.
  Below the request guard, the transport is bounded too: a request head must arrive within `api.header_timeout_ms` (10 000; also
  the keep-alive idle limit), a response write that makes no progress for `api.write_timeout_ms` (30 000; 0 = off) closes the
  connection, and at most `api.max_connections` (4 096) HTTP connections are open, `api.max_connections_per_ip` (64; per /64,
  trusted proxies exempt; 0 = no cap) of them from one socket peer and `api.max_connections_per_site` (512; 0 = no cap) from
  one IPv6 site (`api.rate_limit.ipv6_site_prefix_bits`, all its /64s together); a connection over a cap is answered `503` and
  closed (an upgraded WebSocket counts against `max_ws_connections` / `max_ws_per_ip` / `max_ws_per_site` (200 per site;
  0 = no cap; over it: 429 `ws_per_site_limit`) instead).
* **The x402 facilitator** attributes requests to the forwarded client behind `trustedProxies` /
  `clientIpHeader`; `/metrics` is never served to a loopback peer when proxies are configured, when the request carries a forwarding
  header, or when `metricsLoopback` is false (use the admin key); a request with a valid merchant key is limited by its merchant's
  bucket, so anonymous junk from a shared address cannot starve merchants; settlements are capped per merchant
  (`maxSettlesPerMerchant`, 8) as well as globally, and `/verify` has its own cap (`maxConcurrentVerifies`, 64). The listener
  closes a connection whose request head does not arrive within `headerTimeoutMs` (10 000; also the keep-alive idle limit) or whose
  response write makes no progress for `writeTimeoutMs` (30 000; 0 = off), and holds at most `maxConnections` (1 024) connections,
  `maxConnectionsPerIp` (64; per `ipv6PrefixBits`, 64; `trustedProxies` exempt; 0 = no cap) of them from one socket peer and
  `maxConnectionsPerSite` (128; 0 = no cap) from one IPv6 site (all /64s of one `ipv6SitePrefixBits` prefix, 48; 0 = no site
  limits); a connection over a cap is answered `503` and closed. A request without a merchant key takes a token of its client
  (`rateLimit.perIp`, burst 30, 10/s), of its IPv6 site (`rateLimit.perSite`, burst 150, 50/s) and of one bucket all such
  requests share (`rateLimit.anonymous`, burst 1 000, 300/s), each only once the narrower ones passed (429 + `Retry-After`).
  The expensive `POST /invoices/{id}/pay` draws on a bucket of its own (`rateLimit.invoicePay`, burst 200, 50/s) instead of the
  anonymous one, so a flood of payments cannot starve `/supported` or the invoice reads, nor the reverse. Half of each shared bucket
  is kept for quiet clients: a client above a quarter of its `perIp` rate (and half its burst) takes from a shared bucket only while
  it is more than half full, so a few dozen busy addresses cannot empty it for the quiet ones, and a quiet client takes from that
  lower half at most 1/256 of the bucket's rate (at least 1/s, burst 2), so quiet-looking addresses need 256 of them (50 for the
  payment bucket) to hold it empty (a flood from thousands of addresses can; that is a job for the network edge). **The client address is the TCP peer.** A forwarded header (`clientIpHeader`:
  `x-forwarded-for` by default, `cf-connecting-ip` behind Cloudflare) is believed only when the peer is in `trustedProxies`, which is
  empty by default: from any other peer every forwarding header is ignored, so a client cannot pick its own bucket. Behind a reverse
  proxy or CDN on the same host or network, list its addresses in `trustedProxies`, otherwise every request counts as the proxy
  (one client, one bucket).
  Before any chain lookup, a payment's embedded utxos are bounded: a P2SH input must carry the redeem script its script
  hashes, at most 8 distinct other scripts are resolved (each is an address-wide lookup on the node), and a
  `standard-native` payment's authorization is verified against the key of the input it names first, so a payload its
  payer did not authorize resolves nothing. `/verify` refuses a
  payment funded by an immature coinbase output (1,000 DAA, the consensus maturity at 10 BPS; it is a check, never a delivery guarantee: only `/settle`'s observed
  finality is). `":memory:"` ledgers are refused on mainnet, and a `pending` entry the node never saw is failed and its outpoints
  released after 15 minutes.
* **The hot key**: the hex text read from the key file or `KOB_OPERATOR_KEY` is wiped after parsing. On Windows the file's
  ACL is read (`icacls /save`, SDDL) and the start is refused, on every build, when any other account may read it: a group
  (Everyone, Users, Authenticated Users, ...) or a named account or group; only the account running kobd (its SID from
  `whoami`) and the privileged principals (SYSTEM, Administrators, the built-in Administrator, TrustedInstaller, the owner placeholders: they can read any file anyway) may. An ACL that cannot be read (no `icacls`) or an account
  whose SID `whoami` cannot tell is refused too. `KOB_KEY_ACL_STRICT=0` turns each refusal into a warning (not recommended).
  `icacls` and `whoami` run from `%SystemRoot%\System32` by their full path, never by bare name (Windows would look next to
  kobd.exe first; audit 2026-11-23 D2-1). At each start kobd also logs an error for its program, its folder, the
  configuration file and its folder, the data directory (before it exists: the folder it is made in), the key file and its
  folder and the `--inventory-policy` file when another account can change them (write, add a file, delete, change the
  ACL, own it; Unix: owned by another account than this one or root, or group- or world-writable, a sticky folder excepted;
  audit D-2, R3D-3, R3D-6), or when their permissions or owner cannot be read (refused on mainnet: nobody can tell who may
  change them). The log file and its folder are checked too (R4D-I2). So is every folder above these paths, up to the
  drive's or file system's root, on the path as given and on its real path (links and junctions resolved; a link others
  can retarget counts): a folder counts when another account can rename it or what is in it (Windows: DELETE on it,
  delete-child, or the right to grant them, an inherit-only entry not counting; Unix: owned by another account than this
  one or root, or group- or world-writable without the sticky bit), since it could then put a whole kob folder of its own
  in place of yours (R4D-2). The quickstart folders pass (`%LOCALAPPDATA%\kob`, `C:\ProgramData\kob` after `kobd setup`,
  `/opt/kob`, `/var/lib/...` under systemd, the Docker image's `/data`). A folder made by hand directly under a drive's root
  (`C:\tools`, holding `C:\tools\kob`) gets Authenticated Users Modify by inheritance and is refused: restrict it as `kobd
  setup` restricts the kob folder (the printed `icacls` line) or move kob into the profile. Where permissions cannot be
  set the refusal says so instead of printing a command that cannot work (R4D-4): a Windows drive in WSL (`/mnt/c`, every
  file mode 777: move kob to the Linux file system, e.g. `~/kob`), a Windows folder bind-mounted into Docker Desktop as
  `/data` (use a named volume), a network share, and a drive's root (`D:\kobd.exe`: use a folder). `kobd match`, `kobd
  keep` and `kobd withdraw` check the same. On mainnet it refuses to start; on testnet-10 it warns and goes on, since a folder at
  the root of a Windows drive (`C:\kob`, the quickstart's earlier example) inherits that right for Authenticated Users.
  The refusal names the groups and accounts by name (Users, Everyone, Authenticated Users, ...), not by their SDDL aliases (BU, WD, AU), and prints the exact command, e.g. `icacls "C:\kob\kob-operator.key" /inheritance:r /grant:r "MYPC\alice:F"`. The fix: `icacls <file> /inheritance:r /grant:r <account>:F` (quickstart 5). `remove_var` does not scrub the environment
  block: prefer a key file or a systemd credential. `--pause-file` also stops resends of transactions a reorg moved back to
  pending. A submit that gets no answer (transport error, timeout) is not a rejection: the transaction is tracked as pending
  with its inputs reserved and resent every tick until the node answers (accepted / already known: settled; refused: dropped
  and the orders back off) (`kob_matcher_unknown_submits_total`). A pending transaction is never given up while a node holds
  it: Part C, *Pending transactions*.
* **The compute-budget table.** The generator measures every role in the largest batch contexts, with the smallest and the
  largest amounts per pad leg, every multi-cross route the planner can build (C, "Families"), and lowers each role's
  budget by one to prove the engine then rejects it (`kob-protocol/tests/budget_table.rs`); `tests/planner_mixed_scales.rs` fuzzes
  books of mixed scales and amounts on every program and requires that the safety-net retry never fires (`TickReport.slack_retries`). The retry
  stays as a counted safety net.
* **Other executors are not trusted.** Races, replacements and stolen fills are normal: every submitted transaction is engine-validated
  and its profit is read from the built transaction, never from the plan, so a lost race costs nothing.
* **Registry facts, not verdicts.** `/v1/tokens` returns the registry's facts (`genesis_verified`) and the registry document the
  operator loaded (`registry.source`, `registry.sha256`), and no standing of any token (there is none: KOB makes no per-token
  judgement, curation belongs to external community lists). `warnings` are derived from those facts by code:
  `genesis_unverified` for every token whose genesis the registry does not record as checked (a covenant id only commits to the
  genesis output hashes, so a hidden genesis output could mint look-alike tokens), `live_mint_authority` for a token whose genesis
  record lists live mint-authority cells (its supply can still grow); `ListingRules.require_genesis_verified` (off by default) lists only verified tokens. `possibly_frozen` carries
  `possibly_frozen_basis`: it is this operator's own engine pre-simulation, not chain data.

#### Rate limiting and proxies

Token buckets per client and globally, plus a concurrency cap, request timeout, WebSocket caps
(total, per client, message rate, subscriptions) and a bounded client table. Behind a proxy the
socket address is the proxy, so all users would share one bucket. Set `trusted_proxies` to the
proxy/CDN egress ranges; requests from those peers are keyed by `client_ip_header` (for
`x-forwarded-for` the right-most address that is not itself a trusted proxy, so client-supplied
left-most entries cannot spoof). Requests from any other peer ignore the header. IPv6 clients are
keyed by /64. An invalid `trusted_proxies` entry fails startup. Behind Cloudflare Tunnel (cloudflared on the same host),
with CORS for a web app served from another origin: `docs/ops/chart-server.md`.

Put a CDN or reverse proxy (TLS, caching of `GET /v1/books/*` for a second or two) in front, bind the
indexer to loopback, and never point the API at the node.

### 6. Monitoring and alarms

Poll `/v1/health`, or scrape `GET /v1/metrics` (the same numbers as Prometheus text: `kob_indexer_caught_up`,
`kob_indexer_lag_daa`, `kob_indexer_lag_blue`, `kob_indexer_batch_window_blue`, `kob_indexer_bytes_per_tx`,
`kob_indexer_vspc_timeouts_total`, `kob_indexer_within_lag_tolerance`, `kob_indexer_lag_tolerance_daa`, `kob_indexer_prefetch_windows`, `kob_indexer_prefetch_in_flight`, `kob_indexer_prefetch_bytes`,
`kob_indexer_prefetch_bytes_peak`, `kob_indexer_prefetch_discards_total`, ...). Suggested alerts:

| Condition | Meaning |
|---|---|
| `state = gap` | halted, operator action (section 7); page immediately |
| `gaps` non-empty, `kob_indexer_gaps_total` above 0 | the node pruned history the store had not read; the store skipped it and went on (7.4): orders created in that stretch need their makers' imports; page, then check the makers' open orders |
| `state = node_unavailable` for more than 5 min | node down, unsynced, or in transitional IBD |
| `state = storage_error`, `kob_indexer_storage_error` 1 | the database cannot be written (a full disk, an I/O error, a read-only file) or is corrupt: `halt_reason` says which and what to do (free space: the follower goes on by itself; a corrupt lean store: delete it, fast start rebuilds it; a full one: `kobd db replay`). `kobd --executor` exits after 3 min of it (status 1) for its supervisor to restart; page |
| `kob_data_dir_free_bytes` low, `kob_indexer_db_bytes` near `lean_max_db_mb`, `kob_indexer_lean_over_cap` 1 | the disk is filling up (measured once a minute; `data_dir_free_bytes`, `db_bytes` in `/v1/health`) |
| `state = stopped` or `halt_reason` set, `kob_indexer_halted` 1 | the follower halted (a record-log write failed, or a storage error); `kobd --executor` exits after 3 min (status 1) for its supervisor to restart; a store halted at a gap is not restarted (it needs you, 7.4) |
| `api_error` set, `kob_api_failed` 1 | the read API stopped serving; `kobd --executor` exits at once (a port another process holds fails the start instead) |
| `kob_indexer_deep_reorgs_total` above 0, `kob_indexer_lean_prune_failures_total` rising | a reorg deeper than the stored chain (its rows were not reverted: rebuild the store); lean pruning that keeps failing (the log says why) |
| `node_alarms` non-empty, `kob_indexer_node_alarms` above 0 | a node named in the configuration is unusable (another network, no UTXO index, not synced for 2 min, hanging, behind the other node, contradicting it, chain requests that keep failing; Part C, *Node*): it is never replaced, fix it; a cross-checking one, or a primary whose role another node took over, is cut off from the pair meanwhile |
| `kob_indexer_node_replaced_total` rising every few minutes | the public nodes keep failing; `nodes[].cut_reason` says which host and why |
| `kob_indexer_authority_replaced_total` rising | chain authorities given up for a finding (useless, a disagreement that did not settle, an answer contradicting the store, chain requests that keep failing: Part C, *A failing chain authority*); `nodes[].cut_reason` says why, `nodes[].promoted` which named node took over |
| `authority_pace.state = failing`, `kob_indexer_authority_failing` 1 | the chain authority held the index more than 90 s behind real time without gaining for 3 minutes, or for more than 300 s within an hour after it kept up (Part C, *Whether the chain authority keeps up*): it is handed over where there is another node; with one node, or while it lasts, check the node, and the host clock (NTP: a clock fast by more than 90 s makes every node look behind) |
| `kob_indexer_chain_proofs_off` 1 | `[chain_proof] enabled = false`: no batch is proven and the cursor block's time is the node's word; turn the proofs on |
| `lag_seconds` above 1 h / 6 h / 12 h / 24 h | approaching the node's retention; 12 h is consensus finality, 24 h leaves little of the default 30 h pruning window |
| `last_progress_unix_ms` older than 60 s | the follower is stuck, or its chain authority holds the chain back (progress is stamped at every step while `authority_pace` is `keeping_up` or `gaining`: Part C, *Whether the chain authority keeps up*) |
| `vspc_timeouts_total` rising, `batch_window_blue` small, `lag_blue` not falling | the link to the node is slower than the chain (section 3, *Bandwidth*): run the indexer next to its node |
| `prefetch_discards_total` rising steadily | the chain keeps reorganising under the windows fetched ahead (a node far behind its own peers, or a deep reorg); each discard costs one window of traffic, the state stays exact |
| `prefetch_bytes_peak` at `prefetch_max_mb` and `lag_blue` falling slowly | the budget, not the link, limits the catch-up: raise `prefetch_max_mb` if memory allows |
| `consecutive_failures` above 10 | every poll fails (node, link or database); `last_error` says which |
| `reorgs_total` jumps or `reverted_blocks_total` > 100 in an hour | network instability |
| `records_next_n` not increasing while `relevant_txs_total` grows | record-log write failure |
| `node_version` behind the newest release | upgrade drift |
| `newer_release_seen` set, `kob_newer_release_seen` 1 | a KOB release newer than this build is in use on chain (placements of several makers announce it, *Updates* below); informational: nothing changes, update when convenient |
| disk above 70 % (data dir and node) | |

Cross-check against a second node/instance: compare `cursor_hash` and the order count, or the
`export-orders` output hash, between the two sites once per minute.

**Updates: how an operator learns of a release.** There is no project server. Two sources:

* **The chain notice.** Every placement carries the release of the build that wrote it (the RELEASE record,
  `docs/spec/kob1-payload.md`). Once a release newer than this build is seen on 3 accepted placements of at least 2 makers,
  the status line ends with `| a newer KOB release is in use on chain (0.1.1): update`, `/v1/health` has
  `newer_release_seen: {version, first_seen_daa}` (`null` otherwise), `kob_newer_release_seen` is 1, `kob watch health` prints
  it, and one INFO line is logged per release. It is kept across restarts and clears when the executor runs that release.
  It never changes what the executor does.
* **The founder's posts on X**, which announce each release (notes, hashes, any migration window).

Before installing, check the release against its tag, `SHA256SUMS` and its provenance (`docs/ops/release.md`, sections 6
and 7a): the chain notice says only that someone places with a newer build.

### 7. Runbook

#### 7.1 Normal restart or short downtime

Nothing to do: stop, start. The follower resumes from the stored cursor. The API keeps serving the
last committed state while it catches up (`/v1/health` shows `catching_up` and the lag).
Downtime shorter than the node's retention (default 30 h, 7 days with `--retention-period-days=7`)
loses nothing. Reorgs during the downtime are handled by the node's `removed` list.

#### 7.2 Crash safety

The record-log frame is appended and fsynced before the database transaction commits. After a crash
the log can hold one frame the database never committed. A database restored from a backup exactly one frame older looks
the same, so `open` never cuts a complete frame whose chain verifies: when the frame continues the database (its start is
the block the database ends at, or the frame before it is the last one the database applied) it applies it to the
database, as the commit would have (`applied the one record-log frame the database had not committed`); a frame of another history is
refused (`the log and the database do not belong together`) and kept. Two or more frames past the database's position mean
the database is older than the log (restored from a backup, see 8), and the indexer refuses to start (`record log holds
frames N..M that the database has not committed`) and leaves the log untouched.
A bad last frame past the database's position, incomplete or complete with a chain hash that does not verify, was never
acknowledged and is removed; one the database committed is refused (`record log frame N is corrupt`, or `the log was lost
or replaced`) and the log is left as it is. If the database is *ahead* of the log the log was lost; the indexer refuses to
start rather than silently continue without its rebuild source. An empty database next to a populated log is refused as well (use `replay`).

A write to the record log that fails while running (a full disk, an I/O error) is rolled back: the segment is cut back
to its last complete frame and the database transaction is not committed. The follower then stops (`/v1/health` state
`stopped`, the error in `last_error`, an `indexer halted: record log write failed` line in the log) and appends nothing
more; the API keeps serving the last committed state. Free space (or fix the disk) and restart. If even the cut fails,
the log refuses every later write in that process, and the next start's `open` removes the torn last frame. An
incomplete frame that is followed by complete frames is never cut: `open` and `replay` refuse with `frame N is corrupt:
incomplete frame followed by complete frames` and leave the log untouched (restore the segment from a backup).

#### 7.3 The node forgot the cursor (reset, resync, or a reorged-out block that was pruned)

`cannot find header`: the follower walks the stored chain blocks (the reorg window) back to the
newest one the node still knows, reverts everything above it, and continues (logged as `Rewound`). If
the node knows none of them, the state becomes `gap`.

#### 7.4 Gap: downtime longer than the node's retention (`state = gap`)

`the queried hash does not have retention root on its chain`, or no stored block known. The chain between
the cursor and the node's retention root is gone from the node; everything the indexer recorded before the cursor is safe
in the record log, but orders created inside the gap cannot be rediscovered from the node (their placement records are gone).

**The executor and `index run` carry on by themselves** (every store, also the fast start's): the follower moves the store
to the node's current pruning point (to its sink for a store configured with `start = sink`, the fast start's tip store),
with the orders the store holds reconciled with the node's UTXO set exactly as `kobd db rebase` does below (nothing is
deleted: an output the node no longer has is closed with reason `gap`, a continuation under the same script is adopted),
and follows from there with a new follower. A store the node prunes from under it again is moved again, at most 10 times
in one run; after that it stays halted at the gap (`state = gap`, the status line says `STOPPED at a gap`) and a restart
tries again. The skipped chain is never silent: the log has a `GAP skipped` warning with the DAA scores and what the
reconciliation did, `/v1/health` lists it as `gaps` (`from_daa`, `to_daa`, `to_hash`, `at_unix`, `orders_closed`,
`orders_adopted`), the status line carries a WARNING while the process runs, and the metrics have `kob_indexer_gaps_total`
and `kob_indexer_gap_daa_total`. What was lost is what only the pruned chain could tell: an order created inside the
skipped stretch and still open stays invisible until its maker imports it (7.5) or cancels it. A move the node cannot serve
yet (not synced, no `--utxoindex`) is retried with a back-off and shows in `last_error`.

The rest of this section is the manual runbook, for a store halted at the limit above, or when you want to choose the
restart point yourself. Recovery, in order of preference:

1. **Restore a newer backup** (database + record log from the standby or off-site copy). If the
   backup's cursor is still inside the node's retention the follower continues seamlessly.
2. **Second site.** Copy the standby's database (`VACUUM INTO`, section 8) and record log over, start.
3. **Rebase and import** (data loss limited to what nobody can supply):
   ```
   kobd db rebase --to sink             # moves the cursor to the node's sink (at that block's
                                                # own DAA score, from its header: not the virtual one) and
                                                # reconciles tracked orders with the node's UTXO set:
                                                # spent outputs are closed with reason "gap", outputs
                                                # that continued under the same script are adopted
                                                # at the node's UTXO DAA, with their custody looked
                                                # up at the script the state derives and the strays
                                                # the node still holds; the rest of their token rows close
   kobd db import-orders orders.json    # recovery hook, see below
   kobd --indexer
   ```
   With a cross-checking node (`nodes`), the rebase acts only on what both nodes list. When they disagree on a tracked order
   output (one lists it and the other does not, or only one lists its successor), both are asked again three times, a second
   apart; if they still disagree, the rebase fails with "still disagree on N tracked order output(s)", closes and adopts
   nothing and leaves the cursor where it was. Run it again once the nodes agree (the automatic gap recovery retries by
   itself). Keeping such an order open would leave it open for good, because its spend lies before the new cursor.

   Orders that were created *and* still open at the gap, and are not in any export, stay invisible
   to the book until their maker imports them (7.5) or cancels them from the placement records: the
   web wallet's Recover panel, or `kob recover --cancel` from its backup or an export (7.5). The
   maker's own placement record is the fallback that makes cancel work even if KOB disappears. Fills and
   partial fills inside the gap are not recorded as events: an order that continued under a NEW
   script inside the gap (an ask partially filled, an armed stop, ...) is first closed (status
   `closed`, reason `gap`); importing its current state (7.5) revives it (event `update`, reason
   `import_revive`: the node-verified output and custody become live again).

#### 7.5 Maker-side recovery hook (`export-orders` / `import-orders`)

The export format is the maker's *order receipt*: one entry per order with the template hash, the
current state span, the extension commitment of the custody token (ask side) and the covenant id. The
UI/CLI that places an order stores it (it is the placement record); a healthy indexer can produce it
(`kobd db export-orders --maker <pubkey> --live-only`), and archive dumps (api.kaspa.org,
kascov) can be converted to it.

```json
{ "version": 2, "network": "testnet-10",
  "orders": [ { "template_hash": "<64 hex>", "state": "<state span hex>",
                "extension_commitment": "<64 hex>", "covenant_id": "<64 hex>" } ] }
```

Only availability is trusted. For every entry the indexer rebuilds the redeem script from the pinned
template and the state, derives the P2SH address, asks the node (`getUtxosByAddresses`, needs
`--utxoindex`) for unspent outputs at that script that carry a covenant id, and imports exactly those.
For an ask-side entry with an extension commitment it also rebuilds the custody script (`amountLeft`
base units owned by the id) and verifies the custody UTXO the same way; without it the order is imported
with **unverified custody** (reported in `custody_unverified`, and not listed in the books). A forged,
wrong or already spent entry finds no output and is reported as `not_found`. Imports are idempotent,
are written to the record log (a replay reproduces them), and are stamped block 0 (never reverted).
The state span must be the *current* script: after a partial fill that changed the script (IFD
entries) export a fresh state. Version 1 exports (no commitment) are still accepted.

**One writer per data directory.** `import-orders` (like `rebase`, `replay`, `--indexer` and `--executor`) writes the database and
the record log, so it refuses a data directory another process is writing: stop the Executor / Indexer first, import, start it
again. Every writer holds an exclusive OS lock on `<data_dir>/kob-writer.lock` and `<records_dir>/kob-writer.lock` for as
long as it runs (released by the OS when it exits, also after a crash; `kob-writer.owner` names the holder for the error
message). `export-orders` and the read API open the database read-only and work next to a running writer. On the TN10
soak (10-01) an import run next to the Executor interleaved two writers and broke the record log's hash chain (`record log frame
N is corrupt: chain hash mismatch`); the lock makes that impossible.

**Without an indexer: `kob recover`.** The maker finds and cancels their orders from a node alone:

```
kob recover --from backup.json --from orders.json --node ws://127.0.0.1:18210 --network testnet-10 [--maker <pubkey>] [--out report.json]
kob recover --from orders.json --node ws://127.0.0.1:18210 --network testnet-10 --amount-left <covenant id>=6.5   # the amount a partly filled order has left
kob recover --from backup.json --node ws://127.0.0.1:18210 --network testnet-10 --cancel --key-file maker.key [--yes | --dry-run] [--out-dir signed/]
```

Inputs: the web wallet's backup (`kob-backup`), this export format (version 1 or 2), or indexer order views
(`GET /v1/orders/{id}`, or a page of them). Orders are deduplicated by covenant id; every state a file names is a search
candidate and nothing else in a file is trusted. Each order's template must be one this build pins or a retired one of its
cancel-only table, searched under that template's own script and cancelled through its own cancel entry (any other is
`unsupported`: `docs/spec/template-retirement.md`). The candidates are, in this order: the last proven
state and the given state (an unbound curve, placed in its token's genesis, also bound to the token its backup record names,
which its first fill writes into its state); each with `amountLeft` = the `--amount-left` hints, with what a fill of the
difference writes besides: a Collected (mode 1) order's `bought` (a pair sell: the B the sold A brings at each price it fills
at, plus rounding; a stop-buy: `bought` + the difference, `armed` as placed or 1), a pair buy's B escrow at each price it
fills at, plus rounding; each with `amountLeft` = original −
k × `minFill` for k = 1, 2, … (at most 200 candidates in all). A partial fill splices the new `amountLeft` into the
script and any amount of at least `minFill` may have been filled, so **this search is not exhaustive**: a partly
filled order the grid does not reach is reported `not_found` until the maker passes its amount with
`--amount-left` (the `amount_left` an indexer view shows; base units, or a decimal amount of whole tokens with at
most the token's decimals: `6.5` with 3 decimals is 6500; `<covenant id>=<amount>` names one order, a bare amount
applies to every order of the run). An order is `live` when the node holds an unspent output at a
candidate's exact P2SH script carrying the order's covenant id; ask-side custody (`amountLeft` base units; a pair order: each
custody of its state under its token's program, a sell-first entry's B prefund reported as `prefund` with the entry's `bExt`) is rebuilt
from the live state and verified the same way (`verified`, `missing`, or `unknown` without the extension commitment
of a KCC-20 token). `not_found` is final only for a bid (its script never changes); for the others it can be a state
the search did not reach (an amount off the grid, a moved trailing stop, an armed band, repeat fields): pass
`--amount-left`, or use an indexer view or the web wallet's resolver. `unsupported`: the template is not pinned by
this build, or the state does not decode. The report is JSON (one entry per order: status, outpoint, value, UTXO DAA, current state, `amount_left`
(base units; a bid: its remaining buying power), `scale`, `min_fill`, `found_by`, custody).

`--cancel` builds the maker's cancel of every live order of the key's maker (custody verified when it has one), one
transaction per order: custody, a Collected order's bought tokens (its bought-custody, rebuilt from the live state and
verified on the node, reported as `bought`; a cancel without it is refused) and KAS back to the maker, fee from the order's released KAS, else the smallest sufficient
plain KAS UTXO of the maker on the node. Every transaction is signed with the key (a key that is not the maker is
refused), validated in the script engine before anything is written or submitted, written to `<covenant id>.cancel.json`
(signed transaction and `submitTransaction` request), and submitted unless `--dry-run`. Like every command that submits, it
asks first: `--yes` (or `-y`) goes ahead, a terminal is shown each cancel and asked (type `yes`), and without a terminal
the cancel is `refused` and nothing is signed (exit 1); `--yes` and `--dry-run` exclude each other. Strays are not swept: the node
alone cannot tell them apart. With an indexer view, `kob cancel --view <file> [--yes]` (or `kob cancel <covenant id>`, which reads the view from the indexer) cancels with the custody (a pair order: every
custody of its state, the second one, a sell-first entry's B prefund, from `pair.custodies[1].utxo`; a view without it is refused), the strays
of the order's tokens (a pair order: of A and of B; within each program's token inputs) and foreign strays, and reports the strays left behind;
`kob sweep --view <file> [--yes]` (or `kob sweep <covenant id>`, or `kob sweep --all`) returns the strays without ending the order (the maker's sweep in place: same covenant id,
same script, custody untouched; the 90-day idle window restarts). Both ask before submitting in the same way as every trading command
(`--yes`, a terminal, else refused; `--dry-run` stops after the plan). A fee above 4 times the node's estimate is refused (`FEE_ABOVE_CEILING`; `--allow-high-fee`). Both look up the view's order UTXO, custody and strays on
the node first and refuse a view whose order UTXO the node does not hold (stale view).

#### 7.6 Database lost or outdated, record log intact (`replay`)

```
mv index.sqlite3 index.sqlite3.bad
kobd db replay --data-dir /var/lib/kob-index        # builds a NEW database from the log
kobd --indexer ...                                  # resumes from the logged cursor
```

Replay re-applies every logged batch (including reorgs and imports) through the same code as the
live path and re-evaluates listing with the current allowlist and rules. The follower then resumes
from the logged cursor and **re-syncs the tail from the node** (at most the time since the last
logged batch: an otherwise empty batch is logged every `checkpoint_secs`, one hour by default, so
the tail is short even when nothing KOB happened). The same procedure rebuilds the database after
an upgrade that changes the schema or the derivation rules. The log's hash chain is verified; a
broken chain aborts the replay with the frame's number.

The log outlives the templates it recorded. Frames are versioned: since 2026-10-01 (record-log format 2) a frame carries a
template table (record-log code -> template hash of every order template and token program it refers to) and the length of
every revealed state, so it decodes whatever the templates are when it is read. A reveal of a template this build does
not pin is dropped, and a frame it cannot decode at all (format 1, written before 2026-10-01 without a marker, or a newer
format) is kept in the log and skipped; both are counted in the replay's summary and logged as warnings, never fatal. An
order whose template this build does not pin cannot be interpreted either: its placement becomes a reject in the rebuilt
database. So does a token-holding order (an ask, a pair order, a conditional or if-done ask, the pair kinds) on a token program
the build no longer pins (`placement:payload: unknown token program`); a bid on such a token is kept, but its in-place amends
become non-closing `cancel` events. The replay prints its rejects by reason. Before a build stops pinning a token program, end
every order on it with the old build and keep a `VACUUM INTO` snapshot taken before the switch: a replay cannot rebuild that
history (in the TN10 soak, the 26,348 orders of 2026-10-07 to 10-10 on the retired 8x8 program `40fef59a`, all ended before
the switch, are such a case: drill of 2026-10-20, `docs/reports/TN10-TEST-2026-10.md`). A frame that carries a KCC-23 declaration section (a candidate preparation, or a genesis with the preparations it
binds: `indexer::kcc23::DeclSection`, flagged by bit 30 of a record's `pos`) is written as record-log format 3 (marker `0x00
0x03`); every other frame stays format 2 byte for byte. This build reads both; an older build skips format-3 frames with its
"newer format" warning (KOB records in such a frame are skipped by it too). Declarations made before this build were never
logged and are not recovered by a replay. Since 2026-11-09 a record of a transaction that spends a tracked order (a fill, a cancel, a
keeper's call) also keeps its **payer**: the script public key of the output its first input that spends no covenant output spent (the
submitter's own funds, an Executor's P2PK funding; `record::TxRecord::payer`, flagged by bit 29 of `pos`, at most 64 bytes). A frame that
holds one is written as format 4 (marker `0x00 0x04`, which may hold declaration sections too); every other frame stays format 2 or 3. The
payer is the executor `GET /v1/stats` counts; a record of an earlier frame has none, so its fills have no executor (and a replay of an older
log counts no executor for them). **An older build skips every format-4 frame** (nearly every frame with a fill): roll an indexer back past this
build only together with the store and the log it had before (7.6a, *Cut-over*). Since 2026-11-12 such a record also keeps its **input value**:
what the transaction's inputs held, the sum of the node's own UTXO entries of the accepted transaction (VSPC v2 `utxoEntry.amount`; nothing is
asked of any other service), so its network fee is that minus its outputs (`record::TxRecord::in_value`, flagged by bit 28 of `pos`). A frame that
holds one is written as format 5 (marker `0x00 0x05`); a record of an earlier frame has none, and the fee of its transaction is unknown
from the record alone. The store then resolves what each input held from the outputs it recorded (`indexer::outputs`: the plain outputs of the
recorded transactions, `recorded_outputs`, kept until spent and final or 7 days unspent, and the order, custody and holding rows): an Executor's
change funds its next transaction, so most of its transactions resolve, live and in a replay alike; one whose funding came from outside KOB
stays unknown (`GET /v1/stats` counts it in `miner_fee_unknown_txs`). Where the record has the node's values the node's are used (a disagreement
is logged). An older build skips every format-5 frame likewise.

**Schema.** The database is schema 14 (schema 5: quantities in base units, prices per whole token; schema 6: packed state spans; schema 7:
dictionary-packed genesis states and event details; schema 8: integer ids in the child tables; schema 9: integer ids in the orders too and shorter
page indexes; schema 10: a fill event's fee and executor, `order_events.fee` and `executor_id` (`scripts`), and the activity totals the
triggers keep, `activity` and `actors`; schema 11: the executors' transactions with their income and network fee, `executor_txs`, and
totals the lean pruning does not take back; schema 12: the KAS of an order's genesis output, `orders.genesis_value`, and a pruning that keeps
the proof of a token's program; schema 13: the plain outputs of the recorded transactions, `recorded_outputs`, from which the network fee of
a record without input values is resolved, 7.6a; schema 14: the transaction ids, programs and roles of the token holdings and the order and
tokens of a pair fill stored by integer, `txs` and `programs`, below). Two partial indexes came later within schema 13, `order_utxos_live` (the unspent order UTXOs)
and `order_events_closes` (the closing events), which keep a fill's refresh one seek each however many fills its order had: the first start
of a build that has them builds them (`CREATE INDEX IF NOT EXISTS`), with no migration and no version change. The table `book_quotes` (the top-of-book history, api-reference 3.23) came the same way (`CREATE TABLE IF NOT EXISTS`). A database written before schema 5 (its `orders` table has the old `lot_units` column) is refused untouched by every
writer and reader: move it aside and replay (above). **A database of schema 5 to 13 is refused untouched as well** (`database ... is of schema N: this build reads
schema 14 only`): its tables have other columns, so no start-up repair can bring it forward. `kobd db migrate` (7.6a) brings it to schema 14 in one offline run, and
**from then on a build of an older schema refuses the store** (a newer schema is refused by every build), so the way back to the older build is the
`index.sqlite3.before-migrate` file `kobd db migrate` keeps (or a backup taken before). An old configuration's `[receipts]` table is ignored. Roll indexers out before
wallets whenever the KOB1 payload version changes: an indexer refuses a payload version it does not know, so it would list
none of the orders the new wallets place (`docs/ops/release.md`, section 7).

#### 7.6a Compact storage and schema upgrades: `kobd db migrate`

```
systemctl stop kob-index                                           # the writer lock: nothing else may write the directory
kobd db migrate --data-dir /var/lib/kob-index                      # 19 minutes on the 8.5 GB soak store (below)
systemctl start kob-index
rm /var/lib/kob-index/index.sqlite3.before-migrate                 # once the executor has run on the new store
```

One run takes a store of schema 5 to 13 to the current schema, 14: a store of schema 5 to 12 is first brought to schema 13 (a store of schema 9 to 12 by the short way below, *Schema 9 to 10*, *Schema 10 to 11*, *Schema 11 to 12* and *Schema 12 to 13*) in `index.sqlite3.migrating13`, then compacted to 14 (*Schema 13 to 14*). **The old store is not altered**: a new file, `index.sqlite3.migrating`, is built beside it and
replaces it only when it has been verified, so a run that fails or is stopped leaves the old store as it was (the next run deletes the partial file). In order:
(1) **copy**: the tables are created from `schema.sql` (and the token-logo tables of `logo_reports.sql`, whose rows no chain gives back, are carried over) without
their indexes and triggers and filled from the old store in bulk (`INSERT ... SELECT`, about 7 minutes) through views that give every layout the shape of schema 7: the values the
orders name get the first `ids`, the most used first, then the other tokens and the holding owners; the orders get their integer ids (in the old row order) and name their
maker, templates, extension commitment, token and quote token by id; every row that named an order, token or owner by its 32 bytes names it by the integer, the four packed columns (`order_utxos.state`, `token_holdings.state`,
`orders.genesis_state`, `order_events.detail`) are written in the packed form (a value an earlier build wrote whole is packed, a packed one is decoded and packed again),
and the event ids, the sequences of the autoincrement tables (an id is never reused: a sequence above the last id stays above it), the blocks, candles, pair fills, flags, KCC-23
rows and the meta keys are kept as they were; a table the old store has and this build does not know is refused; (2) **indexes**: the indexes and triggers of `schema.sql` are built over
the loaded rows and the row counters and program counts are counted once (40 s; the counters are compared with the ones the old store kept); (3) **verification** (12 minutes): per
table the rows of the old store (states decoded, ids as the 32 bytes) and the rows of the new one (joined back) are hashed in the same order and compared with their counts; a
row that does not come back identical, a row whose order or token does not exist (the integer layout cannot hold it) or a count that differs stops the migration with the old store untouched; the new
file must also pass `PRAGMA quick_check` and open as a store of this build (75 s); (4) **swap**: the old file becomes `index.sqlite3.before-migrate`, the rollback, and the new file takes
its place; (5) the sealed record-log segments are compressed (the newest stays whole; a rotation compresses the segment it just sealed from now on,
which holds the writer for about 3 seconds per 256 MiB segment; zstd since 2026-11-19, and step 5 then also recompresses the gzips of
an older build, 7.6c). `--no-compress-log` leaves step 5 out. A store that is of schema 13 already is left as it is. In step 1 a fill event also gets its fee
(schema 10): `floor(amount x tip / scale)` at the tip the order had at the fill, the tip the next in-place amend of the order replaced
(`detail.previous.tip` of its `amend` event) or else the order's own, which is what the processor writes; its executor stays unknown. Step 2
also counts the activity totals once and checks that the minute and hour buckets add up to the events.

**Disk.** The old store (kept), the new store (3.11 GB for the 8.48 GB store) and the temporary files of the index builds (the sort of the largest index goes
to the system temporary directory; `SQLITE_TMPDIR` moves it) exist at the same time: **the free space fell by 3.1 GB at most beyond the old store, so plan 4 GB free for the soak store**
(the new store is about 37 % of an 8.5 GB schema-5 store, 62 % of a schema-7 store and 79 % of a schema-8 store), and the rollback file keeps the old store's size until you delete it. Memory: a 256 MiB page cache.

Measured on a copy of the TN10 soak executor (8.48 GB database of schema 5, 2.3 million order UTXOs, 3.7 million holdings, 1.1 million orders, 3.5
million events, 3.1 GB log), in one run: copy 400 s, indexes 35 s, verification 588 s, check 60 s, log 32 s, **1,118 s in all** (a store of schema 8 of the same data: 1,015 s); the store 8.48 -> **3.11 GB**, the sealed log
segments 2.95 -> **0.90 GB** (3.3x). Every one of 1,010 read-API calls (books, orders, events, fills, holdings, candles, trades, stats, depth, pairs,
snapshots, exports) and the logical content of all 19 tables returned the same JSON / digest on the migrated copy as on the store of schema 5
(`cargo run --release -p kobd --example read_digest -- <index.sqlite3> <tokens.json>`, run with the build before and the build
after; the harness reads every layout). Their times are the same as on the same data in schema 8 (alternating runs: an order's page about 0.5 ms and a token's 24 h stats about 15 ms on a warm cache, the books and the market reads equal, none slower beyond noise; the first design of schema 9, which also dropped the covenant id from the order-list indexes, made every
price basis of a token with imported orders 5 to 12 ms slower and was not kept). The write path costs nothing measurable: `kobd db replay` of the first 222,836 frames of that log (a
store of 57,642 orders and 335,000 holdings) took 1,056 s with the build before (schema 5) and 940 s with this one (the stores: 536 and 225 MB), and the two stores are table for table the same with their
ids joined back and their columns decoded. Reading the compressed log (the chain check at every start,
`replay`) costs about half a second per 256 MiB segment.

**Schema 9 to 10.** A store of schema 9 keeps every table as it is: it is copied with `VACUUM INTO` into `index.sqlite3.migrating` (from a
read-only connection; the old store is not touched), the fill events get their two new columns and their fees (`floor(amount x tip / scale)` at
the tip in force at the fill, as above), `schema.sql` adds `scripts`, `activity`, `actors`, their indexes and triggers, the totals are counted
once and checked against the events, every table of the old store must hold as many rows in the new one, and the new file must open as a store of
this build and pass `quick_check`; then the swap and the log step as above. Only the fills' rows are rewritten. The executors of the fills it
already holds stay unknown (the record log of the past has no payer sections, see the record log above): `GET /v1/stats` counts the executors of
the fills indexed from then on. Measured on a copy of the TN10 soak index (index-a, 2026-11-09: 3.98 GB, 1.43 million orders, 4.45 million
events of which 1.51 million fills and 0.79 million amends, 5.09 million holdings): **82 s in all** (copy 22 s, fees 22 s, totals 4 s, row counts
1 s, open and `quick_check` 33 s), a peak working set of 440 MB, free disk the size of the new store beside the old one (the data directory
peaked at 9.3 GB with the 1.24 GB log; no temporary files), the store 3.98 -> **4.05 GB** (+1.8 %: 55,685 minute and 962 hour buckets, 42 makers,
the fee column). The fees it computed equal `amount x tip / scale` at the orders' current tips for every one of those fills (their amends did not
change a tip after a fill), 10,130,330,868 sompi in all; the 75,962 fills an import tool wrote without their orders' tips count 0, as before.
Started as an indexer on the public nodes, the migrated copy caught up the 30,000 DAA (50 minutes of chain) its snapshot was behind in under
4 minutes and served `GET /v1/stats` in 2 to 4 ms for all time, 1D, 7D and 1M, 21 ms for 1Y or `since=0` (the seek for the range's first block
passes the 75,962 imported events without a block), cold or warm, where the schema-9 index-a took 8.8 s for all time (fees `null` past the cap) and
1.8 s for 1D; the 1D figures of the two were the same.

**Schema 10 to 11 (executor income and network fees).** Schema 11 records, per executor's transaction (a fill, a refund, a kill, an expiry, a
keeper's arm or trail, a merge: every spend of a tracked order but the maker's own cancel, amend or sweep), what it left to its sender and what it
paid the miners (`executor_txs`), and keeps their totals in the activity buckets (`GET /v1/stats`: `executor_income`, `miner_fees`,
`executor_net` with the counts of the transactions counted and not counted; api-reference 3.21). The income is exact from the records: the KAS of
the KOB order inputs (order UTXOs, their custody carriers) minus the outputs the covenants make the orders own or pay (`indexer::income`). The
network fee needs what the inputs held, which the record log keeps from this build on (format 5, above); for an older record the store resolves it
from the outputs it recorded (above), and a transaction not every input of which resolves has an unknown fee, counted as such. Schema 11 also keeps the all-time totals of a lean store whole: the pruning no longer takes back what it deletes
(`counters.orders_all`, `actors.kept`, the `meta` key `pruning` held by the pruning's transaction).

A store of schema 10 takes the short way, like *Schema 9 to 10*: `VACUUM INTO`, its triggers dropped and created anew, the new columns of
`activity` and `actors`, `executor_txs`, and the executors' transactions it already holds counted as of **unknown** income and network fee (one row
each, from its events: the store keeps no record of who owns their outputs), checked against the buckets; every other table keeps its rows. So
after `kobd db migrate` the history before the migration shows as "N transactions not counted" and only the transactions indexed from then on
are counted. **Operator step, by store:**

* **A full indexer with its record log** (the public read API, index-a): rebuild instead of migrating, so the income of the whole history is
  counted, and their network fees too wherever every input resolves from the recorded outputs (above):
  ```
  systemctl stop kob-index
  mv /var/lib/kob-index/index.sqlite3 /var/lib/kob-index/index.sqlite3.schema10
  kobd db replay --data-dir /var/lib/kob-index        # 7.6: a new schema-11 store from the log
  systemctl start kob-index
  rm /var/lib/kob-index/index.sqlite3.schema10          # once it serves
  ```
  (A public indexer that must not be down that long: migrate it first, `kobd db migrate`, and replay a copy beside it, then swap as in
  *Cut-over* below.)
* **An Executor's lean store** (no record log): `kobd db migrate` (offline, seconds); its history was pruned anyway. Deleting the store and letting
  the fast start rebuild it works too.

From then on a build of schema 10 refuses the store, and **a build before this one skips every format-5 frame** (nearly every frame with a fill):
roll back only together with the store and the log it had before.

**Schema 11 to 12 (pruning that keeps the API whole).** Schema 12 lets a store prune what no read needs (*Storage policy*, archive pruning)
without changing an answer: an order keeps the KAS of its genesis output (`orders.genesis_value`, which a re-listing reads once the genesis
UTXO row is pruned), and the `holding_programs_delete` trigger no longer takes back the proof of a token's program when the pruning (lean or
archive) deletes the holdings that proved it (before, a lean store could lose it: the token list, the listing rules and the standard scale
then changed). A store of schema 11 takes the short way: `VACUUM INTO`, its triggers dropped and created anew, the new column added and
filled from the genesis UTXO rows (one pass over the orders), every table keeping its rows. Seconds for an executor's lean store; for an
archive indexer the copy and one pass (a 2.3 GB copy of index-a, schema 10 to 12: 40 s in all, the copy 22 s, the check 8 s). **Operator step:** `kobd db migrate` on every store
(offline; the cut-over below for a public indexer). With `archive_pruning = true` (an opt-in since 2026-11-19; the default keeps every
row) the first start of the new build then prunes an archive store in the background (the first pass over index-a's history: minutes of
batches while it follows the node); run `kobd db vacuum` (7.6b) once afterwards to give the space back. A build of schema 11 refuses the store.

**Schema 12 to 13 (network fees of the history, own trades).** Schema 13 adds `recorded_outputs` (the plain outputs of the recorded transactions,
`indexer::outputs`, above): the input values a record written before 2026-11-12 lacks are resolved from it, so the network fee of such a
transaction is known whenever every one of its inputs spends an output the store recorded or tracks. It also flags the executors'
transactions in which the sender trades for itself (`executor_txs.own_trade`, `activity.own_n`; api-reference 3.21 `executor_income_own_trade_txs`):
their income is not counted in "Paid to executors". A store of schema 11 or 12 cannot tell which of the incomes it counted were own trades, so
the migration makes them unknown (the buckets count no income until a replay). The short way again (`VACUUM INTO`, the
triggers created anew, the table added empty; a store of schema 11 also gets the schema 12 steps in the same run). The table fills from the
transactions indexed from then on; the fees of the past need the history replayed: on a full indexer with its record log, `kobd db replay`
(7.6, and the *Operator step* of *Schema 10 to 11*) instead of `kobd db migrate`. A lean store needs only `kobd db migrate` (it follows the
node, whose input values every new record has). A build of schema 12 refuses the store.

**Schema 13 to 14 (compaction).** The token holdings were half the store: each row repeated two 32-byte transaction ids (its own and
the one that spent it), its program and role as text, and its key `(txid, idx)` was a second copy of the 32 bytes in an index. Schema 14
stores each transaction id a holding names once, in `txs` (`id`, `h`, `n`: the holdings that name it, kept by triggers, so the row goes
with its last holding and a pruned store keeps none it dropped), and each program name once, in `programs`; a holding names them by
integer (`tx_id`, `spent_tx_id`, `program_id`) and its role by a code (`role_code`: 0 owned, 1 custody, 2 stray, 3 bought). The lookup by
the 32 bytes reads `txs_h`, an index of their first 8 bytes (a third of a full index), and compares the row whole: an outpoint is two
seeks, as before. A pair fill names its order and tokens by integer (`order_id`, `base_id`, `quote_id`). Nothing else changes, and every
read answers the same. The view `token_holdings_named` gives the holdings in the columns of schema 13, for the `sqlite3` shell. On the
TN10 soak index (15 days, 3.2 GB) the migration takes 163 s and leaves 2.81 GB (13 % less); the holdings with their indexes go from
1.44 GB to 1.08 GB, the pair fills from 119 MB to 50 MB. `kobd db migrate` builds the new store beside the old one, copies every other
table as it is and reads every table back before the swap (an older store is first brought to the layout of schema 13 in
`index.sqlite3.migrating13`, which is then deleted). A build of schema 13 refuses the store.

**Cut-over of a public indexer.** The migration of a copy takes about a minute and a half for a 4 GB store, so the read API stays up while it
runs and is down only for the swap:

1. Copy the live store while it serves: `VACUUM INTO` from a read-only connection (`sqlite3 -readonly index.sqlite3 "VACUUM INTO
   '/elsewhere/data/index.sqlite3'"`, or `node:sqlite` with `readOnly: true`): a consistent snapshot, no lock held against the writer.
2. Run the new build's `kobd db migrate` on the copy (a configuration whose `data_dir` is the copy's directory). The copy's record log is not
   needed: copy none, or start with an empty `records` directory there (the migration only compresses sealed segments).
   (`kobd db compact-log`, 7.6c, recompresses the live log's gzips next to the running indexer, before or after the cut-over.)
3. Stop the live indexer (on the soak: create `run/HOLD-index-a`; the wrapper stops its child and keeps it down). Keep a copy of the live
   `records` directory's newest segment (sealed ones never change): the way back (7.) needs the log as it was.
4. Move the live `index.sqlite3` (with its `-wal` / `-shm`) aside and put the migrated `index.sqlite3` in its place. Its `records_next_n` is
   the snapshot's: the live log holds the frames the old build wrote since.
5. Bring the store forward from the live log without the node: `kobd db replay --onto-database` with the new build and the live
   configuration (the same `--tokens` allowlist, or the listing decisions of those frames differ): 15 frames in 9 s on the soak copy. Their fills
   have no executor (an old frame has no payer).
6. Start the new build as before (on the soak: point the wrapper's `BIN` at it, delete `HOLD-index-a`). It follows the node from the store's
   cursor; the soak copy caught up 50 minutes of chain in under 4 minutes, and its `/v1/health` says `following` once it has.
7. Back: the older build refuses a store of schema 10 and skips the format-4 frames the new build writes. Stop, put the moved-aside store and the
   saved newest segment back (deleting the newer segments), and start the older build: it re-syncs the blocks since the cut-over from the node
   (within the node's pruning window).

**What is not done, and why.** Folding `token_utxos` into `token_holdings` (they overlap for the custody UTXOs whose state was proven; there is no constraint that makes that
true for every row, and a strayed or unproven UTXO is only in `token_utxos`), deriving the `create` events from the orders (1.09 million events, about 0.17 GB net or 4 % of the file; the create item of an order would need an id of its own
in the event pages, which are cursored by event id, and the revert and lean paths read the rows) are left out (the record log's sealed segments have been zstd since 2026-11-19, below). What remains large (schema 9): the holdings (881 MB: the table 483, the `(txid, idx)` key 179, the five other indexes 219), the order UTXOs (605, of which the key 110) and
the order events (602). `ids` keeps a row per owner and token ever seen (65 bytes each); the lean pruning does not delete them.

The tools in `tools/soak` that read a database file directly (`chart-history.mjs`; `import-history.mjs` and `carry-history`, which copy the rows
of older stores into a stopped executor's) use the candles and the fills' prices, which are unchanged. They write a store of schema 14 (the executor must have migrated it first) and read a
source store of any layout. The two importers copy
`orders.genesis_state` and `order_events.detail` as they are: from a source of schema 6 or older (whole values) that is a valid row; a source
written by schema 7 or later has packed values that name dictionary columns (maker, token) the destination row may not have, so it must not be
imported that way.

#### 7.6b Giving the pruned space back: `kobd db vacuum`

```
systemctl stop kob-index                                           # offline: it takes the writer lock
kobd db vacuum --data-dir /var/lib/kob-index
systemctl start kob-index
```

The pruning (lean or archive) frees pages that SQLite uses again for new rows but never gives back to the file system: a lean store gives
them back as it goes (incremental vacuum), an archive store does not (it was not created for it). After the first archive pruning (opt-in) of a store
that kept everything (minutes of background batches once schema 12 runs: at `RUST_LOG=kobd=debug` the lines `storage:
pruned` stop saying `more=true`; `PRAGMA freelist_count` of a read-only `sqlite3` shell shows the free pages), most of its file is free pages: `kobd db vacuum` writes a copy of the pages in use
(`VACUUM INTO index.sqlite3.vacuuming`), checks that it opens as a store of this build and passes `PRAGMA quick_check`, and puts it in the
store's place (the old file is deleted). **Downtime**: the indexer is stopped for the copy and the check (a 2.3 GB copy of index-a: 11 s and
8 s on the soak host; it scales with the pages in use). **Free disk**: the pages in use plus a tenth (checked first: nothing is changed
without it), at most the size of the store. A run that fails or is stopped leaves the store as it was and only the partial copy, deleted
by the next run. It refuses a store of another schema (`kobd db migrate` rewrites the store without its free pages anyway). Once is enough:
what the pruning frees afterwards is a trickle that new rows take up.

#### 7.6c Compressing the record log: `kobd db compact-log`

The record log keeps the history for ever, so its store gets smaller only by lossless means. Since 2026-11-19 a sealed segment is kept as
zstd (`seg-*.kobrec.zst`) instead of gzip (`.kobrec.gz`): about a quarter smaller, and read faster. The frames and their chain hashes are
the same; `replay`, `info`, the start-up chain check and every other reader read plain, gzip and zstd segments alike. The writer
compresses each segment it seals as zstd; the gzips an older build left stay until they are converted:

```
kobd db compact-log --data-dir /var/lib/kob-index          # next to the running indexer: the gzips only
```

* **Next to a running writer** (its writer lock is held) it recompresses only the `.kobrec.gz` segments: the writer never changes a
  compressed segment, and it compresses its own plain ones after each rotation. No downtime. A reader that listed a `.gz` that is
  replaced meanwhile reads the `.zst`.
* **Offline** (the writer lock is free; it holds it while it works) it also compresses every plain sealed segment and removes the
  `seg-*.tmp` files a crash left. `kobd db migrate` does the same as its last step.
* **Crash-safe.** Each segment is written to `seg-<n>.kobrec.zst.tmp`, synced, read back and compared with the segment (blake3 of the
  bytes both hold), renamed into place, and only then is the old file removed. A stop at any step leaves the segment whole, in one form
  or two, and two forms read as the old one; the next run finishes it. Two compactions of one log never run at once
  (`records/kob-compact.lock`).
* **Cost.** About 5 s of one core per 256 MiB segment at a rotation (55 to 65 MB/s), 8 s for a gzip (its two reads and the check
  included), and the free disk of one compressed segment. Measured with `measure_the_compaction_on_a_copy` on copies of three sealed
  segments of the TN10 soak log (index-a, 2026-11-19): gzip 245.3 MB -> zstd 188.1 MB (0.77), 4.28x of the plain 805 MB (gzip 3.3x),
  24 s for the three; the log reads at 680 MB/s (gzip about 450). So the 1.75 GB log (21 gzips of 1.69 GB and a plain segment) becomes about
  1.35 GB in about 3 minutes. zstd 19 gains 5 % more at 2 MB/s, and a long window across segments nothing: neither is used.
* **The way back.** A build before 2026-11-19 does not read `.zst`: before running one, decompress the sealed segments
  (`zstd -d --rm seg-*.kobrec.zst` gives the `.kobrec` files it reads).

#### 7.7 Wrong network / DB

The database records its network; opening it with another `--network` is refused. A node reporting
another network id halts the follower (`gap`).

#### 7.8 Drill (run on TN10 before mainnet)

Kill the indexer for 48 h with `--retention-period-days=7` and recover (7.1). Then repeat with a
node retention shorter than the outage to force 7.4 and recover through the standby, and through
rebase plus import. Delete the database, replay from the log, and compare `export-orders` output
with the live instance (7.6). Restore a backup on a clean machine and compare against the live
instance.

### 8. Backups

* Record log: `records/seg-*.kobrec` is append-only; all but the newest segment are immutable (and since schema 6 kept as
  `seg-*.kobrec.gz`, since 2026-11-19 `seg-*.kobrec.zst`, the same bytes compressed: a rotation replaces the sealed segment by
  its `.zst`, and `kobd db compact-log` replaces a `.gz` by a `.zst` once), so incremental off-site sync (rsync, restic) is safe. Encrypt off-site copies. Verify a copy by
  running `replay` on a scratch machine and comparing `export-orders` output. **This is the asset
  that cannot be recovered from the node after pruning.**
* Database: `sqlite3 /var/lib/kob-index/index.sqlite3 "VACUUM INTO '/backup/index-$(date +%F).sqlite3'"`
  is consistent while the indexer runs (WAL). It is a convenience (it saves a replay); it is
  rebuildable from the log.
* The node database is rebuildable and needs no backup.

**Restoring.** Never restore the record log from a backup over a newer live log (the newer frames are the history the
node may no longer have); restore it only when the live log is lost. A database backup is older than the live log, and
the indexer refuses to start on it rather than cut the log back to the backup:

```
record log holds frames 10..500 that the database has not committed; ... the database is older than the log
```

Bring the restored database forward from the log (the log is read, never modified), then start as usual:

```
systemctl stop kob-index
cp /backup/index-2026-10-01.sqlite3 /var/lib/kob-index/index.sqlite3      # remove index.sqlite3-wal / -shm first
kobd db replay --onto-database --data-dir /var/lib/kob-index      # applies frames 10..500 to the backup
systemctl start kob-index                                                 # re-syncs the tail from the node
```

Each frame is applied in one transaction together with the database position after it, so a run that stops part way
(Ctrl-C, a full disk, a frame that fails) is simply run again and continues from the first frame it did not commit. The
first frame applied must continue the database: its start is the database's cursor, or the frame before it ends where the last
frame the database applied ended (a backup taken between two frames, after chain blocks without KOB transactions moved the
cursor; a database written by a build before this check has only the first test). A log of another history is refused and
nothing is applied.

**How long it takes** (TN10 drill of 2026-10-20, `docs/reports/TN10-TEST-2026-10.md` section 14): `VACUUM INTO` of the running
2.85 GB database 84 seconds; `replay --onto-database` of the frames since the copy a few minutes in all; a full `replay` of a
1.2 GB log (367,916 frames, 306,552 orders) 2,634 seconds (about 44 minutes), offline, with no output until it prints its summary.
To keep a public read server up during a rebuild, build the new store beside the running one and switch the tunnel
(`docs/ops/chart-server.md`, section 6).

**Backups on Windows.** `sqlite3` is not part of Windows: use SQLite's command-line tools from sqlite.org for `VACUUM INTO`, or
back up the record log only (it is the asset; `robocopy <kob-data>\records <backup>\records /E`) and rebuild the database from it.
A plain copy of `index.sqlite3` is consistent only while the indexer is stopped.

Or move the database aside and rebuild it from the whole log with a plain `replay` (7.6). `replay --onto-database`
evaluates only the frames it applies under the current allowlist and rules; after a change of either, prefer the full
`replay`. When the live log was lost and both come from backups, take the log copy no older than the database copy (a
log behind the database is refused, `the log was lost or replaced`); the node fills the tail since the backup, within
its retention.

### 9. Record log format

`records/seg-<first frame>.kobrec`, a sequence of frames:

```
u32 LE body length | body | 32-byte chain hash = blake3(previous chain hash || body)
```

The chain detects truncation in the middle and edits; segments rotate at `records.segment_bytes`. A sealed segment is kept as
`seg-<first frame>.kobrec.zst`: the zstd (level 9, with its checksum) of the segment file, frame for frame (the chain hashes cover
the frame bodies, so a compressed log verifies and replays the same). Builds before 2026-11-19 wrote `seg-<first frame>.kobrec.gz`
(gzip), which every reader still reads. The writer compresses a segment when it rotates to the next one, after it has read the
compressed copy back and compared it with the segment; the newest segment is never compressed. Two forms of one segment together
(a stop between the rename and the removal) read as the older form: `.kobrec`, then `.kobrec.gz`, then `.kobrec.zst`.
The body is one committed batch: the wall-clock time, the `start` hash of the request, the removed
chain hashes (tip-first), the new cursor, the chain blocks that carried relevant transactions (hash,
DAA score, blue score, timestamp), and the operator operations (`import`, `close_gap`, `adopt`). Each operation is
self-describing by its code: since 2026-10-02 an import (code 5) also carries the exit's entry (`parent`), and an adoption
(code 4) the node's DAA score of the adopted output, its custody and the token UTXOs the node still holds; the older codes 1
and 3 are still read (an old adoption then takes the cursor's DAA and closes every token row, as it did). A build from
before cannot read the new codes: replay such a log with this build or newer.
Integers are LEB128 varints, hashes are 32 raw bytes.

A relevant transaction is stored as a *reduced transaction*:

| Field | Content |
|---|---|
| `txid`, position | 32 bytes, position in the chain block |
| `payload` | the KOB1 payload (placement records), only for transactions that carry one |
| inputs | outpoint; for covenant inputs the covenant id and the DAA score of the block that created the spent output; for spent KOB orders: the template (one byte: the KOB1 kind code, with the high bit set for the KRON kinds and `0x40` for their delivery id_type 0 builds (`*KronD0`); logs written before the KRON family only hold codes below `0x80` and read back unchanged; a v2.4 log's receipt reveals, codes `0x07` / `0x87`, are read past and dropped), the revealed **state span**, the 4-byte dispatch tag and the small arguments (arguments over 40 bytes, the template prefix / suffix pushes and signatures, are elided) |
| outputs | value; for covenant-bound outputs the script public key and the binding (authorising input, covenant id) |
| token outputs | output index, amount and owner order id of every token output owned (KCC-20 scheme `0x04`, KRON `id_type` 2) by a tracked or freshly created order id |
| holdings | output index, token program (one byte) and the state span of every token output of a pinned program whose state the creating input (transfer leader, KRON columns, public-mint `mint` / `create`) revealed and whose script public key proves it (`GET /v1/token-utxos`). Present only when there are holdings: the top bit of the encoded position flags the section, so logs written before it existed decode unchanged |

A transaction is relevant if it carries a placement record (or a malformed KOB1 payload, recorded as a five-byte stand-in for
the `rejects` table; only placement records of a decodable payload are kept, at most one per output), spends a tracked order or token UTXO, creates
a token output owned by a tracked order, or creates a proven output of a tracked (allowlisted) token, or spends a tracked holding. Only chain blocks that carried relevant transactions, reorgs that
reverted a KOB row (a reorg of unrelated blocks changes nothing and is not logged: TN10 reorgs several
times an hour) and operator operations are logged, plus a checkpoint every `checkpoint_secs`. The log holds
no signature scripts, token programs, template code or unrelated transactions [F, tested].

### 10. Testing

```
cargo test -p kobd                      # unit + flow + recovery + e2e (no network)
KOB_SKIP_NETWORK_TESTS=1 cargo test -p kobd
cargo test -p kobd --test tn10_follow -- --nocapture   # live TN10 node, read only
cargo test -p kobd --test storage -- --nocapture       # prints the storage numbers above
cargo test -p kobd --test capacity -- --nocapture      # processing smoke (20 blocks of 300 tx), prints the numbers
cargo test --release -p kobd --test capacity -- --ignored --nocapture full_capacity   # 3,000 tx/s benchmark (section 3)
KOB_TN10_WRPC=ws://... cargo test --release -p kobd --test tn10_capacity -- --ignored --nocapture  # live catch-up by fetch_parallel
```

The flow tests build real transactions with the `kob-protocol` builders (real artifacts, real
KCC-20 programs, consensus covenant ids, validated by the rusty-kaspa script engine) and feed them
through an in-memory node: `flow_kinds` (ask, bid, market / IOC / FOK kills, Dutch and rising
auctions, day orders), `flow_cond` (arming next to a resting fill, triggered fills, the evidence rules, trailing, stop-band fills, OCO, stop
entries), `flow_ifd` (IFD / IFO both sides, exits, stop entries triggered next to their evidence, repeat cycles with
merges, the empty repeating entry, cancel all), `flow_strays` (strays, cancel-replace, forged and missing placement records), `flow_amend`
(in-place amends: the order keeps its id and custody and takes the new terms, a reorg restores the old ones, a forged, missing or
two-output continuation of a cancel is listed nowhere), `flow_follower`
(paging, errors, unknown cursors, gaps, the reorg window and the property that the incrementally
maintained database equals a from-scratch build and a rebuild from the record log under random
traffic (in-place amends included) and random reorgs; parallel fetch: windows applied in chain order, a reorg
discarding the windows past the fork with no orphan applied, the memory budget, split on timeout, the same property with
four windows in flight over a slow link), `multinode` (several nodes on one chain, one slow and one behind: the database
equals a clean replay; liars that alter an output, drop a transaction, alter a header or strip the spent outputs of a KOB
transaction are dropped and nothing they altered is applied), `recovery` (restart, replay, crash repair, export / import, reconcile),
`e2e_api` (REST + WebSocket on a socket). `executor_e2e` feeds the same chain data to the
matcher and the keepers through the store (Part A, A.5).

`tn10_follow` uses `KOB_TN10_WRPC` (default `ws://127.0.0.1:18210`: a testnet-10 node of your own), skips itself when
`KOB_SKIP_NETWORK_TESTS` is set or the node is unreachable (`KOB_REQUIRE_NETWORK_TESTS=1` turns an
unreachable node into a failure for nightly CI), and waits for `KOB_TN10_FOLLOW_BLOCKS` (default 3)
new chain blocks after catching up. `tn10_multinode` checks a `Full` window of a public TN10 node (`KOB_TN10_WRPC_OTHER`,
default `wss://boson-10.kaspa.red/kaspa/testnet-10/wrpc/json`) against the primary (`KOB_TN10_WRPC`): real header hashes and
transaction ids (v0 and v1) verify, a tampered copy does not.

### 11. Known limits

* Conditional (trigger) orders are indexed and queryable but not in the price books (`in_book` is for
  resting limits and if-done entries; an if-done stop entry only once armed: unarmed, nothing fills it at its limit before its
  trigger evidence, and its limit, below the market for a sell stop, read as a crossed book); use `/v1/orders`. A database
  written by an earlier build is corrected at start-up (`backfill_stop_entry_books`).
* No mempool tier. The kill switch is the executor's `--pause-file` (Part C); it stops the matcher,
  the keepers and (in the Executor) the x402 facilitator, not the indexer.
* A bid's remaining amount is an upper bound derived from its escrow (its buying power; its quantity is a budget).
* After a gap adoption the order's custody is unknown until its next spend, so the order is not
  listed until then.
* `GET /v1/token-utxos` lists holdings whose state a transaction revealed; genesis outputs of an issuance are listed only when the genesis named them in its payload (KOB creations from this build on; 5.1).
* KRON tokens held by `id_type` 0 (pubkey) or 1 (script hash) are outside KOB (the builders refuse them); only
  custody (`id_type` 2) and address-presence (`id_type` 3) tokens are handled.
* Covenant ids of if-done exits are taken from the node (consensus-derived); placement-record
  genesis ids are recomputed.
* A `removed` list with no `added` blocks (only possible with `minConfirmationCount`) is retried
  rather than applied (under a batch window: the window widens first).
* Every accepted transaction of the chain crosses the link (about 1.35 KB each at `High`); the node offers no filter
  (section 3, *Bandwidth*). An indexer on a link slower than the chain cannot catch up, however its batches are cut.
* The write path is single-threaded: about 0.5 ms per KOB transaction (placement verification, state derivation, rows),
  so a chain carrying only KOB transactions is followed up to about 1,800 tx/s on one core of the reference PC (section 3,
  *Processing capacity*); realistic mixes are far below that.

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

`--no-arm` turns updates off (triggered fills stay). The indexer's events name the evidence (`detail.evidence`, Part B).

### Bid delivery

A delivering bid or pair order carries a mode (`docs/design/bid-delivery-spec.md`). Mode 0: each fill makes a new token UTXO
for the maker. Mode 1: the fill adds the bought tokens to the order's bought-custody (one extra token input once it exists, one
output), and the maker gets them when the order ends, is refunded or cancelled, or claims them. Mode 2: the fill may top up the
maker's receive UTXO (the token's first input; at most one top-up per token per transaction) and keeps `topupTip`; a fill of
`n` at most the UTXO's threshold, or a second top-up, delivers plainly. The matcher counts the bought-custody and the receive UTXO
as token slots, and `pair_keeper_tips.json` / `compute_budgets.json` carry the delivery shapes.

### Pair orders

A pair order of tokens A / B (`KobPair`, `KobCondPair`, `KobIfdPair`; one template each for both sides and both families,
`order-types.md`) quotes token B per whole A and enforces only its own guarantees (founder option 2): an ask receives at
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
goes to the pair ask's delivery, the batch earns nothing, and the crossed book is not matched. The owner's decision
(2026-10-06): an operator may take such a surplus into its own key and count it as income (`matcher.md` §3.5). The pair ask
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
from the fraction of its own transactions that lose races: 1 while it loses none (alone, it plans exactly as the reference
planner, every unit in one transaction sequence), about one half against one other executor, one third against two, never
below `--select-min-share` (0.1). While it samples, each unit goes in transactions of its own, so a lost race costs that
unit alone. Inside a unit nothing is random: priority classes, price → tip → age and every user guarantee are the reference
planner's. The keepers sample their due kills, refunds and closes the same way (weight: tip per byte), with their own share;
a job due for the bound is built by every keeper. `--no-weighted-select` turns it off (deterministic, as before);
`--select-seed` fixes the random source (otherwise seeded from OS randomness).

Keep several funding UTXOs while competing (`--funding-target-utxos` at least the number of units a tick usually takes): the
transactions of a tick spend them in turn, and one funded only by the change of another unit's transaction is lost with it.

On a simulated race (`crates/kobd/tests/matcher_select.rs`; six token books, 200 one-second ticks) the share of
transactions lost to races falls from 50 % to 15 % with two executors, from 67 % to 25 % with three and from 80 % to 41 %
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
  (default 1,000 sompi per gram; a lower value than the floor means the floor).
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
  twice that) reaches about 680 sompi per gram. Subsidised jobs are logged (`keeper job subsidised from the operator's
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
FOK range, the dust bound of a partial fill): an all-or-nothing ask larger than the holding counts for nothing (audit
2026-11-23 D-1). An ask also counts only when one fill of it ranges over at least half the amount, from its minimum fill
to the most one fill takes (its `maxFill` and dust bound), and only when it is not FOK: an ask that sells to buyers of one
size only is the poster's own sale (R2D-1, R3D-1). And it must have been open to every buyer at the price it now offers
for at least 600 DAA (about one minute): from the latest of its UTXO's DAA score plus its TWAP `interval`, its custody's DAA
score and its `activeFrom`, the exposure the covenants measure for a stop's evidence (R4D-1). An ask placed, filled or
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
spends an output the store tracks (R9-K, `docs/spec/indexer-lanes.md`; the coinbase lane is never read), must fold into the tip a KIP-21 lane proof (`getSeqCommitLaneProof`) shows against the last chain block's
`accepted_id_merkle_root`, so no native transaction can be hidden or added; and the signature scripts of every
transaction that can matter to KOB must match its merged block, whose transactions must match its `hash_merkle_root`
and which must be in the merge set of the chain block that accepted the transaction (a direct parent, or found below one
of its other parents through headers that hash to the parents named, at most 128).
A batch that fails is refused, logged, not applied, and the node at fault is given up (a public node) or alarmed (a
named one): the node that served a proof, header or block that fails on its own, else the node that served the batch. The
difficulty floor is a heuristic against trivial `bits`, not the node's difficulty adjustment; on testnet-10 the proof of
work itself is cheap. Its targets are stored once a minute (`meta` key `chain_proof_floor`) and read back at the start
when within 36,000 DAA of the cursor, so a restart keeps the floor (`chain_proof.floor_headers` in `/v1/health`). Cost: one kHeavyHash per chain block, one lane proof call per lane per batch, `Full` verbosity
(about 1-4 % more bytes than `High`), one `getBlock` per merged block holding a KOB transaction. The calls of a batch go
out together, 8 at a time over as many connections, and a window from another node is compared with the primary
meanwhile, so a batch waits a few round trips to the primary, not one per merged block (one by one, about 0.3 s each to a
remote node, they held the follower to 1-1.5x chain speed on the TN10 soak). Left to the node: a lane other than the
native one that a batch hides entirely (until it next shows up), and the spent outputs attached to inputs, which are
read for untracked trigger evidence only: a spend of a tracked output is read from the store's own output, looked up by
outpoint.

**Lane load** (R9C1-H1, R9-K).
- **The lane rule.** KOB state is created only by native-lane transactions. A transaction on a KIP-21 user lane can only end
  what the index tracks (`docs/spec/indexer-lanes.md`), so a user lane is proven only where it spends a tracked output. A
  flood of junk transactions on lanes of their own costs the index no lane proofs.
- **What still costs proofs.** Each proven user lane ends one tracked output made earlier on the native lane, at two lane
  proofs. The bound is in `docs/ops/api-bounds.md`, *Lanes*.
- **Against a remote node** (the supported setup: RPC only, someone else's server).
  - The node has no batched lane-proof call today, so each lane costs two calls of its own.
  - kobd proves what still needs proofs at about `8 / (2 × call time)` lanes a second: about 13 a second at 0.3 s a call, 4
    a second at 1 s.
  - So each lane an attacker makes proven delays the index by 75 ms at 0.3 s, or 250 ms at 1 s. Each such lane ends one
    tracked output the attacker made beforehand (the cost table of `docs/ops/api-bounds.md`, *Lanes*).
  - Delaying it past the node's pruning depth (30 h) takes about 1.4 M such outputs at 0.3 s (about 1.4 M KAS at 1 KAS
    each, refundable), or about 0.43 M at 1 s.
  - A shorter burst falls behind (`catching_up`, the cursor's true age shown) and recovers at the same rate.
- **Calls in the normal case go down.** A window that shows no spend of a tracked output on a user lane proves the native
  lane alone: two lane proofs. Before, it proved every lane it showed, two each.
- **Optional: a node next to the index.** An operator may run one on the same host or LAN. Its lane-proof rate is an
  estimate until measured: 2,000 to 8,000 lanes a second at 0.5 to 2 ms a call.
- Consensus allows at most 500 new lanes a second.
- **How an operator tells lane load from a slow node.** `/v1/health` `chain_proof`:
  - `lanes_pending` (lane proofs still to fetch for the piece in progress), `lane_proofs_answered` rising, and
    `lane_proof_failures` flat mean lane load;
  - `lane_budget` (lanes a piece takes, from the measured call time: 4,096 against a fast node, down to 64 against a slow
    one);
  - `user_lanes_proven_total`;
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
halts. The recovery past a gap (Part B 7.4) likewise moves the store only when the synced node still disowns the cursor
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
* **The authority's copies of KOB transactions** (audit 2026-11-23 C-H1). Transaction ids do not cover signature scripts,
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
  and starts the clock again, and so does a failure more than 120 s after the previous one (a new streak, R3C1-L2). A
  difference is never this case: it applies nothing, as above. Only a lying authority gains from unchecked copies. It cannot
  forge a copy, but it can make the windows large (a sequential window doubles while the authority answers fast, up to
  2^20 blue score or 256 MiB), so a comparison that gets no copy shrinks the follower's window as a timeout of the authority
  does (to a quarter, R3C1-L1). A failed copy also backs the node off (5 s, doubling), so within the 120 s it is asked
  for the window, a quarter and a sixteenth of it (30 s each), and the window grows again only after a comparison succeeded. The 120 s are the
  exposure the id check accepts already. **What can matter, and the extra load** (R2C-M2, R2C-L2): a transaction matters when it spends a tracked
  output, carries a token output of a traded or allowlisted token, or holds a KOB1 placement record whose output carries the
  record's order script under a covenant binding. Any other KOB1 payload (one that does not decode, a note, a sweep or an
  amend next to no tracked order, an order record no output carries) is read from the payload alone, and an order record no
  output carries is recorded only within the same bound as an undecodable payload (256 per reorg window, as the stand-in
  `KOB1\xff`). So forcing work takes a real placement per transaction, but not more capital: a maker's cancel constrains no
  output, so one transaction can cancel the previous order (a tracked input) and place the next one, reusing the same KAS
  carrier (about 0.1 KAS). Flagging every chain block costs about one network fee per block (R3C1-L3); the load per window
  stays bounded as follows. In the worst case, a flagged transaction in every chain block of a window: one `getBlock` per merged block that
  holds one (from the authority), and from the cross-checking node at most 4 window requests per window, or, past 4 runs,
  one copy of the window from its first flagged chain block to its last (at most one extra copy of the authority's window,
  each answer at most 256 MiB, asked one after another). The referee is asked the same only on a difference.
  **Whether the chain authority keeps up** (R2C-M1, R3C1-M1, R4C1-M1, R5C1-M1, R5C1-M2, R6C1-M1): decided from two
  things only, the header time of the cursor's chain block as it was verified when the block was applied, and the local
  clock. No field of any answer of the authority (its sink, its virtual DAA score, "more follows", an empty answer, how
  long it takes to answer) and no claim of another node enters it. The *lag* is the local wall clock minus that header
  time, and it is judged **every second**, inside a step as well as after it: between two commits the cursor time stays
  as it was, so a lag that rises above the tolerance while the authority holds an answer back is seen while it is there,
  not only at the bottom of its sawtooth right after the next commit (R6C1-M1). While it is at most **90 s**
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
  says, and so are the backoff after it and the pause between polls (R7C1-M1). While the authority is asked at the same
  time as another node (lane proofs while the copies are compared), the time is the authority's. A wait given up in the
  middle (the step aborted) leaves no label behind (R7C1-M2), kobd's own work is never given up half done, and the
  bookkeeping of a batch already in the store (the cursor's time, the health report, the floor, the notices) is
  finished before a step can be given up (R7C1-L1). **A backstop bounds the mix:** a period that began more than **30
  minutes** ago by the wall clock (`PERIOD_WALL_MAX`), the lag still above 90 s and not fallen by at least 90 s in those
  30 minutes (`PERIOD_WALL_GAIN`: the cursor advanced less than 31.5 minutes of chain), fails whoever's time it was: the
  authority is handed over, or with no other node `/v1/health` says `failing` (and no step is given up for it). It
  judges progress, so an honest catch-up on a slow host, which gains on real time however much of the time is kobd's
  own, passes it (R8C1-L1). **The chain's own proving load is no failure of the node** (R9C1-H1): a period in which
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
  after it was deposed) carries them on (R7C1-L2). A node that swings the lag above the tolerance and back within each period (each swing must be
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
  nothing and costs nobody anything (R4C1-M2). A node other than the authority that claims a window is larger than the
  size it was asked for loses that window: it goes to the next node (the authority last), and the node backs off; only the authority's own answer that is too large splits a window, so another
  node cannot shrink the windows of a catch-up the authority is judged by (R6C1-L3).
  **A window from another node whose KOB transactions differ from the authority's copy** (R4C1-L1): when the authority
  is a public node, its copy is only vouched for by ids, so the referee (or a third cross-checking node) decides before
  anyone is given up, as for the authority's own windows; with no third node, nobody is given up yet and the difference
  counts towards replacing the nodes. A named authority drops the other node at once.
  **Window answers** (R2C-M5) take at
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
  `kob_indexer_cross_check_alone_seconds_total`: an authority that keeps making itself run alone shows there, R6C1-L4).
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
order, is caught. (**Accepted**, founder decision 2026-11-11, mainnet included, audit M-7: no funds are at risk, since the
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
resolver's or the public pair, can invent a payment and the merchant delivers for nothing (audit X-2). `node: "resolver"` is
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
| `--fee-max-rate`, `--fee-max-tx-kas` | 1000, 1 | the highest rate the estimate may set; the most one transaction pays (0: no cap), never below `--fee-rate` |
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
| `kob_select_share_match`, `kob_select_share_keep` | the share of the optional work the matcher (the keepers) takes per tick: 1 alone, about `1 / n` against `n − 1` competitors; at `--select-min-share` for long: an executor that takes everything competes for the same books |
| `kob_select_taken_total`, `kob_select_deferred_total`, `kob_select_overdue_total`, `kob_select_units_total`, `kob_select_sampled_ticks_total` | the matcher's selection: units drawn, left for later, taken by every executor at the starvation bound, judged; ticks that sampled. A rising `overdue` share: the executors leave too much (lower `--select-max-defer-daa`) |
| `kob_select_keeper_taken_total`, `kob_select_keeper_deferred_total`, `kob_select_keeper_overdue_total` | the same for the keepers' due jobs |
| `kob_select_ceded_total` | orders this executor left for later that another transaction took first: races not run (the proxy of the collisions avoided) |
| `kob_select_lost_steps_match_total`, `kob_select_lost_steps_keep_total`, `kob_select_enabled` | steps that lost a race; 1 while the selection is on |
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
would bring a fresh budget (R4F-2).

**Exit for the supervisor.** `kobd --executor` ends with exit status 1 (`exiting so that a supervisor restarts the
executor`) when its indexer stays stopped (`stopped`: its record log could not be written) or cannot write its database
(`storage_error`) for 3 minutes, or at once when its read API stops serving; a read API that cannot take its port fails the
start. Run it under a supervisor that restarts it (A.3; on Windows the archive's `kobd-supervise.cmd`, quickstart 6).
`kobd --indexer` ends with exit status 1 when its follower task ends on its own (a panic), so that it is restarted. When
the follower ends again with the same reason at the same cursor right after a restart (`<data_dir>/follower-died.txt`
notes the last one; a clean stop removes it), a restart would only repeat it: the process then stays up, its read API
serving with `/v1/health` state `stopped` and the reason, until you stop it (audit R2C-L4). A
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

## Accepted risks (founder 2026-11-12)

The executor's product-readiness audit (rounds 1 to 4, closed 2026-11-12) left these Low findings open on purpose. Each was
accepted by the founder with the reason given; the rest of its Lows were fixed. M-7 (the authority's transaction bodies are
not cross-checked) was accepted on 2026-11-11 (Part C, *Node*); since 2026-11-23 (C-H1) the bodies that can matter to KOB
are compared with the cross-checking node whenever one vouches, and the rest of M-7 is the single-node case Part C names.

| Id | Risk | Why it is accepted |
|---|---|---|
| R4-L-2 | A lying public authority that fabricates its sink, or also lies in `getBlock`, is never held to account (the R3-M-2 residual): the runner plans nothing while it stays the authority. | DoS only, no loss; it cannot be decided with two nodes; a restart re-rolls the pair. The same class as M-7. |
| R3-L-5 | The data-directory check compares paths lexically only. | It covers the shipped layouts and the documented mistake, with no false positives. |
| R2-L-3 | Request timeouts on a slow link count as strikes against a public node. | A replacement, not a loss (accepted for TN10); revisit with mainnet catch-up measurements. |
| R2-L-6 | A matcher batch gets no fee bump while it waits. | The batch is retired by the resend gates (R2-M-2), and its orders return to the book. |
| R2-L-8 | The release has no out-of-band signature. | Attestation pinned, no out-of-band signature (no paid code signing, by decision). |
| R2-L-9 | Persistent per-method errors of a node are not judged. | The node keeps failing the step; timeouts and sync are judged. |
| R2-L-10 | Key file paths in OneDrive or Dropbox folders. | Covered in the docs only. |
| L-4 | Maintenance merges are not gated. | Accepted on mainnet (the pinned program allowlist); the TN10 cost is unverified. |
| L-5 | The plan is computed again every tick. | Bounded latency, not cost. |
| L-6 | `--max-tx-bytes` defaults to 0. | The half-search recovers. |
| L-8 | `kobd withdraw` reads the coins from one public node, not a cross-checked pair. | A forged UTXO only invalidates the signature. |
| L-15 | The token-logo reports (`[logo_reports]`). | Off by default. |

## Fixed findings of the product-readiness audit

These fixed findings of the same audit were named in the comments of the matcher and the keepers. Each row gives the fix
commit and where the rule lives now.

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
strays it returns is rebuilt without them (finding K-7 of an earlier review) predates the public history.
