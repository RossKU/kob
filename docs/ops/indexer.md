# KOB indexer: operations guide

This is Part B of the `kobd` operations guide: the indexer (node, resources, storage, read API, monitoring,
runbook, backups, record log, testing, known limits). Parts A (one process, `kobd --executor`) and C (the matcher
and the keepers), the introduction and the quick start are in [`executor.md`](executor.md). Section numbers are
unchanged: "B 7.4" is section 7.4 here.

Status labels: **[F]** verified (code, test, or measured), **[I]** inference or estimate that must
be measured during the TN10 soak, **[U]** unknown.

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
ASK. A pair order enforces only its own guarantees, so a filler may route it through the KAS books,
net it against opposite pair orders of the same pair, or fill it from inventory (Part C, `executor.md`).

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
* **Price rule**: trades, candles, last prices and statistics are per token in KAS and come ONLY from KAS-book fills.
  Each pair fill is a `pair_fills` row (volume of the pair (A, B) in base units of both, the order's quote, the counterparty,
  `price_source` none; reverted with its block) and never a price. The pair charts are derived from the two KAS series (5.4).
* **Change feed**: a change of a pair order notifies `order:<id>`, `book:<A>` and `book:<B>` (clients refetch the pair views).

#### What is exact and what is estimated

| Field | Source | Exact? |
|---|---|---|
| order terms (price, scale, minimum fill, expiry, maker, token, deadline) | placement record, verified against the P2SH | exact |
| fill amount `n` (base units), refund / cancel / update / merge | the entry and arguments of the input's signature script | exact (verified spend) |
| maker payout of a sell-side fill | value of the output at the input's index (positional rule) | exact |
| cost of a buy-side fill | `detail.escrow_before` (the spent order output), `detail.escrow_after` (its continuation; absent when the bid sold out) and `detail.delivery_value` (the maker's delivery output at the input's position: carrier plus, below 1 KAS, a rising bid's surplus) and `detail.refund_value` (a terminal fill's plain output to the maker, at the output its fill names, present from 1 KAS of spare budget on; absent otherwise); cost = before - after - delivery - refund | exact |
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

#### Previous transactions (`GET /v1/txs`)

A wallet signature binds of an input it does not sign only the outpoint. The web signer therefore takes, for each such input, the
transaction that created the output, recomputes its id and reads the output's value, script and covenant id as facts
(`kob_protocol::prev_tx`). The store keeps those transactions and serves them (`indexer::prev_txs`, api-reference 3.25). An
index can withhold one, never misstate one: a changed field changes the id.

