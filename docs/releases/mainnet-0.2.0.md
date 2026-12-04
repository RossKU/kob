# KOB 0.2.0, the first mainnet release (<date>)

> **DRAFT.** Version 0.2.0 is not cut yet. The workspace version is still `0.1.0`, and the tag `v0.1.0` (2026-10-28) is
> testnet-10 only. Fill in `<date>`, `<commit>` and the Hashes section when the tag `v0.2.0` is built
> (`docs/ops/release.md` 6).

Tag `v0.2.0`, commit `<commit>`. This note lists what an operator must act on since `v0.1.0`. The user-facing changes of
testnet-10 are in `tn10-2026-11-18.md`. The launch steps for the web app and index-main are in `mainnet-launch.md`.

**x402 is experimental.** x402 (the `kob-x402` crate, the facilitator in `kobd`, the client SDK `packages/kob-x402` and `docs/spec/x402-*.md`) is outside the mainnet launch review of 2026-11-23 and has no payment UI in the web app (it only has a read-only watch of an invoice's status, in the notification panel); it gets a dedicated audit of its own before it is recommended for real funds or its KCC-20 profile is proposed as a standard. Open findings: [docs/security/x402-open-findings.md](../security/x402-open-findings.md). Nothing in this release asks anyone to use it with real funds.

## Get it and check it

- The release has one archive per network and target: `kobd-0.2.0-mainnet-<target>` (`kobd`, `kob`, `QUICKSTART.md`) and
  `kob-0.2.0-mainnet-<target>` (`kob` alone). Targets: `x86_64-pc-windows-msvc` (`.zip`), `x86_64-unknown-linux-gnu` and
  `aarch64-linux-android` (`.tar.gz`).
- Check each download against the release's `SHA256SUMS` and with
  `gh attestation verify <file> --repo RossKU/kob --signer-workflow RossKU/kob/.github/workflows/release.yml --source-ref refs/tags/v0.2.0`.
- The binaries are not code-signed. Windows shows SmartScreen.
- `kobd --version` must say `mainnet build`, the release commit and the template generation below.
- A mainnet build refuses any other network. Use the `testnet-10` archive for TN10.

## Upgrade order

Indexers and executors first, then wallets and bots (`docs/ops/release.md` 7).

1. Upgrade every `kobd` (indexer and executor). Migrate its store (below).
2. Check `curl -s https://<indexer>/v1/health | jq '{version, commit, payload_version, template_generation}'`. It must say
   `0.2.0`, `<commit>`, payload `4` and `<16 hex>`.
3. Then the web app, `kob` and bots.

An older indexer does not list what new wallets write (for example curve orders and the token genesis record), nor any
order under this release's templates, and upgrading it later does not bring those orders back (*Template generation*,
below).

## Operator changes

### The daemon is `kobd`

- In `v0.1.0` it was `kob-executor`. Its files are now `kobd.toml`, `kobd.log` and `kob-operator.key`.
- **Do:** rename `kob-executor.toml` and `kob-executor.log`. The old names are not read.

### `--node` is now `--extra-node`

- `--extra-node URL` adds a further node (also `KOB_INDEX_NODES`, or `[[nodes]]` in the config).
- An extra node that hangs no longer holds the executor: it gets 3 s per call and four open calls, and it is left out while it
  is slow or has an alarm (`docs/ops/indexer.md`). The status line calls such a node `extra`; `cross-check` is only the
  second node of a resolver pair.
- The node itself is `--rpc-url` (`rpc_url` in the config). The default is `resolver`, a cross-checked pair of public nodes.
- A bare `--node` on a start or a database tool is a usage error: exit 2. A supervisor does not restart it.
- `kobd setup --node` and `kobd x402 --node` still name the node itself.
- **Do:** fix start scripts, units and supervisors before the upgrade.

### Store schema 14: `kobd db migrate`

This build reads schema 14 only. It refuses an older store and says to run `kobd db migrate`.

- **Do (offline):**
  1. Stop every writer of the data directory. The migration takes the writer lock.
  2. Back up `index.sqlite3` and the whole `records` folder.
  3. `kobd db info --data-dir <dir>` shows the schema.
  4. `kobd db migrate --data-dir <dir>`.
- From schema 13 it compacts to 14 directly.
- From schema 9 to 12 (and 5 to 8) it first builds schema 13 in `index.sqlite3.migrating13`, then 14 in
  `index.sqlite3.migrating`, then deletes the schema 13 file.
- Every table is read back and compared before the swap. A failed or stopped run leaves the old store untouched.
- The old file stays as `index.sqlite3.before-migrate` until you delete it. That is the way back.
- **Free disk:** the new store (about 3/4 of the old one), the temporary index files, and for a store older than 13 also the
  schema 13 file.
- Time: 163 s for a 3.2 GB TN10 store (2.81 GB after).
- Instead of migrating: `kobd db replay` rebuilds the store from the record log. Move the old `index.sqlite3` aside first.
- An Executor's lean store migrates in seconds. Deleting it and letting the fast start rebuild it works too.
- **An older build refuses a schema 14 store.** To go back, restore `index.sqlite3.before-migrate` and the log as it was.
- Details: `docs/ops/indexer.md` 7.6a.

### First start of this build: the live books are filled once

- The first start over a store that an earlier build wrote (also after `kobd db compact`, and after a store went back to an
  older build and returns) fills the live-book tables (`book_live`, `pair_live`) from the live listed orders and sets every
  row's fillable window, in one transaction, before the API listens. Later starts only check them (about 0.1 s).
- Time, measured on a synthetic store of 100,000 live listed orders on the build PC (Windows, the test profile `opt-level = 1`, so a release
  build is faster): 22 s, about 0.2 ms per live order. The TN10 soak copy (320 live orders, `docs/ops/indexer.md` 5.5)
  takes well under a second. The earlier code set each row in a commit of its own, 0.8 ms per row measured (80 s for
  100,000) before the API listened (R5F-2). While it runs
  the API is not up: the web goes to standalone mode and an Executor plans nothing.