**What is kept.** The transaction of every applied record that created at least one row of `order_utxos` (an order's UTXO: a
placement, a fill's continuation), `token_utxos` (the custody, bought-custody or stray of an order) or `token_holdings` (a proven
token output of a pinned program, KCC-20 or KRON, whoever owns it: a key's units, a receive UTXO, a creator lock's share, an
order's custody), in table `prev_txs`. The form is `ProofTx`: the version, each input's outpoint and sequence, each output's
value, script public key and covenant binding, the lock time, subnetwork and gas, and the whole payload, stored in the record-log
encoding (`kcc23::encode_tx`) and served as the JSON kob-wasm `prevOutput` reads. No signature script: no id commits to one.
Before a transaction is kept its id is recomputed from the stored form and must equal the id the chain data named. One whose id
does not recompute is not kept and is counted (`/v1/health` `counters.prev_txs_refused_total`, 0 on an honest node); its record
is applied like any other, so the store never holds or serves such a transaction and no window can stop it through this check.
An operator import (7.5) creates rows without a transaction, so its outputs are `not_kept`.

**Where the bytes come from, and the wire cost.** From the window that carries the transaction: a node client asks the chain
authority's windows at `Full` verbosity already (the chain proofs need it, `rpc::ChainSource::authority_verbosity`), and `Full`
carries every field above. Nothing is fetched for this, so it adds **no node request and no byte on the wire**. In the recorded
`Full` windows (`rpc/testdata/proof_tn10.json`, `proof_mainnet.json`) every accepted transaction carries all of them (65 of 65 and
15 of 15); the fields `High` lacks are about 100 of the 2,290 JSON bytes of a transaction there, paid since the chain proofs
asked for `Full`. A source that answers at `High` (only test sources do) keeps nothing.

**Lifetime.** A transaction stays while an output it created is unspent, and while a spend of one is inside the reorg window
(`blocks`, 12 h), so a revert of that spend finds it again. When the last spend leaves the window it is deleted in the commit
that moves the window (`prev_txs::prune`: the outputs spent in the blocks that left the window since the last commit, three range
reads of the tables' spent-block indexes, `meta.prev_txs_floor`). A reorg that reverts the block of a creating transaction
deletes it with the rows it created (`processor::revert_block`). The record of a kept transaction carries it into the record log
(format 7, section 9) when its encoding is at most 32 KiB (`prev_txs::MAX_LOGGED_BYTES`), so `kobd db replay` keeps the same
ones; a larger one (a transfer to an order id with a large payload, say) is kept in the database only and lost to a replay.

**Lean store.** An Executor's store (`lean = true`) keeps none (`IngestConfig::keeps_prev_txs`): it serves no web client, and its
record log is off. Its `/v1/txs` answers `not_kept` for every tracked output.

**Size.** A transaction in this form is 44 to 50 bytes an input, about 80 an output with a covenant binding (45 without), about
30 fixed, plus its payload. Measured on the test world's real transactions (`tests/prev_txs.rs`, `the_cost_of_a_kept_transaction`):
a placement with its custody 504 bytes, a fill 444, a token transfer 289 (the placement's KOB1 payload included). The largest one possible is bounded by the
transient mass limit (1,000,000, 4 a byte), about 250 KB of transaction, nearly all payload: storage mass caps a transaction at
about 12 covenant outputs at a 1 KAS carrier (`spec/matcher.md`), so an executor batch of 30 inputs and 12 bound outputs is
about 2.5 KB. The table holds the transactions with an unspent tracked output plus those whose last spend is inside the window.
At the soak's rate (46,000 placements and 51,000 fills a day, section *Storage policy*) the second term is about 48,000
transactions, under 100 MB at 2 KB each; the first is one transaction per live order (a few hundred on the soak) plus one per
transaction that holds unspent token units, each of which locks a KAS carrier on chain. `/v1/health` `counters.prev_txs` and
`counters.prev_tx_bytes` (and `kob_indexer_prev_txs`, `kob_indexer_prev_tx_bytes`) show the table's size. In the record log the
sections add 44 % raw (2,825 to 4,062 bytes) and 11 % after zstd at the sealed segments' level (1,262 to 1,395 bytes) on the same test traffic, since a kept transaction repeats the outpoints and payload its record holds: see section 9.

**A store from before.** The table is created in place at the first open of this build (no `kobd db migrate`, no re-index; the
schema version does not change). The transactions of outputs created before are absent and served as `not_kept`
(`meta.prev_txs_since_daa` is the cursor of that first open); outputs created from then on are kept. Nothing else in the store
changes meaning. A backfill without node load is possible only for the KCC-23 geneses and preparations the store already holds
(`kcc23_txs`, the id form already): the holdings of a token's genesis. Every other creating transaction exists nowhere in the
store or the log in an id-complete form (the log's reduced records lack sequences, lock times, plain output scripts and non-KOB1
payloads), so it is not backfilled.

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
index (database plus log), plus the constant 42 MB block window. A lean store (A.1.2, `executor.md`) is capped by `lean_max_db_mb` and keeps no log.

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
development only. Give the link at least 3x the chain's peak byte rate. A restart shows the cost too: an executor whose
indexer follows a remote node plans again once it is within the lag tolerance, long before it is caught up, and under a
heavy load loses its races meanwhile (`executor.md`, A.1, *A restart on a busy chain behind a remote node*: 24 and 26
minutes to catch up after 2 s of downtime on TN10 at about 1,100 tx/s).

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

The merged blocks of the chain proofs (`getBlock` with transactions, one per merged block that holds a transaction that
can matter to KOB) travel over the same endpoint, on up to 8 connections of their own (*Connections per node* below). They
are decoded with the node's types into the same consensus block as the JSON path (a unit test decodes the recorded merged
blocks both ways). Such a block is still downloaded a second time, after the window. The window carries only the block's
accepted transactions, the proof needs all of them for the block's `hash_merkle_root`, and v2.1.0 has no call for a
Merkle path. The recorded TN10 merged block of 54 transactions is 123,596 bytes in JSON and 54,170 in Borsh, about
2,290 and 1,000 bytes a transaction with the block's verbose data [F: `rpc::borsh` test fixture]. These bytes are not in
`wire_bytes`.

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

Config (the Executor's lean store defaults to 2 and 16 MiB): `fetch_parallel` (default **4**, 1 turns it off), `prefetch_max_mb` (default 128; 256 until the hard bound),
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
`bench_reason`, `submits_ok` / `submits_failed`, `open_connections`), plus
`untrusted_windows_total`, `untrusted_blocks_total`, `confirmed_blocks_total` (chain blocks compared with the primary's
copy) and `lies_total`; metrics `kob_indexer_node_*{node=...}`. Health, metrics and logs show a node as
`scheme://host:port` only: user name, password, path and query are left out (`/...` marks a removed path or query), so a
node's credentials never reach these public routes.

**Connections per node.** The client of one node holds at most 8 connections for the small calls (one at the tip, up to 8
while the chain proofs of a batch overlap) plus `fetch_parallel` (that node's `connections`) for the windows when it is
above 1. With a Borsh endpoint (*Borsh windows*), it holds up to 8 more to that endpoint for the merged blocks of the chain
proofs, opened only while those fetches overlap. With several nodes the primary has a second client for the acceptance
data, 8 + 4 more. So an indexer holds at most `16 + fetch_parallel` connections to a single node, and `28 + fetch_parallel`
to the primary of several. A connection that
nothing used for **60 s** is closed, so a follower at the tip keeps about one per node it polls. `/v1/health` shows
`open_node_connections` (the whole process) and `nodes[].open_connections` (per node, with several nodes); metrics
`kob_open_node_connections` and `kob_indexer_node_open_connections{node=...}`.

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
public Kaspa nodes of that network as a cross-checked pair (Part C of `executor.md`, *Node*), never a testnet node on mainnet. An own node is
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
`export-book` (the matcher's `--book-file` snapshot), `import-orders`, `rebase`, `migrate`, `fetch-declarations` (7.9); the logo reports are `kobd logo-reports`.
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
the record log does not carry the marker (the log holds what the store read). A store that starts at the pruning point reports
`book_complete: true`, yet nothing the node had already pruned is in it: not the older trades, not an order placed earlier and
still open (until it is imported, 7.5), and not the KCC-23 declaration of a token launched earlier. `counters.first_event_ms` of
`/v1/health` says how far back the history goes. **Catching up**: while the state is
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
| `GET /v1/health` | full status: the build (`version`: the crate version, the release tag without the `v`, `0.0.0` before the first release; `commit`: the git commit it was built from, `null` when the build did not set `KOB_GIT_COMMIT`; `payload_version`: the `KOB1` payload version it reads and writes; `docs/ops/release.md`, 7), follower state, cursor, node DAA, lag (`lag_daa`, `lag_seconds`), `alarms` for the 1/6/12/24 h thresholds, reorg and applied-block counters, record-log position (`records_next_n`), the minimum order value it lists (`min_order_value_sompi`, sompi as a string: the web app and the CLI warn below it) |
| `GET /v1/health/ready` | 200 only when following or catching up with lag below the smallest alarm threshold (1 h; load balancers); 503 also when the node position is unknown. It is also 200 while catching up as long as the lag is under that threshold, so it is not "caught up" (that is `state = following`) |
| `GET /v1/tokens` | registry tokens plus, with a program allowlist loaded, every token of a supported program that an order placement named (listed or not): paged (`?cursor=&limit=`, at most 2000 open tokens a page, `next_cursor` and `truncated: true` while a next page exists): the registry's tokens, then the tokens the chain proves (a holding exists) by market presence (the KAS of their fillable fixed-price bids), then the other proven ones by age, then the tokens only placements name; `GET /v1/tokens/{covenant_id}` answers one token's view wherever its place is (the route for a token just created): `ticker` (empty without a registry entry), `covenant_id`, `template_hash`, `template_id`, `extension_commitment` (without an entry: the one commitment the token's order placements named, the all-zero one of the standard class included; null when they named several, or none: a pair placement whose state does not carry a token's commitment names none for it), `family`, `decimals`, `scale` (the standard scale `10^decimals`, at most `10^9`; null without an entry: clients take it from the token's orders, and the first order names it), `market_scale` (without an entry: the scale of the token's earliest listed order, open or ended (one index seek, whatever unlisted orders came before it), or, while the token has no listed order, of the earliest of its 16 oldest orders; the first order set it and it stays the market's, so a client prices new orders at it and refuses decimals of another scale; null with an entry and before any order), `genesis_verified` (registry fact, `null` when it does not say), `warnings` (derived from facts: `genesis_unverified`, `live_mint_authority`), `registry` (`source`, `sha256` of the document loaded), `powers` (program capabilities: `freeze`, `seize`, `blacklist`, `mint-authority`, ...), `open_asks`, `open_bids`, `declaration` (`true` when the indexer holds a verified KCC-23 declaration for the covenant id, served by the next endpoint; absent otherwise) |
| `GET /v1/tokens/{covenant_id}/declaration` | the token's KCC-23 metadata declaration as a launch proof (`kob_protocol::kcc23::LaunchProof`): `{"format": "kob-kcc23-proof/1", "covenantId", "preparation", "genesis"}`, each transaction in the fields its version 1 id commits to (`version`, `inputs` [`transactionId`, `index`, `sequence`], `outputs` [`value`, `scriptPublicKey` {`version`, `script`}, `covenant` {`authorizingInput`, `covenantId`} or null], `lockTime`, `subnetworkId`, `gas`, `payload`; bytes as hex, 64-bit numbers as decimal strings). The preparation's payload is `0x00` and the declaration JSON. The indexer keeps a proof only after `LaunchProof::verify` accepted it (both transaction ids and the covenant id recomputed) and a client verifies it again: an indexer can withhold a declaration, never forge one. It captures a preparation accepted with the standard version 1, lock time 0, native subnetwork and gas 0 (the fields a `High` answer leaves out) whose genesis is accepted within `declaration_window_hours` (72) of it. `404 not_found` when it holds none, `400 bad_request` for an id that is not 32 bytes of hex; up to two primary-key lookups on the light lane, rate cost 1 |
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
| `GET /v1/fills?payer=&token=&side=&limit=&before=` | recent fills, each with its `payer` (the key that funded its transaction); `payer=` (an x-only key in hex or a P2PK address) lists only the fills that key funded: a wallet's direct takes, an executor's matches (one range of `order_events_executor`). Fills migrated from a store older than schema 10 answer `payer: null` and are not listed by `payer=`: such a store recorded no payer, and its record log has no payer sections |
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
pair candles **derived from the two KAS series** (the price rule: a pair fill never makes a price). For every bucket in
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
**Per client** (while the per-client rate limit is on; finding R3C2-1): one client (a rate-limit key: an IPv4 address or an IPv6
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

**Upgrade (AUDIT-2026-10, section 15).** This build adds the indexes the per-order and per-request scans of a large store needed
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
  kobd.exe first; finding D2-1). At each start kobd also logs an error for its program, its folder, the
  configuration file and its folder, the data directory (before it exists: the folder it is made in), the key file and its
  folder and the `--inventory-policy` file when another account can change them (write, add a file, delete, change the
  ACL, own it; Unix: owned by another account than this one or root, or group- or world-writable, a sticky folder excepted;
  finding D-2), or when their permissions or owner cannot be read (refused on mainnet: nobody can tell who may
  change them). The log file and its folder are checked too. So is every folder above these paths, up to the
  drive's or file system's root, on the path as given and on its real path (links and junctions resolved; a link others
  can retarget counts): a folder counts when another account can rename it or what is in it (Windows: DELETE on it,
  delete-child, or the right to grant them, an inherit-only entry not counting; Unix: owned by another account than this
  one or root, or group- or world-writable without the sticky bit), since it could then put a whole kob folder of its own
  in place of yours. The quickstart folders pass (`%LOCALAPPDATA%\kob`, `C:\ProgramData\kob` after `kobd setup`,
  `/opt/kob`, `/var/lib/...` under systemd, the Docker image's `/data`). A folder made by hand directly under a drive's root
  (`C:\tools`, holding `C:\tools\kob`) gets Authenticated Users Modify by inheritance and is refused: restrict it as `kobd
  setup` restricts the kob folder (the printed `icacls` line) or move kob into the profile. Where permissions cannot be
  set the refusal says so instead of printing a command that cannot work: a Windows drive in WSL (`/mnt/c`, every
  file mode 777: move kob to the Linux file system, e.g. `~/kob`), a Windows folder bind-mounted into Docker Desktop as
  `/data` (use a named volume), a network share, and a drive's root (`D:\kobd.exe`: use a folder). `kobd match`, `kobd
  keep` and `kobd withdraw` check the same. On mainnet it refuses to start; on testnet-10 it warns and goes on, since a folder at
  the root of a Windows drive (`C:\kob`, the quickstart's earlier example) inherits that right for Authenticated Users.
  The refusal names the groups and accounts by name (Users, Everyone, Authenticated Users, ...), not by their SDDL aliases (BU, WD, AU), and prints the exact command, e.g. `icacls "C:\kob\kob-operator.key" /inheritance:r /grant:r "MYPC\alice:F"`. The fix: `icacls <file> /inheritance:r /grant:r <account>:F` (quickstart 5). `remove_var` does not scrub the environment
  block: prefer a key file or a systemd credential. `--pause-file` also stops resends of transactions a reorg moved back to
  pending. A submit that gets no answer (transport error, timeout) is not a rejection: the transaction is tracked as pending
  with its inputs reserved and resent every tick until the node answers (accepted / already known: settled; refused: dropped
  and the orders back off) (`kob_matcher_unknown_submits_total`). A pending transaction is never given up while a node holds
  it: Part C of `executor.md`, *Pending transactions*.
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
| `node_alarms` non-empty, `kob_indexer_node_alarms` above 0 | a node named in the configuration is unusable (another network, no UTXO index, not synced for 2 min, hanging, behind the other node, contradicting it, chain requests that keep failing; Part C of `executor.md`, *Node*): it is never replaced, fix it; a cross-checking one, or a primary whose role another node took over, is cut off from the pair meanwhile |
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
* **The maintainer's posts on X**, which announce each release (notes, hashes, any migration window).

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
   `import_revive`: the node-verified output and custody become live again). A state with another maker, token, price,
   minimum fill, tip or expiry than the stored order (an amend inside the gap, whose record the indexer never saw) is unproven: the order is open again but listed nowhere, with a
   non-closing `cancel` event of that reason. Its maker cancels it and places a new one.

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
become non-closing `cancel` events, and the order stays unproven from there (its later fills are `unknown` events). The plain
`KobBid` retired by `a163fa7` (`3dbfad20`) is the one exception among the templates: a replay rebuilds it with its fills, amends, sweeps, claims, cancel and refund, under its retired hash, so it stays
cancel-only and out of every book. An import of it is dropped and counted. A log whose store did not track such a bid (one rebuilt by a build
between that retirement and this exception) has no record of its cancel or refund, so the rebuilt bid stays open. The replay prints how
many of them are open. To end those that are spent, let the indexer catch up, stop it, and run `kobd db rebase --to <hash>` with the
`cursor_hash` of `kobd db info --json`: an order output the node no longer has is closed with the reason `gap`. The replay prints its rejects by reason. Before a build stops pinning a token program, end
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
and `order_events_closes` (the closing events), which keep a fill's refresh one seek each however many fills its order had, and one within schema 14,
`order_events_unproven` (the cancels that left an order unproven): the first start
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

#### 7.9 Fetching missing declarations

On a stopped indexer, name a peer and the tokens whose KCC-23 launch proofs you want. The
index must have seen an order, an event or a holding of each. Repeat `--token` for more IDs. No publisher key is needed. Give the
configuration the indexer runs with, because the token's orders are listed again by its
rules and token list.

```sh
kobd db fetch-declarations --config ./kobd.toml \
  --peer https://peer.example --token "$COVENANT_ID"
```

Only missing proofs are requested, and each is stored on its own. A 404 leaves the token
unchanged. An invalid reply or a proof for another covenant is refused and named, the
other tokens go on, and the command ends with an error. A busy peer (429) is asked again
for about 15 seconds. After three failures in a row the command stops. What is stored stays
and a second run asks for the rest. A reply may be up to 256 KiB. Locally captured proofs
take precedence and are never replaced.

**What the peer can say.** The client recomputes both transaction IDs and the covenant ID.
The covenant ID commits to the preparation with its declaration and to the token's genesis
outputs, so the peer cannot change a name, a symbol or the decimals. It does not commit to
the rest of the genesis: its payload, version, lock time and other outputs, and so its
transaction ID. A creator lock depends on those. A proof that declares one is therefore refused
with the ID of its genesis transaction. Confirm on an explorer or a node that this transaction
created the token, then run the command again with `--genesis <id>`. To ask another peer for a
proof that an earlier run stored, add `--replace`. A proof binds metadata to a token but does not
establish network acceptance.

**What it changes.** The decimals count as those of a captured declaration: in the token
views, in the price basis of trades, candles, statistics and depth, and in the listing. An
order at another scale is not listed (`non_standard_scale`), and the command lists the
token's open orders anew by this rule. The next start rebuilds the token's candles when
their basis changed. `GET /v1/creator-locks`, the release of automatic locks and the age of a
token in the logo votes use captured declarations only.

These proofs are in the database and in its backups, not in the record log. Fetch them again
after a rebuild from the log. Until then the index lists the token's orders as if it were not
declared.

### 8. Backups

* Record log: `records/seg-*.kobrec` is append-only; all but the newest segment are immutable (and since schema 6 kept as
  `seg-*.kobrec.gz`, since 2026-11-19 `seg-*.kobrec.zst`, the same bytes compressed: a rotation replaces the sealed segment by
  its `.zst`, and `kobd db compact-log` replaces a `.gz` by a `.zst` once), so incremental off-site sync (rsync, restic) is safe. Encrypt off-site copies. Verify a copy by
  running `replay` on a scratch machine and comparing `export-orders` output. **This is the asset
  that cannot be recovered from the node after pruning.**
* Database: `sqlite3 /var/lib/kob-index/index.sqlite3 "VACUUM INTO '/backup/index-$(date +%F).sqlite3'"`
  is consistent while the indexer runs (WAL). It is a convenience (it saves a replay); it is
  rebuildable from the log, except for the token preparations still waiting for their genesis: those are in the database
  only (`docs/spec/token-metadata.md`, section 4). A store rebuilt or brought forward from the log lacks the ones of the frames it
  replayed, and a token whose genesis comes after that shows no declaration there. The launch proofs fetched from a peer (7.9) are in
  the database only too. So back the database up often.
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
| inputs | outpoint; for covenant inputs the covenant id and the DAA score of the block that created the spent output; for spent KOB orders: the template (one byte: the KOB1 kind code, with the high bit set for the KRON kinds; a code with the reserved bit `0x40` names no template of this build and its reveal is dropped; logs written before the KRON family only hold codes below `0x80` and read back unchanged; a v2.4 log's receipt reveals, codes `0x07` / `0x87`, are read past and dropped), the revealed **state span**, the 4-byte dispatch tag and the small arguments (arguments over 40 bytes, the template prefix / suffix pushes and signatures, are elided) |
| outputs | value; for covenant-bound outputs the script public key and the binding (authorising input, covenant id) |
| token outputs | output index, amount and owner order id of every token output owned (KCC-20 scheme `0x04`, KRON `id_type` 2) by a tracked or freshly created order id |
| holdings | output index, token program (one byte) and the state span of every token output of a pinned program whose state the creating input (transfer leader, KRON columns, public-mint `mint` / `create`) revealed and whose script public key proves it (`GET /v1/token-utxos`). Present only when there are holdings: the top bit of the encoded position flags the section, so logs written before it existed decode unchanged |
| previous transaction | the transaction in the fields its id commits to (`ProofTx`, `kcc23::put_tx`), when it created an output the store tracks and its encoding is at most 32 KiB (`indexer::prev_txs`). Flagged by bit 26 of the encoded position; a frame holding one is format 7, every other frame keeps its format, so an older build skips only those frames, with a counted warning |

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
matcher and the keepers through the store (Part A of `executor.md`, A.5).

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
* No mempool tier. The kill switch is the executor's `--pause-file` (Part C, `executor.md`); it stops the matcher,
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