- This build's book rules are version 9 (`BOOK_RULES_VERSION`, `crates/kobd/src/indexer/db.rs`). Version 9 bounds what one
  fill can take by the KIP-9 storage mass of the whole fill (every output the builder makes, with the operator's), not of
  each output alone; it adds the column `book_live.pay_floor` (a curve's least partial payout, used for its later steps);
  and it judges a bid's ending fill by the refund split the covenant makes (a remainder of 1 KAS or more goes back to the
  maker, the delivery keeps only its carrier). The rows also depend on the pinned templates and the listing minimum.
- **What the operator sees** at the first open of a store whose rows were decided under an earlier version (or under other
  templates, or another listing minimum): the store gains the missing columns, the log says `the live books are decided
  again: the rules behind them changed with this build`, then `set the fillable windows of the live books` with the row
  count, all in one transaction before the API listens (the time above). Orders whose partial fills no longer fit the
  storage mass are then shown only as far as a fill that fits takes them, and a bid whose ending fill cannot be built (a
  tiny delivery carrier with a refundable remainder) leaves the book. The first start also marks
  once which stored fills make a price (`order_events.priced`, one pass over the fills) and counts the KAS locked in live
  orders (`counters.kas_locked`); triggers keep both from then on. `/v1/metrics` gains
  `kob_api_read_budget_refused_total{route}` and `kob_live_book_undecided_rows_total` (rows whose decision failed: not open,
  the commit goes on).
- The same happens once more, at the first commit, when the listing minimum (`min_order_value_sompi`) or the book rules
  change: every row is decided again in that one transaction.
- **Going back to an earlier build is not supported once this build has opened a store.** An earlier build runs on it
  (schema 14; the new tables and triggers stay), but it decides the live-book rows it touches by its own rules and leaves
  them so, and this build does not see that it did: dust and orders no fill can take may then hold book places, and pair
  orders may be missing from the pair books, until each row's next change. Its `kobd db compact` also refuses the store
  ("the old store has a table this build does not know"). **Do:** keep the store from before the upgrade. `kobd db migrate`
  from the deployed schema 13 writes a new file and keeps the old one as `index.sqlite3.before-migrate` in the data
  directory: to go back, stop the indexer and put that file back as `index.sqlite3` (or rebuild with `kobd db replay`).
  If an earlier build did run on a store of this build, stop it and, before this build starts again, delete the one meta
  key that says which rules decided the rows: `sqlite3 <data-dir>/index.sqlite3 "DELETE FROM meta WHERE k = 'book_live_rules'"`.
  The next start then decides every live-book row again (the first-start time above).

### The record log is zstd

- Sealed segments are now `seg-*.kobrec.zst` (about a quarter smaller than gzip). `kobd db migrate` compresses them as its
  last step (`--no-compress-log` leaves that out). `kobd db compact-log` converts old gzips next to a running indexer.
- **A build before 2026-11-19 cannot read `.zst` segments.**
- **Rollback:** stop the indexer, run `zstd -d --rm seg-*.kobrec.zst` in `records` (the `zstd` command-line tool, not part of
  KOB), and put back the newest segment you saved. There is no `kobd` command that decompresses.
- Details: `docs/ops/indexer.md` 7.6c, `mainnet-launch.md` 7 *Rollback*.

### `archive_pruning` now defaults to `false`

- An indexer with `lean = false` now keeps every row. An existing store that pruned before **stops pruning and grows**.
- **Do:** to keep pruning, set `archive_pruning = true` in the indexer config (with `lean = false`).
  `spent_holdings_retention_days` (default 30) still applies.
- After the first pruning pass of a store that kept everything, run `kobd db vacuum` once (offline) to give the space back.
- `kobd db replay` follows the configured value.

### Rate limits for a public indexer

- The defaults (20/s, burst 60) refuse the web app's cold screens part-way.
- **Do:** for a public indexer, use at least this (`mainnet-launch.md` 5):

  ```toml
  [api.rate_limit]
  per_ip_rps = 200.0
  per_ip_burst = 3000
  global_rps = 2000.0
  global_burst = 4000
  per_site_rps = 400.0
  per_site_burst = 6000
  heavy_route_cost = 5
  ```

- Then `kobd config check --config <file>`: no `PROBLEM:` line.

### Logo reports and logo votes

- New: a wallet can vote thumbs-up or thumbs-down on a token's logo. The vote is a signed personal message: no transaction,
  no fee. The web app hides a logo by default once at least 3 addresses voted and the net score is -1 or lower. The viewer
  can show all logos.
- Anti-abuse: an address counts only if its first KOB history in the store is at least 7 days old (`min_history_secs`,
  604800) **and** earlier than the token's creation, so keys made for a vote, or after the token, do not count. It also needs a
  proof of work (20 bits), and one vote per wallet per 24 h. The indexer keeps every accepted vote with its signature. `GET /v1/logo-votes` gives totals, never voters.
- Reports of illegal images stay separate (`[logo_reports]`): they hide a logo at once until the operator reviews it.
- Both are off by default (the routes answer 404).
- **Do (public indexer):**

  ```toml
  [logo_reports]
  enabled = true
  origins = ["https://<your web host>"]

  [logo_votes]
  enabled = true   # empty origins: the [logo_reports] origins
  ```

- **With `cors_allow_origin = "*"` and no `origins`, no browser report or vote is accepted.** Requests without `Origin`
  (scripts, the GitHub form) are not affected.
- Other knobs: `[logo_votes]` `pow_bits`, `interval_secs`, `min_history_secs`, `per_client_per_hour` (20), `max_per_day`
  (20000); `[logo_reports]` `cooldown_secs`, `per_client_per_hour` (5), `max_per_day` (200), `max_pending` (20).

### Automatic creator lock: keepers release it

- New template `KobLockAuto`. A token creation can lock the creator's share until a date. After the date **anyone** may send
  the release. It can only pay the creator: the tokens, and the 1 KAS lock coin less at most 0.03 KAS.
- The web app's Create token now locks this way by default. Settings, *Manual unlock*, keeps the older signed lock.
  `kob token create --lock-until` does the same; `--lock-manual` gives the signed lock.
- `kobd --executor` keepers release due locks for a 0.01 KAS tip, 3 minutes after the lock time (the node's past median time
  lags the clock). The operator's smallest KAS input comes back with the tip. The fee comes from the lock coin, at most
  0.02 KAS and within `--fee-max-tx-kas`. A release the node did not take waits a minute.
- **Do:** nothing to turn it on. `--no-lock-release` turns it off.
- Anyone can also release by hand: `kob token unlock <token id>` (no key), or `--tip` with a key to take the tip. The web
  app's Portfolio has *Release now*.
- `GET /v1/creator-locks?due=<ms>` lists due locks.

### Template generation

- `template_generation` of this release: `<16 hex>`. Confirm the value before the cut. Master today builds
  `1d173db9af5e132b`: the pre-mainnet order templates, switched on on TN10 on 2026-11-26 (`tn10-2026-11-26.md`), without
  the testnet-only `*KronD0` kinds, which left the build on 2026-12-04 with no remaining template changed
  (`changes-2026-12-04.md`; the id was `c4539e787bb33105` before). The generation before the pre-mainnet templates was
  `2bbbdc9240abaf23`.
- **Every order template changed on 2026-11-26.** Every order refuses a KIP-21 user lane, a stop checks that the state of
  the order whose fill it reads is plain data, a sell order's custody needs a zero borrow guard, a refund needs tokens left,
  and a trailing sell stop stops at `MAX_STOP` (`tn10-2026-11-26.md`). The generation also hashes the automatic
  creator-lock template (KobLockAuto, `crates/kobd/src/version.rs`).
- **Every executor and index must run the release build**, on TN10 too. A build with another generation is not the
  release: its `/v1/health` and `kob_build_info` differ from the release's. A build from before KobLockAuto neither indexes
  nor releases the automatic creator locks.
- **An older build skips the orders of templates it does not know.** It does not list, fill, arm or refund them.
  A later upgrade does not bring back what it skipped: those orders stay unknown to that store. **Do:** roll the public
  index and every executor to the release build **before** anyone places orders on the new templates.
- Mainnet has no KOB orders under older templates, so there is **no migration window on mainnet**.
- On TN10, orders under the retired templates (the cancel-only table, `docs/spec/template-retirement.md`) can only be
  cancelled by their makers, in the current app or CLI. No keeper fills, refunds or kills them.
- After the upgrade, compare `template_generation` with the release's. A mismatch can also come from a lock-only change:
  then compare the `templates` of `deployment.json`.

### Behaviour changes

- **Maintenance no longer sells by default.** The operator's own token UTXOs are only merged; `--dust-sell` (also
  `KOB_DUST_SELL=1`, which also takes `true`, `yes` or `on`, or `[launch] args = ["--dust-sell"]`) turns the sale on, which accepts that its price floor comes from a
  book anyone can post into. `--no-dust-sell` is still accepted and does nothing.
- **The indexer judges the node it follows by the clock.** Whether the chain authority keeps up is decided by the cursor
  block's verified header time against the host's wall clock alone, judged every second (also while the node is
  answering): within 90 s it keeps up; above that its lag must fall by
  90 s in every 3 minutes, and once it has kept up it may spend at most 5 minutes in an hour above 90 s, or another node
  takes over (with a single node, `/v1/health` says so). Only the time kobd waits on that node counts: its own database
  work, a full disk or a slow cross-checking node is not the node's; which time is whose comes from kobd's own code, never
  from the text of a node's answer, and a stretch above 90 s that lasts 30 minutes by the wall clock without the lag
  falling by 90 s fails whoever's time it was. A window whose transactions use many subnetwork lanes is proven
  whatever their number: in pieces sized by what one step proves at the measured lane-proof time (at most 4,096 lanes,
  one chain block always whole), every lane proof fetched is kept across steps, and a period in which the lane proofs
  answered rise (each call within its 30 s bound) counts as progress, so a lane-heavy window is never thrown away by
  the progress rule. KOB never reads a coinbase (a coinbase whose blue score reads `KOB1` was refused before). **KOB state is created only by native-lane
  transactions** (`docs/spec/indexer-lanes.md`): a transaction on a KIP-21 user lane can only end what the index tracks (an order,
  a token UTXO or a holding it spends is closed; an order shows `lane_end`, with what remains on chain for its maker to import),
  its KOB1 records are not read, and a user lane is proven only where it spends a tracked output. A flood of junk lanes costs the
  index no lane proofs; before, every lane a batch showed took two. A lane proof a node calls "too deep" halts nothing: of a recent cursor it is that
  node's failure, of one older than the pruning depth a `gap` that is left by itself once a node serves the proof.
  `state`, `caught_up` and `within_lag_tolerance` (the executor's gate) and lean pruning now follow the cursor block's
  verified time; the node's DAA claim is shown, never used. A public node deposed for it that held back chain
  its successor then served is kept away 10 minutes, doubling up to 6 hours; nodes the operator configured are never
  kept away. The small node calls of each step (the sink, the DAG info, a header) now time out after 30 s. New in `/v1/health`:
  `authority_pace` (`keeping_up`, `gaining`, `failing`, `unknown`) and `chain_proofs_off`; `ok`, `/v1/health/ready`,
  `caught_up` and `within_lag_tolerance` are false while the authority is `failing`, and `caught_up` also needs the cursor
  block within 90 s of the host clock. **Changed:** `lag_seconds` in `/v1/health` and `/v1/health/ready` is now only the
  cursor block's age by the host clock (it was at least that, or the node's DAA claim when larger), so a node can no
  longer make the index look behind; it is `null`, and `ready` answers 503 `the cursor block's time is not known yet`,
  until that time is known. `lag_daa` stays, the node's unverified claim. New metrics `kob_indexer_authority_failing`, `kob_indexer_chain_proofs_off` and
  `kob_indexer_cross_check_alone_seconds_total` (also `cross_check_alone_secs_total` in `/v1/health`). On Unix kobd and
  kob take group and other write off the umask at the start, so the log, the data directory and `--state-dir` pass the
  start check whatever the shell's umask.
  **Do:** keep the host clock on NTP (within 30 s); a clock more than 90 s fast makes every node look behind. A network
  that stops making blocks now makes the indexer change nodes every few minutes until blocks come again; that is
  expected (`docs/ops/executor.md`, Part C, *Whether the chain authority keeps up*).
- **Standalone `kobd match` / `kobd keep` take `--state-dir`** (also `KOB_STATE_DIR`) for the in-flight journal and the
  keepers' subsidy window. Without it they keep both in memory only and pay no keeper subsidy. **Do:** add `--state-dir` to
  such units (`kobd --executor` is unchanged: it uses its data directory).
- **Keeper and refund tips follow the measured fees of the new templates.** A wallet's default tip is twice the largest
  measured keeper fee of the order's token program, rounded up to 0.001 KAS (`crates/kob-protocol/src/defaults.rs`). The
  values are per program in `crates/kob-protocol/data/keeper_tips.json` and per program pair in
  `crates/kob-protocol/data/pair_keeper_tips.json`. For the reference program `KCC20Ref`: keeper tip 0.024 KAS, refund tip
  0.038 KAS; a `KCC20Ref` pair order: 0.047 and 0.073 KAS. Read the files of the release; do not reuse older figures.
- **Merge costs are per token program.** The cost a wallet adds to a repeating if-done exit's tip for its merge now comes
  from `crates/kob-protocol/data/merge_costs.json`, per token program and per program pair (the largest measured extra fee
  of a merge, rounded up to 0.001 KAS); a program or pair missing from the table pays the largest. For `KCC20Ref`: 0.010 KAS
  buy-first, 0.018 KAS sell-first; a `KCC20Ref` pair: 0.029 and 0.035 KAS. `kob` and the web app read the same table.
- **A fill is bounded by the storage mass of the whole fill.** The matcher admits a fill only when the KIP-9 storage mass
  of every output the builder makes for it, with the operator's outputs at their largest, is within the limit. Before, each
  output was checked alone, and the executor planned fills the builder then refused. The bound errs toward refusing.
- **A bid's ending fill is judged by the refund split.** A remainder of 1 KAS or more goes back to the maker and the
  delivery keeps only its carrier, as the covenant does. A bid whose ending fill the builder refuses is no longer planned
  or shown as fillable.
- **An order's custody is named by the builders' rule.** The index and the matcher take a token output as an order's
  custody only with borrowing off and a zero borrow guard. Orders under retired templates keep their old rule. Before, a
  look-alike with another guard could be named the custody, and the maker's cancel and every fill of the order then
  failed. The rule applies to transactions indexed from now on (*Known limits*).
- **A Collected pair sell is planned with an exact receipt**, as the builder makes it. A better pair bid no longer nets its
  surplus onto such a sell; the surplus is planned only onto an order that takes it. Before, one large Collected pair sell
  at the best price could block the netting of its pair every tick.
- **The executor's gate reads its token outputs from the built transaction.** The profit check counts the carriers of the
  token outputs the batch builder actually made for the operator, not the plan's prediction of them.

## Changes for wallets, bots and CLI users

- **Direct fill.** A crossing order in the web app can fill from the book directly: the wallet takes the resting orders at
  their own prices, no executor, only the network fee.
  - A crossing limit and a FOK: *Fill now* by default. A GTC, GTD or day remainder rests as a plain limit. A FOK fills in
    one transaction or is refused.
  - IOC and market: sent to the executors by default (the covenant IOC and the auction). *Fill now* is one choice away.
  - Pair orders and ladders keep the auction.
- **`kob take --yes` needs `--token <covenant id>`** and a price bound (`--max-price` taking a sell, `--min-price` taking a
  buy). An order whose node-checked state trades another token is refused. Fix scripts that pass `--yes`.
- **`--lock-until`** is at most 10 years ahead (3,653 days). A unix time must be in milliseconds (13 digits).
- **Market-start guard.** A market or close sell, a buy worth 100 KAS or more, and a start far from the last fill need
  `--floor-price` (a sell) or `--ack-market-start`, also when the book is node-checked. The node proves the listed orders
  exist, not that the indexer hides none.
- `kob replace <id> --gtd WHEN` sets a new expiry, in place for a plain limit.
- `kob place` refuses an unlisted token whose decimals only the indexer names, unless `--decimals` gives the same value.
- `--key` was removed from every command (exit 2). Use `--key-file`, `--key-env` or `KOB_KEY`.
- **The public book leaves dust out.** `/v1/books` and `/v1/depth` show no order worth less than half the listing minimum to
  one fill (0.5 KAS by default) unless `include_dust=true` (then each such order or level says `"dust": true`); `dust_orders`
  says how many. An order no single fill can take (its tip above its price, a minimum fill above its maximum fill, a fill
  KIP-9 refuses) is in no book; a decaying ask is valued at its floor. The `/v1/tokens` counts count no dust. Book amounts
  are at most what one fill can take.
- **Charts are whole buckets.** `/v1/candles`, `/v1/quotes` and the pair candles move `from` down and `to` up to a bucket
  start. A lean store's candles may say `"truncated": true` (at most the newest 30,000 fills of the window are read).
- **`/v1/orders?status=`** may return a short (even empty) page with a `next_cursor` when the read in history order reaches
  its budget of 10,000 orders: follow the cursor until it is absent (the web app and `kob` do).
- `kob` refuses a malformed holdings cursor from an indexer instead of looping on it.
- **Every public read has a budget of work** (5,000,000 SQLite steps, 1.5 s of read time per request). A read past it is
  answered `503 read_budget` with `Retry-After: 1`; no honest read comes near it.
- **Books judge an order at the worst end of its window**: a rising bid by its first quote, a curve by its smallest valid fill
  at the mean price a taker pays (its depth is the sequence of its successive smallest fills: an ordinary curve shows every
  level, a bundle forced by its minimum fill shows at its mean price), a pair order by the least amount one fill
  takes at either end. Book amounts and prices are what a fill can take and trade at.
- **No public answer uses the node's claimed DAA score**: `confirmations`, `settled`, an auction's quote now and which orders
  a book takes as fillable come from the store's verified cursor, advanced by the clock, at most 90 s ahead.
- `/v1/pairs/{base}/{quote}/candles` answers `404` for a token no order names. `/v1/depth` says `truncated` and leaves out
  its worst level when two scales' prices round to one level.
- An order view that cannot be rendered answers `404`, never `500`, and such an order is in no book. A fault of the store
  itself (I/O, corruption, a full disk) answers `503 storage` with `Retry-After: 1`: retry, the order is not unknown.
- **New: `GET /v1/pairs/{base}/{quote}/orders?limit=&cursor=`**, the live orders of one pair, newest first, paged as
  `/v1/orders`; it reads only that pair's orders, so a client no longer reads both tokens' whole lists to find them.
- **`/v1/tokens` is paged**: `{"tokens": [...], "truncated": bool, "next_cursor": string | null}`, with `?cursor=&limit=` (at most
  2,000 open tokens a page). The first page has the registry's tokens, then the tokens the chain proves ranked by market presence
  (the KAS of their fillable fixed-price bids), then the other proven ones by age, then the tokens only placements name.
  `truncated` is true when a next page exists: follow `next_cursor` to read every token. **New: `GET /v1/tokens/{covenant_id}`**
  answers one token's view wherever its place is (the route for a token just created). A token's `market_scale` is its earliest
  listed order's scale, whatever unlisted orders came before it.
- `/v1/pairs` stays a bare array; when its scan of the oldest 20,000 fillable pair orders was cut, the answer carries the header
  `x-kob-truncated: 1`.
- **New: `/v1/token-utxos?owner=&token=&order=amount`**: the owner's live units of one token, the largest first, cursor
  `<amount>:<txid>:<index>` (what a holder can spend, whatever dust was sent to the address). The default order is unchanged.
- **New: `/v1/pairs/{base}/{quote}/orders?maker=<key>`**: that maker's own live orders of the pair (open or partial, listed or not),
  same shape and cursor, for a self-trade check.
- `/v1/stats?since=` says `"actors_truncated": true` when `traders` or `executors` of the range reached 50,000 (the counts
  stop there); the all-time counts are exact.
- A curve whose only fill KIP-9 allows is its whole rest is ranked and shown by that fill (never one unit at its low
  price), and a curve's depth stops at the level its executors cannot reach (its 8-level window past the table or below its
  tip).
- `kob` follows the live-order list to its end (up to 200 pages); a list it cannot finish raises the own-orders guard instead
  of being taken as whole. `kob orders`, `kob balances` and `kob sweep --all` follow their lists the same way and say when
  one is incomplete (see below).
- **The web app refuses a comma in every number field.** "1,5" and "1,500" are errors, because they mean different
  numbers in different locales; a dot is the decimal point. "1e3", "0x10", "+1", "1 500" and full-width digits are refused,
  "-1" is refused as negative, and ".5" and "5." read as 0.5 and 5. Before, the inverted price box read "1,5" as 15. The
  merge count refuses text that is not a whole number.
- **Prices and tips above 9 decimals show their step.** A token of more than 9 decimals is priced on a grid of 10^(d-9)
  sompi per whole token (10 KAS at 18 decimals). The price hint names the step, and a tip, a trail or ladder distance, or an
  amended tip off its step shows the rounded value with its step. The one-price sale link after a token's issuance fills the
  price box only when its price is exactly on the grid. At 9 decimals or fewer nothing changes.
- **Repeat merge costs are per token program** (*Behaviour changes*, above): a repeating if-done exit on a cheap program
  no longer pays the merge cost of the costliest one.

### Behaviour changes of round 8: `kob` and the shared builders

These are new refusals, exits and output that scripts meet. The builders are those of `kob-protocol`, which `kob`, the
web app (through `kob-wasm`), kobd and the tools share.

- **A custody is its order's exact state.** Every builder that spends an order's custody or bought-custody checks its whole
  state against the order's own: token, owner, amount, extension commitment (class) and no borrow setting. A unit of the
  token's covenant id of another class is a stray, never the custody. A cancel-replace's new order must pin the class of
  the tokens it takes.
- **A sweep never takes a custody.** A "stray" whose state is exactly a custody the order still pins is refused, with no
  exception: a twin of the custody (the same state at another outpoint) stays with the order, and its cancel takes it.
  An unbound curve is not swept. `kob sweep` says once when it leaves such a unit with the order.
- `kob cancel`, `sweep`, `replace`, `take` and `recover` take the custody's whole state from the order's own state and
  accept any node UTXO at that script; a view or file naming another custody is not trusted. With none on the node,
  nothing is built.
- **`kob cancel` takes every token UTXO the node shows owned by the order** (the custody's twins included), or refuses
  with "run `kob sweep <id>` first" (strays of another class, or more than one transaction's token inputs): exit 1, where
  it used to cancel and report them "left behind". `--abandon-strays` cancels anyway after naming each UTXO it leaves,
  which is then lost for good; `--yes` alone keeps the refusal.
- `kob replace` (a cancel-replace) refuses while the order owns strays of other tokens or of another class: sweep first.
- **`kob take`** refuses an order whose token program or class is not the market's. When no list names the class, the
  plan says the class is the order's own.
- **`kob recover --cancel`** shows the decoded transaction and fee before it asks, and says that strays the node cannot
  list are lost with the order. Where the node shows no custody of the state the order pins, it says so and builds
  nothing.
- **Text from outside.** `kob` shows tickers, names, server and node errors and the watch feed with control, line
  separator, bidirectional and invisible characters escaped as `\uXXXX`, cut at 160 characters (errors at 400). The
  escape is JSON's own, so `--json` output (and `kob watch --json`) stays valid JSON whose strings parse back to the
  outside bytes exactly. An indexer ticker is used only under the declared-symbol rule (an ASCII letter first, then
  letters and digits, at most 16, not a unit word); otherwise the token is shown by its covenant id, and scripts name it
  by id and give amounts in base units (`1250base`).
- **New refusals** (the first two in `kob`, the last in every caller of the builders):
  - a node that reports less KAS than the indexer's view for an input no signature covers (a custody, a bought-custody, a
    stray) that the view names; the decoded transaction names every such input and the KAS on it;
  - a re-planned `kob replace` of an order at another price scale ("cancel it and place anew");
  - a state with `i64::MIN` in a delivery or curve field (no 8-byte script number spells it).
- **Plans show more.** OCO and trailing-with-take-profit plans show the stop and its worst price and promise the total at
  the worst leg; if-done plans show the committed exit (legs, minimum fill, tip and the repeat's merge cost); `kob replace`
  lists every changed term, old and new.
- **Lists end or say so.** `kob orders`, `kob balances` and `kob sweep --all` follow the indexer's cursor to its end (up to
  200 pages); a list not read to its end is marked `incomplete` (`"incomplete": true` in `--json`), and `kob sweep --all`
  then exits 1.
- **A creator lock counts only the token's class** (that of its first proven genesis output). A lock that holds only another
  class is refused, and with a second class in the genesis the supply is not given (`otherClass`). Shown locked shares can
  fall.
- **Integrators decoding states:** 8-byte state fields (the delivery block, repeat and exit tails, curve numbers) are
  sign-magnitude script numbers, as the covenants read them; a negative zero is refused. No placed state changes.
- `sign_locally` recomputes each digest from the transaction it signs and refuses a stored digest that differs.
- kob-wasm adds `heldCustodies` and `checkReleases`: what a spend that ends an order must release, by exact state.

## Wallets tested

The last run is the TN10 run of 2026-11-30 (`web/e2e-real/README.md`), app at master `5bace28c1`, template generation
`c4539e787bb33105` (the order templates of this release; the generation id is `1d173db9af5e132b` since the testnet-only
kinds left the pinned set, `changes-2026-12-04.md`), versions pinned in `tools/wallet-gate`:

| Wallet | Version | Result |
|---|---|---|
| KasWare | 0.11.8 | every scenario PASS (22 of 22), the automatic lock and its release included |
| Kaspire | 0.5.34 | every scenario PASS (22 of 22), the automatic lock and its release included |
| Kastle | 2.61.0 | cannot connect (its provider script throws under the app's Trusted Types) |

Not in that run: logo votes (covered by the mock end-to-end tests only), and the KRON order kinds (no KRON token on TN10).

That run was on testnet-10. If a wallet publishes a new release before the cut, the daily wallet-drift check reports it and the run is
repeated with it.

Mainnet smoke run (`mainnet-launch.md` 8): `<txids and wallet versions>`.

## Known limits

- **No external audit.** The contracts, token programs and apps were reviewed internally only. Mainnet runs as a canary.
- **Nothing on chain can pause or rescue an order.** A maker's way out is always the cancel.
- **The maintainer runs no executor.** Executors are run by community operators. Until one runs, nothing fills market and IOC
  orders and no keeper refunds or releases locks. Direct fills, cancels and manual releases work without one.
- **The public indexer `https://kob-api.kaspa.ag`** runs on a single host, with no uptime promise. The app and bots trust
  what it lists. Run your own indexer for anything that matters.
- **Expiry is soft.** After an order's expiry, conforming matchers stop filling it, but the chain cannot stop a fill until a
  refund spends the order.
- Bridged tokens (kzUSDC, kUSDT): KOB recognises the minter code, not the bridge or its vault. Only the covenant id tells
  instances apart.
- Kastle does not work with the app.
- **An order under a retired template is not followed after a spend that is not its maker's cancel.** If an older
  build, or someone by hand, fills such an order, the index stores what is left of it with an unknown state: the order
  leaves every view, and the app cannot build its cancel from the index. The maker then needs the order's state to cancel
  it. No funds move. Today this concerns TN10 only: mainnet has no retired templates at launch.
- **A hand-placed IOC bid with a very small delivery carrier can make an executor try fills the builder refuses.** It
  wastes the executor's builds; no funds move.
- **A store that an earlier build filled while a look-alike custody was indexed may name the wrong custody unit** for that
  order (a copy with a non-zero borrow guard). The matcher refuses the order, but the book may still list it and the
  maker's cancel through the app or `kob` fails until the index is rebuilt. A fresh mainnet index is not affected.
- **An executor with `--extra-node`: a late extra node may still take a transaction the primary refused.** The executor
  records the submission as refused and plans again; the two transactions share an input, so at most one is mined and one
  fee is paid. No loss of operator funds was found.
- **An executor with two extra nodes: while one of them is left out (slow, or with an alarm), the other one alone can lower
  the fee estimate**, never raise it and never below the fee floor. The cost is slower inclusion, not a higher fee.
- v0.2.0 is the first mainnet build. A bad release is fixed forward with v0.2.1, not rolled back to an older mainnet build.

## Hashes

Paste the output of `scripts/release-hashes.sh target/release/kobd target/release/kob` (run with the binaries of the archives)
here: the commit, every order template hash, the registry sha256, the sha256 of `contracts/SHA256SUMS`, the deployment record,
the `web/dist` files and the binaries.

```
<release-hashes.sh output>
```
