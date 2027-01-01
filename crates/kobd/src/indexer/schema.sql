-- KOB indexer schema (SQLite, WAL). Version recorded in meta.schema_version.
--
-- The database is a DERIVED view: the permanent source is the record log (`recordlog.rs`), and
-- `kobd db replay` rebuilds every table below from it.
--
-- Identities (schemas 8 and 9): the 32-byte ids that the big tables repeat are stored once and referred to by integer. An order is
-- `orders.id` (AUTOINCREMENT: never reused, so no reverted order's id can name a later one); its covenant id stays in `orders` (the order of
-- the order lists is the order of the covenant ids). A token's covenant id, a holding's owner and (schema 9) the maker, template hashes,
-- extension commitment and quote token of an order are rows of `ids`, never deleted. The few values the orders name (a few dozen makers,
-- tokens and templates) have the first ids, so an order row and its index entries hold them in one or two bytes.
-- Rust still speaks `Hash32`: a statement resolves one with `(SELECT id FROM orders WHERE covenant_id = ?)` or
-- `(SELECT id FROM ids WHERE h = ?)`, and a read that returns one joins back (`indexer::ids`). The order lists are in the order of the
-- covenant ids, which is not the order of the integers: the order-list indexes below keep the covenant id as their last column, so that a page
-- is read in index order and never sorts (imported history is all genesis block 0: a sort of a block would sort tens of thousands of orders).
--
-- Reorg model: every mutable row is stamped with the chain block (`seq`) that created or spent it.
-- Reverting a chain block deletes what it created, un-spends what it spent, and re-derives
-- `order_state` for the affected covenants. Nothing else is ever updated in place, so a revert is
-- exact and a replay yields the same rows. `blocks` holds the chain blocks of the reorg / finality
-- window only (default 12 h); rows stamped with a pruned block are final.

CREATE TABLE IF NOT EXISTS meta (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
) WITHOUT ROWID;

-- Selected-chain blocks of the reorg window. `seq` is dense per applied block and NEVER reused
-- (AUTOINCREMENT): rows outlive the block row that stamped them.
CREATE TABLE IF NOT EXISTS blocks (
    seq  INTEGER PRIMARY KEY AUTOINCREMENT,
    hash BLOB NOT NULL UNIQUE,
    daa  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS blocks_daa ON blocks (daa);

-- One row per KOB order (a covenant lineage). Immutable after creation, except: `in_book` follows the tip state
-- (re-derived), and a maker's in-place amend (AMEND record, plain asks and bids) takes the new price, tip, tif, expiry_daa,
-- active_from, deadline and listing decision (a bid also its budget_rate and reserve); the replaced values go to
-- `order_amends`, stamped with the block, and a revert restores them (exact).
--
-- Quantities are token BASE UNITS; prices and tips are sompi per WHOLE token (`scale` base units of the order's token; a
-- pair order's price is in its state: token B base units per whole A).
CREATE TABLE IF NOT EXISTS ids (
    id INTEGER PRIMARY KEY,
    h  BLOB NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS orders (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    covenant_id   BLOB NOT NULL UNIQUE,
    contract      TEXT NOT NULL,          -- KobAsk, KobBid, KobCondAsk, KobCondBid, KobIfdBid, KobIfdAsk (+ the ...Kron kinds), KobPair, KobCondPair, KobIfdPair
    template_id   INTEGER NOT NULL,       -- ids.id of the order template hash
    family        INTEGER NOT NULL,
    side          INTEGER NOT NULL,       -- 1: sells the token (ask side), 2: buys the token (bid side)
    maker_id      INTEGER,                -- ids.id of the maker's key
    token_id      INTEGER,                -- ids.id of the token covenant id
    token_tpl_id  INTEGER,                -- ids.id of the token program template hash
    ext_id        INTEGER,                -- ids.id of the KCC-20 extension commitment (bid kinds: state; ask kinds: placement custody)
    scale         INTEGER,                -- base units per whole token (the price denominator)
    min_fill      INTEGER,                -- smallest fill in base units (unless the fill takes everything left)
    price         INTEGER,                -- quote, sompi per whole token; NULL for conditional kinds and pair orders
    tip           INTEGER,                -- priority tip, sompi per whole token
    tif           INTEGER,                -- 0 GTC/GTD, 1 IOC, 2 FOK (NULL for kinds without tif)
    expiry_daa    INTEGER,
    active_from   INTEGER,
    in_book       INTEGER NOT NULL,       -- 1 if the contract is a resting limit order (Ask, Bid, IfdAsk, IfdBid)
    budget_rate   INTEGER,                -- bids: pMax + tip, sompi per whole token (the escrow is consumed at it); buy-first entries: price + tip
    reserve       INTEGER,                -- bids: KAS never spent on fills
    initial_amount INTEGER,               -- base units at creation (amountLeft), NULL for bids (their quantity is their escrow)
    deadline      INTEGER,                -- day orders: UTC unix seconds of the placement record
    genesis_state BLOB NOT NULL,          -- state span as created
    genesis_txid  BLOB,
    genesis_out   INTEGER,
    genesis_block INTEGER NOT NULL,       -- blocks.seq; 0 = imported, never reverted
    genesis_daa   INTEGER NOT NULL,
    parent        BLOB,                   -- entry covenant id for if-done exits
    listed        INTEGER NOT NULL,
    unlisted_reason TEXT,
    origin        TEXT NOT NULL DEFAULT 'chain', -- chain | import
    quote_id      INTEGER,                -- pair orders: ids.id of the quote token B; token_id is the base token A. NULL for every other kind
    -- (schema 12) the KAS of the genesis output (the `order_utxos.value` of `genesis_txid`:`genesis_out`): a re-listing reads it
    -- (`processor::relist_proven`) once the archive pruning has deleted the spent UTXO row (`indexer::archive`). NULL: not known (a store
    -- migrated from an earlier schema whose genesis row was gone); the genesis UTXO row of such an order is never pruned.
    genesis_value INTEGER
);
CREATE INDEX IF NOT EXISTS orders_book ON orders (token_id, side, price);
-- a maker's orders newest first (`GET /v1/orders?maker=`, keyset paged): read in index order, one page per request
CREATE INDEX IF NOT EXISTS orders_maker_genesis ON orders (maker_id, genesis_block, covenant_id);
-- a maker's orders of one token newest first, as base and as quote (`GET /v1/orders?maker=&token=`, finding R8C2b-1): with only one of the
-- two in an index, a status read in history order walks every row of that one filter to find rows of both
CREATE INDEX IF NOT EXISTS orders_maker_token_genesis ON orders (maker_id, token_id, genesis_block, covenant_id);
CREATE INDEX IF NOT EXISTS orders_maker_quote_genesis ON orders (maker_id, quote_id, genesis_block, covenant_id) WHERE quote_id IS NOT NULL;
-- a maker's orders of one pair newest first (`GET /v1/pairs/{a}/{b}/orders?maker=`): the web's self-trade check reads only them
CREATE INDEX IF NOT EXISTS orders_maker_pair_genesis ON orders (maker_id, token_id, quote_id, genesis_block, covenant_id) WHERE quote_id IS NOT NULL;
-- every order newest first (`GET /v1/orders` with no filter, keyset paged): the index is the whole sort order, so a page is read
-- in order and stops at its end, however many orders share a genesis block
CREATE INDEX IF NOT EXISTS orders_genesis_page ON orders (genesis_block, covenant_id);
-- the children of an order newest first (`GET /v1/orders/{id}`, on the light lane): a page is read in index order and stops at its
-- end, however many exits a repeating entry booked (finding R3C2-1). It replaces `orders_parent (parent)`, which made the view read and sort
-- every child; a writer of this build creates it in place at its first open (schema 14 unchanged).
CREATE INDEX IF NOT EXISTS orders_parent_page ON orders (parent, genesis_block, covenant_id) WHERE parent IS NOT NULL;
DROP INDEX IF EXISTS main.orders_parent;

-- Every unspent-or-spent output of an order covenant the indexer has seen.
CREATE TABLE IF NOT EXISTS order_utxos (
    txid          BLOB NOT NULL,
    idx           INTEGER NOT NULL,
    order_id      INTEGER NOT NULL,       -- orders.id
    value         INTEGER NOT NULL,
    spk           BLOB NOT NULL,          -- version (2 bytes BE) + script, as the node reports it
    state         BLOB,                   -- state span when known (NULL after an underivable state change)
    created_block INTEGER NOT NULL,
    created_daa   INTEGER NOT NULL,
    spent_block   INTEGER,
    spent_txid    BLOB,
    spent_entry   TEXT,
    spent_amount  INTEGER,                -- a fill: base units filled
    PRIMARY KEY (txid, idx)
);
CREATE INDEX IF NOT EXISTS order_utxos_cov ON order_utxos (order_id);
CREATE INDEX IF NOT EXISTS order_utxos_created ON order_utxos (created_block);
CREATE INDEX IF NOT EXISTS order_utxos_spent ON order_utxos (spent_block);
-- The live UTXO of each order, newest first: the tip read of every refresh (`processor::TIP_UTXO_SQL`). An order keeps every UTXO it
-- had until the archive pruning, so `order_utxos_cov` would read all of them on every fill.
CREATE INDEX IF NOT EXISTS order_utxos_live ON order_utxos (order_id, created_block, idx) WHERE spent_block IS NULL;

-- Lifecycle events. kind: create | fill | cancel | amend | refund | kill | arm | trail | rearm | unknown
CREATE TABLE IF NOT EXISTS order_events (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    order_id    INTEGER NOT NULL,         -- orders.id
    block_seq   INTEGER NOT NULL,
    daa         INTEGER NOT NULL,
    ts          INTEGER NOT NULL,
    txid        BLOB NOT NULL,
    tx_pos      INTEGER NOT NULL,         -- position of the transaction in the chain block
    kind        TEXT NOT NULL,
    token_id    INTEGER,                  -- ids.id of the token covenant id
    side        INTEGER,
    amount      INTEGER,                  -- base units (fill: filled; create: amountLeft; kill: returned; refund: left)
    price       INTEGER,                  -- sompi per whole token
    payout      INTEGER,                  -- sell side: value of the maker payout output (positional rule)
    closes      INTEGER NOT NULL DEFAULT 0,
    detail      TEXT,
    -- (schema 10) a fill: its priority tip in sompi, floor(amount x tip / scale) at the tip the order had at the fill, at most the KAS
    -- the fill moved for the order (`activity::fill_tip`; NULL: a term unknown, or the order's state unproven or not sane). NULL for every
    -- other kind.
    fee         INTEGER,
    -- (schema 10) a fill: scripts.id of the script that funded its transaction (the record log's payer section: an Executor's
    -- funding key). NULL: not recorded (a frame written before 2026-11-09, or no plain input funded it). NULL for every other kind.
    executor_id INTEGER,
    -- (finding R7C2b-1) a fill: 1 when it makes a price (`market::priced_fill!`: a positive amount at a price, a side, not a take its
    -- own maker's key paid for), else 0; NULL for every other kind. Set by a trigger at the write, so every price read
    -- ranges over the priced fills through `order_events_priced` and its caps count the rows it reads (`db::ensure_priced_fills`).
    priced      INTEGER
);
CREATE INDEX IF NOT EXISTS order_events_cov ON order_events (order_id, id);
CREATE INDEX IF NOT EXISTS order_events_block ON order_events (block_seq);
-- The fills only (about a third of the events): `kind = 'fill'` is in every read that wants them, so the planner takes this index for exactly those
-- (a store built before 2026-11 had them as `(kind, token_cov_id, id)` over every event; `kobd db migrate` builds the store anew).
CREATE INDEX IF NOT EXISTS order_events_fills ON order_events (token_id, id) WHERE kind = 'fill';
-- The in-place amends of an order (a few per order, if any): the price rule of the trades reads the latest one before a fill (`market::FILL_SELECT`),
-- so a fill of an order with a long history of fills does not walk that history back to the amend.
CREATE INDEX IF NOT EXISTS order_events_amends ON order_events (order_id, id) WHERE kind = 'amend';
-- The closing event of an order (one, if any): the status of a closed order reads the latest one (`processor::refresh_order_state`)
-- without walking the order's other events.
CREATE INDEX IF NOT EXISTS order_events_closes ON order_events (order_id, id) WHERE closes = 1;
-- The cancels that continued an order with an unproven state (none for nearly every order): a spend of an output whose state is unknown looks for
-- one (`processor::left_unproven`) without walking the order's other events.
CREATE INDEX IF NOT EXISTS order_events_unproven ON order_events (order_id, id) WHERE kind = 'cancel' AND closes = 0;

-- In-place amends (AMEND record): the order row's terms BEFORE the amend of block `block_seq` (restored on revert).
CREATE TABLE IF NOT EXISTS order_amends (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    order_id        INTEGER NOT NULL,     -- orders.id
    block_seq       INTEGER NOT NULL,
    price           INTEGER,
    tip             INTEGER,
    tif             INTEGER,
    expiry_daa      INTEGER,
    active_from     INTEGER,
    deadline        INTEGER,
    listed          INTEGER NOT NULL,
    unlisted_reason TEXT,
    -- a bid's budget rate and reserve before the amend (NULL for other kinds)
    budget_rate     INTEGER,
    reserve         INTEGER,
    -- the minimum fill before the amend (NULL in a row written before the column existed: nothing to restore)
    min_fill        INTEGER
);
CREATE INDEX IF NOT EXISTS order_amends_block ON order_amends (block_seq);

-- Derived, re-computable view of each order (see processor::refresh_order_state).
CREATE TABLE IF NOT EXISTS order_state (
    order_id       INTEGER PRIMARY KEY,   -- orders.id
    status         TEXT NOT NULL,         -- open | partial | filled | cancelled | refunded | killed | closed
    filled_amount  INTEGER NOT NULL,      -- base units filled (the sum of the fill events, saturating; kept as a running total)
    remaining_amount INTEGER,             -- base units left (a bid: its buying power); NULL when unknown
    amount_exact   INTEGER NOT NULL DEFAULT 0, -- 1: read from the tip state (amountLeft), 0: estimated (bids)
    cur_txid       BLOB,
    cur_idx        INTEGER,
    cur_value      INTEGER,
    state_known    INTEGER NOT NULL,
    last_block     INTEGER NOT NULL,
    last_daa       INTEGER NOT NULL
);
-- The live set: `open` and `partial` are exactly the orders with a current (unspent) UTXO, `cur_txid` set
-- (`processor::refresh_order_state`). Every book, count and matcher read starts from it here, never from the order history.
CREATE INDEX IF NOT EXISTS order_state_status ON order_state (status);

-- Token UTXOs owned (scheme 0x04) by an order covenant id. role: custody = created by the
-- transaction that created or spent the order (exact custody, C7); stray = anything else sent to
-- the id (never liquidity, only the maker's cancel moves it; matcher.md 1.2).
CREATE TABLE IF NOT EXISTS token_utxos (
    txid          BLOB NOT NULL,
    idx           INTEGER NOT NULL,
    token_id      INTEGER NOT NULL,       -- ids.id of the token covenant id
    order_id      INTEGER NOT NULL,       -- orders.id of the owner: the order covenant id
    amount        INTEGER NOT NULL,       -- token base units
    value         INTEGER NOT NULL,       -- KAS carrier
    role          TEXT NOT NULL,          -- custody | stray
    created_block INTEGER NOT NULL,
    created_daa   INTEGER NOT NULL,
    spent_block   INTEGER,
    spent_txid    BLOB,
    PRIMARY KEY (txid, idx)
);
CREATE INDEX IF NOT EXISTS token_utxos_owner ON token_utxos (order_id);
-- The live custody of an order (`reads::CUSTODY_OK`, once per live ask in every book, count and stats read): strays sent to an order id
-- are not in it, so they cost those reads nothing.
CREATE INDEX IF NOT EXISTS token_utxos_custody_live ON token_utxos (order_id, amount) WHERE role = 'custody' AND spent_block IS NULL;
-- The live strays of an order in page order (`GET /v1/orders/{id}`, on the light lane): anyone can send them to any order id, and the
-- view reads only the live ones it lists, not every token UTXO the order ever had (finding R3C2-1). Created in place like `orders_parent_page`.
CREATE INDEX IF NOT EXISTS token_utxos_strays_live ON token_utxos (order_id, created_block, txid, idx) WHERE role = 'stray' AND spent_block IS NULL;
-- The live strays of all orders newest first (`GET /v1/strays`): a page stops at its end, not after a sort of every live stray
-- (finding R3C2-1, item 7). Created in place like `token_utxos_strays_live`.
CREATE INDEX IF NOT EXISTS token_utxos_strays_new ON token_utxos (created_block DESC, txid, idx) WHERE role = 'stray' AND spent_block IS NULL;
-- The live bought-custody of a Collected (mode-1) order (`reads::attach_holdings`, on the light lane): not every token UTXO the order
-- ever had, strays included. Created in place.
CREATE INDEX IF NOT EXISTS token_utxos_bought_live ON token_utxos (order_id, created_block, txid, idx) WHERE role = 'bought' AND spent_block IS NULL;
CREATE INDEX IF NOT EXISTS token_utxos_created ON token_utxos (created_block);
CREATE INDEX IF NOT EXISTS token_utxos_spent ON token_utxos (spent_block);

-- Token registry events: the first time a (token covenant id, token program, extension
-- commitment) identity appears in a placement record. Derived from the log; tiny.
CREATE TABLE IF NOT EXISTS token_events (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    token_cov_id BLOB NOT NULL,
    tpl_hash     BLOB,
    ext_commit   BLOB,
    kind         TEXT NOT NULL,           -- seen
    txid         BLOB NOT NULL,
    block_seq    INTEGER NOT NULL,
    daa          INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS token_events_token ON token_events (token_cov_id);
-- The distinct programs (and commitments) a token's placements named, by skip-scan (`reads::claimed_programs`, `sole_extension`, the open
-- token list): an attacker adds a row per fresh commitment, so these reads must not grow with the rows.
CREATE INDEX IF NOT EXISTS token_events_token_tpl ON token_events (token_cov_id, tpl_hash, ext_commit) WHERE tpl_hash IS NOT NULL;
CREATE INDEX IF NOT EXISTS token_events_block ON token_events (block_seq);

-- KOB1 payloads that did not produce an order (bounded by chain content, revert-safe).
CREATE TABLE IF NOT EXISTS rejects (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    block_seq INTEGER NOT NULL,
    txid      BLOB NOT NULL,
    reason    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS rejects_block ON rejects (block_seq);
-- The undecodable KOB1 payloads of the stored chain blocks, which the extractor bounds (`record::MAX_UNDECODABLE_IN_WINDOW`).
CREATE INDEX IF NOT EXISTS rejects_undecodable ON rejects (block_seq) WHERE reason = 'payload:undecodable';
-- the same for the ORDER records whose state span is not canonical (`record::BAD_STATE_PAYLOAD`), which share the bound
CREATE INDEX IF NOT EXISTS rejects_state_span ON rejects (block_seq) WHERE reason = 'payload:state_span';

-- Token UTXOs of tracked tokens (allowlisted, or traded by an order when the allowlist is not required) whose state the
-- indexer could PROVE: the creating transaction's transfer leader (KCC-20 `next_states`, KRON columns) reveals the state of
-- every output it authorises, and the state is kept only when the P2SH it produces equals the output's script public key.
-- Genesis outputs of an issuance are never listed (no transaction reveals their state until they are spent).
--
-- (Schema 14) The table holds no 32-byte transaction id and no repeated name, so a row is half of what it was and its key a
-- third (`indexer::ids`):
-- * `tx_id` and `spent_tx_id` are rows of `txs`: the outpoint is `(tx_id, idx)`. A statement resolves a transaction id
--   with `tx_of!("?1")` and returns one with `tx_hash!("x.tx_id")`;
-- * `program_id` is a row of `programs` (`ids::intern_program`, `program_name!`);
-- * `role_code` is 0 owned (any holder that is not a known order), 1 custody, 2 stray (owned by a KOB order id, see
--   `token_utxos`), 3 bought (a mode-1 order's bought-custody, `delivery::ROLE_BOUGHT`); `role_name!` reads it back.
CREATE TABLE IF NOT EXISTS token_holdings (
    tx_id         INTEGER NOT NULL,       -- txs.id of the creating transaction
    idx           INTEGER NOT NULL,
    token_id      INTEGER NOT NULL,       -- ids.id of the token covenant id
    program_id    INTEGER NOT NULL,       -- programs.id of the token program template (KCC20Ref_8x8, KronToken2433, ...)
    family        INTEGER NOT NULL,       -- 1 kcc20, 2 kron (KOB1 family byte)
    owner_id      INTEGER NOT NULL,       -- ids.id of the state's 32-byte owner (x-only key, script hash or covenant id)
    owner_kind    INTEGER NOT NULL,       -- kcc20 owner_scheme, kron id_type
    amount        INTEGER NOT NULL,       -- token base units
    value         INTEGER NOT NULL,       -- KAS carrier
    state         BLOB NOT NULL,          -- state span (112 bytes kcc20, 46 bytes kron)
    role_code     INTEGER NOT NULL,       -- 0 owned | 1 custody | 2 stray | 3 bought
    created_block INTEGER NOT NULL,
    created_daa   INTEGER NOT NULL,
    spent_block   INTEGER,
    spent_tx_id   INTEGER,                -- txs.id of the spending transaction
    PRIMARY KEY (tx_id, idx)
);

-- (Schema 14) The transaction ids the holdings name, once each. A row is added when a holding first names the id
-- (`ids::intern_tx`) and goes with the last holding that names it: `n` counts the holdings whose `tx_id` or `spent_tx_id`
-- it is, kept by the triggers below in the transaction of every insert, update and delete of a holding (a batch, a revert,
-- a replay, the lean and the archive pruning), so a pruned store does not keep the ids of the rows it dropped.
--
-- The lookup by the 32 bytes reads `txs_h`, an index of their first 8 (`tx_of!`): a third of a full index over the 32,
-- and the row it finds is compared whole. Two ids that share their first 8 bytes are two entries of the index, and the
-- lookup still returns the one that equals. There is no unique constraint: `ids::intern_tx` is the one writer, and the
-- migration loads each id once.
CREATE TABLE IF NOT EXISTS txs (
    id INTEGER PRIMARY KEY,
    h  BLOB NOT NULL,
    n  INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS txs_h ON txs (substr(h, 1, 8));
CREATE TRIGGER IF NOT EXISTS txs_holding_insert AFTER INSERT ON token_holdings BEGIN
    UPDATE txs SET n = n + 1 WHERE id = NEW.tx_id;
    UPDATE txs SET n = n + 1 WHERE id = NEW.spent_tx_id;
END;
CREATE TRIGGER IF NOT EXISTS txs_holding_delete AFTER DELETE ON token_holdings BEGIN
    UPDATE txs SET n = n - 1 WHERE id = OLD.tx_id;
    UPDATE txs SET n = n - 1 WHERE id = OLD.spent_tx_id;
    DELETE FROM txs WHERE id IN (OLD.tx_id, OLD.spent_tx_id) AND n <= 0;
END;
CREATE TRIGGER IF NOT EXISTS txs_holding_update AFTER UPDATE OF tx_id, spent_tx_id ON token_holdings
    WHEN OLD.tx_id IS NOT NEW.tx_id OR OLD.spent_tx_id IS NOT NEW.spent_tx_id BEGIN
    UPDATE txs SET n = n + 1 WHERE id = NEW.tx_id;
    UPDATE txs SET n = n + 1 WHERE id = NEW.spent_tx_id;
    UPDATE txs SET n = n - 1 WHERE id = OLD.tx_id;
    UPDATE txs SET n = n - 1 WHERE id = OLD.spent_tx_id;
    DELETE FROM txs WHERE id IN (OLD.tx_id, OLD.spent_tx_id) AND n <= 0;
END;

-- (Schema 14) The token program names the holdings name, once each; never deleted (a handful of rows).
CREATE TABLE IF NOT EXISTS programs (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);

-- The programs of one token's holdings, read by a skip-scan (MIN(program), then the next above it) for every evaluated order and every
-- open-list token (`reads::proven_programs`: 0.1 ms; the DISTINCT it replaced read all of a token's holdings, 18 s on the soak), and
-- asked once per inserted holding (`processor::insert_holding`: has the token a holding under this program yet). `holding_programs` is that
-- set with a count, kept by the triggers below in the transaction of every insert and delete of a holding (a batch, a revert, a replay;
-- not the pruning, schema 12): a few rows per token instead of the 190 MB `(token_cov_id, program)` index over every holding that served the same
-- two reads. `kobd db migrate` counts it once (`db::backfill_holding_programs`) for a store that did not have it. The program is its
-- name here (schema 14 as before), so the skip-scan reads the names in order.
CREATE TABLE IF NOT EXISTS holding_programs (
    token_id     INTEGER NOT NULL,        -- ids.id of the token covenant id
    program      TEXT NOT NULL,
    n            INTEGER NOT NULL,        -- holdings of the token under the program, spent ones included (pruned ones too, schema 12)
    PRIMARY KEY (token_id, program)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS holding_programs_insert AFTER INSERT ON token_holdings BEGIN
    INSERT INTO holding_programs (token_id, program, n) VALUES (NEW.token_id, (SELECT name FROM programs WHERE id = NEW.program_id), 1)
        ON CONFLICT (token_id, program) DO UPDATE SET n = n + 1;
END;
-- (Schema 12) A delete under the `meta` key `pruning` (the lean and the archive pruning, which delete final spent holdings) takes nothing
-- back: a program the chain proved for a token stays proved once the holdings that proved it are gone (a revert, which never reaches a
-- pruned row, still takes back exactly what its block added). `n` is then the holdings ever counted, not the ones the store holds; every
-- read asks only whether the row exists.
CREATE TRIGGER IF NOT EXISTS holding_programs_delete AFTER DELETE ON token_holdings
    WHEN NOT EXISTS (SELECT 1 FROM meta WHERE k = 'pruning') BEGIN
    UPDATE holding_programs SET n = n - 1 WHERE token_id = OLD.token_id AND program = (SELECT name FROM programs WHERE id = OLD.program_id);
    DELETE FROM holding_programs WHERE token_id = OLD.token_id AND program = (SELECT name FROM programs WHERE id = OLD.program_id) AND n <= 0;
END;
CREATE TRIGGER IF NOT EXISTS holding_programs_update AFTER UPDATE OF token_id, program_id ON token_holdings
    WHEN OLD.token_id IS NOT NEW.token_id OR OLD.program_id IS NOT NEW.program_id BEGIN
    UPDATE holding_programs SET n = n - 1 WHERE token_id = OLD.token_id AND program = (SELECT name FROM programs WHERE id = OLD.program_id);
    DELETE FROM holding_programs WHERE token_id = OLD.token_id AND program = (SELECT name FROM programs WHERE id = OLD.program_id) AND n <= 0;
    INSERT INTO holding_programs (token_id, program, n) VALUES (NEW.token_id, (SELECT name FROM programs WHERE id = NEW.program_id), 1)
        ON CONFLICT (token_id, program) DO UPDATE SET n = n + 1;
END;
-- The holdings of a token or of an owner in page order, spent ones included (`GET /v1/token-utxos?spent=true`): no sort of the lot.
-- (The token's page index replaces the `(token_cov_id, owner)` one, which no read used. An earlier store also had `(owner, token_cov_id)`:
-- the owner's page index serves the pair, in page order and without the sort; `kobd db migrate` does not build it.)
CREATE INDEX IF NOT EXISTS token_holdings_token_page ON token_holdings (token_id, created_block);
CREATE INDEX IF NOT EXISTS token_holdings_owner_page ON token_holdings (owner_id, created_block);
-- an owner's live units of one token, the largest first (`GET /v1/token-utxos?owner=&token=&order=amount`, finding R9T-1)
CREATE INDEX IF NOT EXISTS token_holdings_live_amount ON token_holdings (owner_id, token_id, amount DESC, tx_id, idx) WHERE spent_block IS NULL;
CREATE INDEX IF NOT EXISTS token_holdings_created ON token_holdings (created_block);
-- The spent rows by their spending block (a revert un-spends them). (Schema 14) The unspent rows are not in it: every read of it names
-- a block, and they were a third of its entries.
CREATE INDEX IF NOT EXISTS token_holdings_spent ON token_holdings (spent_block) WHERE spent_block IS NOT NULL;
-- The unspent holdings of an owner or of a token, oldest first (`GET /v1/token-utxos`, the operator's own tokens): the live
-- rows only, in the order a page is read, however many spent rows the owner or the token has.
CREATE INDEX IF NOT EXISTS token_holdings_live_owner ON token_holdings (owner_id, created_block) WHERE spent_block IS NULL;
CREATE INDEX IF NOT EXISTS token_holdings_live_token ON token_holdings (token_id, created_block) WHERE spent_block IS NULL;
-- (Schema 14) The holdings with their transaction ids, program and role written out, in the columns of schema 13, for the sqlite3
-- shell and the tests. No read of the indexer uses it: a filter or a sort on its `txid` reads every holding (`tx_of!` is the lookup).
CREATE VIEW IF NOT EXISTS token_holdings_named AS
    SELECT h.rowid AS hid, t.h AS txid, h.idx, h.token_id, (SELECT p.name FROM programs p WHERE p.id = h.program_id) AS program, h.family,
           h.owner_id, h.owner_kind, h.amount, h.value, h.state,
           CASE h.role_code WHEN 0 THEN 'owned' WHEN 1 THEN 'custody' WHEN 2 THEN 'stray' WHEN 3 THEN 'bought' END AS role,
           h.created_block, h.created_daa, h.spent_block, (SELECT s.h FROM txs s WHERE s.id = h.spent_tx_id) AS spent_txid
    FROM token_holdings h JOIN txs t ON t.id = h.tx_id;

-- Maintained candle aggregates (`indexer::candles`): one row per bucket of the four intervals the API serves, written with the fills it
-- holds. Values are decimal text (i128). A token's rows are complete once it has a `candle_meta` row (the price basis they were built
-- at); `candle_dirty` holds the 1-minute buckets whose fills changed in the open transaction and is empty between transactions.
CREATE TABLE IF NOT EXISTS candles (
    token_cov_id  BLOB NOT NULL,
    iv            INTEGER NOT NULL,       -- 60000 | 300000 | 3600000 | 86400000 (ms)
    t             INTEGER NOT NULL,       -- bucket start (ms)
    o             TEXT NOT NULL,
    h             TEXT NOT NULL,
    l             TEXT NOT NULL,
    c             TEXT NOT NULL,
    volume        TEXT NOT NULL,
    quote_volume  TEXT NOT NULL,
    trades        INTEGER NOT NULL,
    PRIMARY KEY (token_cov_id, iv, t)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS candle_meta (
    token_cov_id  BLOB PRIMARY KEY,
    basis         INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS candle_dirty (
    token_cov_id  BLOB NOT NULL,
    t             INTEGER NOT NULL,
    PRIMARY KEY (token_cov_id, t)
) WITHOUT ROWID;

-- Top of each KAS book (`indexer::quotes`): a row per minute in which the best bid or ask changed. A side is the best level's
-- (price, scale), NULL when empty. Observations, not chain data: a reorg does not revert them. Kept 30 days.
CREATE TABLE IF NOT EXISTS book_quotes (
    token_cov_id  BLOB NOT NULL,
    t             INTEGER NOT NULL,       -- minute start (ms)
    bid_price     INTEGER,
    bid_scale     INTEGER,
    ask_price     INTEGER,
    ask_scale     INTEGER,
    PRIMARY KEY (token_cov_id, t)
) WITHOUT ROWID;

-- "Possibly frozen" annotations (an operational flag, not chain data: the co-located matcher writes it when the engine
-- pre-simulation of the order's next fill is rejected by the token program, e.g. a frozen or blacklisted balance). A flag names the
-- order UTXO it was raised for and lapses the moment the order moves (fill, cancel, refund): only a flag on the CURRENT outpoint
-- counts. `kobd db replay` does not need it; a lost row only means the matcher probes again.
CREATE TABLE IF NOT EXISTS order_flags (
    covenant_id BLOB PRIMARY KEY,
    txid        BLOB NOT NULL,
    idx         INTEGER NOT NULL,
    reason      TEXT NOT NULL,
    set_daa     INTEGER NOT NULL
);

-- Market reads: candles and 24 h stats select fills by time window, and the API asks for the newest event time.
-- The fills only, as `order_events_fills` (earlier stores: `(kind, token_cov_id, ts)` over every event).
CREATE INDEX IF NOT EXISTS order_events_fill_ts ON order_events (token_id, ts) WHERE kind = 'fill';
CREATE INDEX IF NOT EXISTS order_events_ts ON order_events (ts);
CREATE INDEX IF NOT EXISTS orders_token_genesis ON orders (token_id, genesis_block, covenant_id);
-- the orders of a pair's quote token newest first (`GET /v1/orders?token=` lists a pair order under its token B too)
CREATE INDEX IF NOT EXISTS orders_quote_genesis ON orders (quote_id, genesis_block, covenant_id) WHERE quote_id IS NOT NULL;
-- The distinct programs the orders of a token pin, by skip-scan (`reads::claimed_programs`, `reads::open_standard_scale`): evaluated for
-- every order the indexer lists, so it must not read the token's orders (a bid-only token has hundreds of thousands).
CREATE INDEX IF NOT EXISTS orders_token_tpl ON orders (token_id, token_tpl_id) WHERE token_tpl_id IS NOT NULL;
-- The distinct (token, program, family) of the listed orders (the open token list): read one index seek per distinct row.
CREATE INDEX IF NOT EXISTS orders_listed_tokens ON orders (token_id, token_tpl_id, family)
    WHERE listed = 1 AND token_id IS NOT NULL AND token_tpl_id IS NOT NULL;
-- A token's listed orders oldest first (`reads::market_scale`): its earliest listed order is one seek, whatever
-- unlisted orders anyone placed before it.
CREATE INDEX IF NOT EXISTS orders_listed_genesis ON orders (token_id, genesis_block, covenant_id) WHERE listed = 1;

-- Pair-order fills (KobPair, KobCondPair, KobIfdPair): volume of the pair (A, B), never a KAS price. Prices, trades, candles and
-- last prices come ONLY from KAS-book order fills (`order_events` fills with a price); a pair fill records its event (price
-- NULL, the pair fields in `detail`) and this row. `counterparty`: route (the transaction also fills KAS-book orders of A or
-- B, which record their own trades), netting (an opposite pair order of the same pair filled in it, no KAS-book fill of A or
-- B), inventory (neither: the filler's own tokens). `price_source` is always `none`. Stamped with the block (reverted with it).
-- (Schema 14) The order and the two tokens are named by integer, as in `order_events` (`indexer::ids`).
CREATE TABLE IF NOT EXISTS pair_fills (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    block_seq    INTEGER NOT NULL,
    daa          INTEGER NOT NULL,
    ts           INTEGER NOT NULL,
    txid         BLOB NOT NULL,
    tx_pos       INTEGER NOT NULL,
    order_id     INTEGER NOT NULL,        -- orders.id of the filled pair order
    contract     TEXT NOT NULL,
    base_id      INTEGER NOT NULL,        -- ids.id of token A
    quote_id     INTEGER NOT NULL,        -- ids.id of token B
    side         INTEGER NOT NULL,        -- 1 the order sold A (ASK), 2 it bought A (BID)
    amount_a     INTEGER NOT NULL,        -- base units of A filled
    amount_b     INTEGER,                 -- base units of B the maker received (ASK) or paid (BID)
    price        INTEGER,                 -- the order's quote at the fill, B base units per whole A (`a_scale`)
    a_scale      INTEGER NOT NULL,
    tip_kas      INTEGER,                 -- sompi released to the filler
    counterparty TEXT NOT NULL,           -- route | netting | inventory
    price_source TEXT NOT NULL DEFAULT 'none'
);
CREATE INDEX IF NOT EXISTS pair_fills_pair ON pair_fills (base_id, quote_id, id);
CREATE INDEX IF NOT EXISTS pair_fills_pair_ts ON pair_fills (base_id, quote_id, ts);
CREATE INDEX IF NOT EXISTS pair_fills_block ON pair_fills (block_seq);
-- `pair_volume`: the pair volume per pair and candle bucket of each interval the pair charts serve (`iv` 1 m, 5 m, 1 h, 1 d):
-- A and B base units (decimal, summed in 128 bits) and transactions, a transaction counted once at the larger of its two sides
-- (`indexer::pair_volume`). `pair_volume_dirty`: the 1-minute buckets whose fills changed, recomputed before the
-- writer's commit. A bucket without fills has no row.
CREATE TABLE IF NOT EXISTS pair_volume (
    base_id  INTEGER NOT NULL,
    quote_id INTEGER NOT NULL,
    iv       INTEGER NOT NULL,
    t        INTEGER NOT NULL,
    vol_a    TEXT NOT NULL,
    vol_b    TEXT NOT NULL,
    txs      INTEGER NOT NULL,
    PRIMARY KEY (base_id, quote_id, iv, t)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS pair_volume_dirty (
    base_id  INTEGER NOT NULL,
    quote_id INTEGER NOT NULL,
    t        INTEGER NOT NULL,
    PRIMARY KEY (base_id, quote_id, t)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS pair_volume_fill_insert AFTER INSERT ON pair_fills BEGIN
    INSERT OR IGNORE INTO pair_volume_dirty (base_id, quote_id, t) VALUES (NEW.base_id, NEW.quote_id, NEW.ts - (NEW.ts % 60000));
END;
CREATE TRIGGER IF NOT EXISTS pair_volume_fill_delete AFTER DELETE ON pair_fills BEGIN
    INSERT OR IGNORE INTO pair_volume_dirty (base_id, quote_id, t) VALUES (OLD.base_id, OLD.quote_id, OLD.ts - (OLD.ts % 60000));
END;
CREATE TRIGGER IF NOT EXISTS pair_volume_fill_update AFTER UPDATE OF base_id, quote_id, ts, txid, side, amount_a, amount_b ON pair_fills BEGIN
    INSERT OR IGNORE INTO pair_volume_dirty (base_id, quote_id, t) VALUES (OLD.base_id, OLD.quote_id, OLD.ts - (OLD.ts % 60000));
    INSERT OR IGNORE INTO pair_volume_dirty (base_id, quote_id, t) VALUES (NEW.base_id, NEW.quote_id, NEW.ts - (NEW.ts % 60000));
END;

-- KCC-23 declarations (`kcc23.rs`). A candidate preparation: an accepted version 1 transaction whose payload is a declaration
-- (`0x00` + one strict I-JSON object, at most 16 KiB), its id-relevant fields in the record-log encoding (`kcc23::encode_tx`,
-- at most 32 KiB). Stamped with the block that accepted it (reverted with it); pruned once older than the declaration window
-- unless a declaration of the stored blocks names it.
CREATE TABLE IF NOT EXISTS kcc23_candidates (
    txid          BLOB PRIMARY KEY,
    tx            BLOB NOT NULL,
    created_block INTEGER NOT NULL,
    daa           INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS kcc23_candidates_created ON kcc23_candidates (created_block);
CREATE INDEX IF NOT EXISTS kcc23_candidates_daa ON kcc23_candidates (daa);

-- The transactions of the verified declarations (the genesis and the preparations it binds), in the record-log encoding, once per
-- transaction id however many covenant ids a genesis creates. Deleted with the last declaration that names them.
CREATE TABLE IF NOT EXISTS kcc23_txs (
    txid BLOB PRIMARY KEY,
    tx   BLOB NOT NULL
);

-- A verified KCC-23 declaration per covenant id: the launch proof (`kob-kcc23-proof/1` JSON, `GET /v1/tokens/{id}/declaration`)
-- of the genesis that spent a candidate's output, assembled from `kcc23_txs` on read (`proof` is empty; a row an earlier build
-- wrote holds the whole JSON until `kcc23::compact_legacy` moves it). The first one stays; reverted with the genesis block.
CREATE TABLE IF NOT EXISTS kcc23_declarations (
    covenant_id      BLOB PRIMARY KEY,
    proof            TEXT NOT NULL,
    preparation_txid BLOB NOT NULL,
    genesis_txid     BLOB NOT NULL,
    genesis_block    INTEGER NOT NULL,       -- blocks.seq
    genesis_daa      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS kcc23_declarations_block ON kcc23_declarations (genesis_block);
CREATE INDEX IF NOT EXISTS kcc23_declarations_preparation ON kcc23_declarations (preparation_txid);
CREATE INDEX IF NOT EXISTS kcc23_declarations_genesis ON kcc23_declarations (genesis_txid);

-- The creator lock a declaration names, by the lock's key (`GET /v1/creator-locks`, `kcc23::creator_locks`, paged on
-- (genesis_block, covenant_id)). Written with the declaration (`kcc23::apply`: the lock its preparation's declaration names;
-- the read verifies the proof again) and deleted with it by the trigger. A store without it gets it filled once
-- (`kcc23::backfill_locks`, `meta.kcc23_locks`).
CREATE TABLE IF NOT EXISTS kcc23_locks (
    lock_key      BLOB NOT NULL,
    genesis_block INTEGER NOT NULL,          -- the declaration's
    covenant_id   BLOB NOT NULL,
    PRIMARY KEY (lock_key, genesis_block, covenant_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS kcc23_locks_covenant ON kcc23_locks (covenant_id);
CREATE TRIGGER IF NOT EXISTS kcc23_locks_delete AFTER DELETE ON kcc23_declarations BEGIN
    DELETE FROM kcc23_locks WHERE covenant_id = OLD.covenant_id;
END;

-- The automatic creator locks (`docs/spec/creator-lock-auto.md`) by their time, for the keepers that release them
-- (`GET /v1/creator-locks?due=`, `kcc23::due_locks`). Written with the declaration when its proof verifies to an automatic
-- lock (`kcc23::put_lock`), deleted with it by the trigger. A store without it gets it filled once (`kcc23::backfill_locks`,
-- `meta.kcc23_auto_locks`).
CREATE TABLE IF NOT EXISTS kcc23_auto_locks (
    until         INTEGER NOT NULL,          -- unix ms
    covenant_id   BLOB NOT NULL,
    genesis_block INTEGER NOT NULL,
    genesis_txid  BLOB NOT NULL,
    idx           INTEGER NOT NULL,          -- the locked genesis output
    PRIMARY KEY (until, covenant_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS kcc23_auto_locks_covenant ON kcc23_auto_locks (covenant_id);
CREATE TRIGGER IF NOT EXISTS kcc23_auto_locks_delete AFTER DELETE ON kcc23_declarations BEGIN
    DELETE FROM kcc23_auto_locks WHERE covenant_id = OLD.covenant_id;
END;
-- The automatic locks whose locked output is still an unspent holding, by their time (`kcc23::due_locks`): a released lock leaves
-- it, so the keepers' read does not walk every lock released so far. Kept by the triggers below from the locks and the
-- holdings; `db::backfill_auto_live` fills it once (`meta.kcc23_auto_live`). Created in place.
CREATE INDEX IF NOT EXISTS kcc23_auto_locks_output ON kcc23_auto_locks (genesis_txid, idx);
CREATE TABLE IF NOT EXISTS kcc23_auto_live (
    until         INTEGER NOT NULL,
    covenant_id   BLOB NOT NULL,
    PRIMARY KEY (until, covenant_id)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS kcc23_auto_live_lock_insert AFTER INSERT ON kcc23_auto_locks BEGIN
    INSERT OR IGNORE INTO kcc23_auto_live (until, covenant_id) SELECT NEW.until, NEW.covenant_id
        WHERE EXISTS (SELECT 1 FROM token_holdings h WHERE h.idx = NEW.idx AND h.spent_block IS NULL
                      AND h.tx_id = (SELECT id FROM txs WHERE substr(h, 1, 8) = substr(NEW.genesis_txid, 1, 8) AND h = NEW.genesis_txid));
END;
CREATE TRIGGER IF NOT EXISTS kcc23_auto_live_lock_delete AFTER DELETE ON kcc23_auto_locks BEGIN
    DELETE FROM kcc23_auto_live WHERE until = OLD.until AND covenant_id = OLD.covenant_id;
END;
CREATE TRIGGER IF NOT EXISTS kcc23_auto_live_holding_insert AFTER INSERT ON token_holdings WHEN NEW.spent_block IS NULL BEGIN
    INSERT OR IGNORE INTO kcc23_auto_live (until, covenant_id) SELECT a.until, a.covenant_id FROM kcc23_auto_locks a
        WHERE a.genesis_txid = (SELECT h FROM txs WHERE id = NEW.tx_id) AND a.idx = NEW.idx;
END;
CREATE TRIGGER IF NOT EXISTS kcc23_auto_live_holding_update AFTER UPDATE OF spent_block, tx_id, idx ON token_holdings BEGIN
    DELETE FROM kcc23_auto_live WHERE (until, covenant_id) IN (SELECT a.until, a.covenant_id FROM kcc23_auto_locks a
        WHERE a.genesis_txid = (SELECT h FROM txs WHERE id = OLD.tx_id) AND a.idx = OLD.idx);
    INSERT OR IGNORE INTO kcc23_auto_live (until, covenant_id) SELECT a.until, a.covenant_id FROM kcc23_auto_locks a
        WHERE NEW.spent_block IS NULL AND a.genesis_txid = (SELECT h FROM txs WHERE id = NEW.tx_id) AND a.idx = NEW.idx;
END;
CREATE TRIGGER IF NOT EXISTS kcc23_auto_live_holding_delete AFTER DELETE ON token_holdings BEGIN
    DELETE FROM kcc23_auto_live WHERE (until, covenant_id) IN (SELECT a.until, a.covenant_id FROM kcc23_auto_locks a
        WHERE a.genesis_txid = (SELECT h FROM txs WHERE id = OLD.tx_id) AND a.idx = OLD.idx);
END;

-- Row counts `GET /v1/health` reports (`reads::counters`), kept by the triggers below in the transaction of every write
-- (a batch, a revert, a replay, an operator import), so a health check reads a few rows instead of counting the history.
-- name: orders | orders_listed | rejects | fills | status:<order_state.status>. A database without them gets them at
-- start-up, counted once (`db::backfill_counters`). (Schema 11) `orders_all`: the orders ever stored, which the lean pruning does not
-- take back (`GET /v1/stats` all time; a revert does); counted once from `orders` for a store that did not have it (`db::backfill_all_time`).
--
-- `order_state` is written with INSERT OR REPLACE: the replaced row's status leaves its count in the BEFORE INSERT trigger
-- (REPLACE fires no delete trigger while `recursive_triggers` is off, as every connection sets it, `db::pragmas`).
CREATE TABLE IF NOT EXISTS counters (
    name TEXT PRIMARY KEY,
    n    INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TRIGGER IF NOT EXISTS counters_orders_insert AFTER INSERT ON orders BEGIN
    INSERT INTO counters (name, n) VALUES ('orders', 1) ON CONFLICT (name) DO UPDATE SET n = n + 1;
    INSERT INTO counters (name, n) VALUES ('orders_all', 1) ON CONFLICT (name) DO UPDATE SET n = n + 1;
    INSERT INTO counters (name, n) VALUES ('orders_listed', NEW.listed = 1) ON CONFLICT (name) DO UPDATE SET n = n + excluded.n;
END;
CREATE TRIGGER IF NOT EXISTS counters_orders_delete AFTER DELETE ON orders BEGIN
    UPDATE counters SET n = n - 1 WHERE name = 'orders';
    UPDATE counters SET n = n - 1 WHERE name = 'orders_all' AND NOT EXISTS (SELECT 1 FROM meta WHERE k = 'pruning');
    UPDATE counters SET n = n - (OLD.listed = 1) WHERE name = 'orders_listed';
END;
CREATE TRIGGER IF NOT EXISTS counters_orders_listed AFTER UPDATE OF listed ON orders WHEN (OLD.listed = 1) != (NEW.listed = 1) BEGIN
    INSERT INTO counters (name, n) VALUES ('orders_listed', (NEW.listed = 1) - (OLD.listed = 1))
        ON CONFLICT (name) DO UPDATE SET n = n + excluded.n;
END;
CREATE TRIGGER IF NOT EXISTS counters_state_replace BEFORE INSERT ON order_state BEGIN
    UPDATE counters SET n = n - 1
        WHERE name = 'status:' || (SELECT s.status FROM order_state s WHERE s.order_id = NEW.order_id);
END;
CREATE TRIGGER IF NOT EXISTS counters_state_insert AFTER INSERT ON order_state BEGIN
    INSERT INTO counters (name, n) VALUES ('status:' || NEW.status, 1) ON CONFLICT (name) DO UPDATE SET n = n + 1;
END;
CREATE TRIGGER IF NOT EXISTS counters_state_delete AFTER DELETE ON order_state BEGIN
    UPDATE counters SET n = n - 1 WHERE name = 'status:' || OLD.status;
END;
CREATE TRIGGER IF NOT EXISTS counters_state_update AFTER UPDATE OF status ON order_state WHEN OLD.status IS NOT NEW.status BEGIN
    UPDATE counters SET n = n - 1 WHERE name = 'status:' || OLD.status;
    INSERT INTO counters (name, n) VALUES ('status:' || NEW.status, 1) ON CONFLICT (name) DO UPDATE SET n = n + 1;
END;
CREATE TRIGGER IF NOT EXISTS counters_rejects_insert AFTER INSERT ON rejects BEGIN
    INSERT INTO counters (name, n) VALUES ('rejects', 1) ON CONFLICT (name) DO UPDATE SET n = n + 1;
END;
CREATE TRIGGER IF NOT EXISTS counters_rejects_delete AFTER DELETE ON rejects BEGIN
    UPDATE counters SET n = n - 1 WHERE name = 'rejects';
END;
-- `kcc23_candidate_bytes`: the bytes the KCC-23 candidates hold, `length(tx)` plus 64 for the row and its keys
-- (`kcc23::CANDIDATE_ROW_BYTES`), which `kcc23::prune` holds to `kcc23::MAX_CANDIDATE_STORE_BYTES`. Counted once for a
-- store without it (`db::backfill_candidate_bytes`).
CREATE TRIGGER IF NOT EXISTS counters_kcc23_candidates_insert AFTER INSERT ON kcc23_candidates BEGIN
    INSERT INTO counters (name, n) VALUES ('kcc23_candidate_bytes', length(NEW.tx) + 64)
        ON CONFLICT (name) DO UPDATE SET n = n + excluded.n;
END;
CREATE TRIGGER IF NOT EXISTS counters_kcc23_candidates_delete AFTER DELETE ON kcc23_candidates BEGIN
    UPDATE counters SET n = n - (length(OLD.tx) + 64) WHERE name = 'kcc23_candidate_bytes';
END;
CREATE TRIGGER IF NOT EXISTS counters_fills_insert AFTER INSERT ON order_events WHEN NEW.kind = 'fill' BEGIN
    INSERT INTO counters (name, n) VALUES ('fills', 1) ON CONFLICT (name) DO UPDATE SET n = n + 1;
END;
CREATE TRIGGER IF NOT EXISTS counters_fills_delete AFTER DELETE ON order_events WHEN OLD.kind = 'fill' BEGIN
    UPDATE counters SET n = n - 1 WHERE name = 'fills';
END;
CREATE TRIGGER IF NOT EXISTS counters_fills_update AFTER UPDATE OF kind ON order_events WHEN (OLD.kind = 'fill') != (NEW.kind = 'fill') BEGIN
    INSERT INTO counters (name, n) VALUES ('fills', (NEW.kind = 'fill') - (OLD.kind = 'fill'))
        ON CONFLICT (name) DO UPDATE SET n = n + excluded.n;
END;

-- Schema 10: the activity totals (`GET /v1/stats`, `indexer::activity`), kept by the triggers below in the transaction of every write
-- (a batch, a revert, a replay, the lean pruning), so the totals of all time or of any window cost a few hundred bucket rows instead of
-- a scan of the history. A revert deletes the events and orders of its block, and the delete triggers take back exactly what the
-- insert triggers added (the fee is the event's own column). A store without them gets them counted once (`db::backfill_activity`).
--
-- Schema 11: the lean pruning (`indexer::lean`) deletes old rows inside a transaction that holds the `meta` key `pruning`, and the
-- delete triggers take nothing back while it is there: the totals are of everything the store ever indexed, not only of what it
-- still holds (a revert, which never reaches a pruned row, still takes back exactly what its block added). The key never outlives
-- the pruning's transaction.

-- The script public keys (version + script) that funded fill transactions, by integer; never deleted (like `ids`).
CREATE TABLE IF NOT EXISTS scripts (
    id  INTEGER PRIMARY KEY,
    spk BLOB NOT NULL UNIQUE
);

-- Per bucket of block time: the fill events, the tips they released, the `create` events (orders placed) and (schema 11) the
-- executors' transactions (`executor_txs`). Two bucket sizes, so a window from any minute reads the minutes up to its first whole
-- hour and the hours after it. A bucket row goes when it counts nothing.
CREATE TABLE IF NOT EXISTS activity (
    iv          INTEGER NOT NULL,              -- 60000 | 3600000 (ms)
    t           INTEGER NOT NULL,              -- bucket start (ms)
    fills       INTEGER NOT NULL,
    fees        INTEGER NOT NULL,              -- sompi: the priority tips of the fills (`order_events.fee`)
    orders      INTEGER NOT NULL,
    txs         INTEGER NOT NULL DEFAULT 0,    -- executors' transactions (schema 11), known or not
    income      INTEGER NOT NULL DEFAULT 0,    -- sompi they left to their senders (`executor_txs.income`), the known ones
    income_n    INTEGER NOT NULL DEFAULT 0,    -- transactions whose income is known
    miner_fees  INTEGER NOT NULL DEFAULT 0,    -- sompi of network fees (`executor_txs.miner_fee`), the known ones
    miner_fee_n INTEGER NOT NULL DEFAULT 0,    -- transactions whose network fee is known
    net         INTEGER NOT NULL DEFAULT 0,    -- sompi: income - network fee of the transactions where both are known
    net_n       INTEGER NOT NULL DEFAULT 0,    -- those transactions
    own_n       INTEGER NOT NULL DEFAULT 0,    -- (schema 13) own trades: their income is not counted (`executor_txs.own_trade`)
    PRIMARY KEY (iv, t)
) WITHOUT ROWID;

-- Per maker (kind 1, ids.id of the key) and per executor (kind 2, scripts.id): the newest block (blocks.seq) of an order it placed or
-- of a fill it funded, so the distinct ones of a window are one index range. A delete takes it back to the newest one left (one seek
-- of `orders_maker_genesis` or `order_events_executor`), and drops it with its last order or fill unless the lean pruning deleted
-- some of its rows (`kept`, schema 11: it stays counted for all time, at block 0 once nothing of it is left).
CREATE TABLE IF NOT EXISTS actors (
    kind       INTEGER NOT NULL,
    actor_id   INTEGER NOT NULL,
    last_block INTEGER NOT NULL,
    kept       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (kind, actor_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS actors_last ON actors (kind, last_block);
CREATE INDEX IF NOT EXISTS order_events_executor ON order_events (executor_id, block_seq) WHERE kind = 'fill' AND executor_id IS NOT NULL;

CREATE TRIGGER IF NOT EXISTS activity_insert AFTER INSERT ON order_events WHEN NEW.kind IN ('fill', 'create') BEGIN
    INSERT INTO activity (iv, t, fills, fees, orders)
        SELECT v.iv, NEW.ts - NEW.ts % v.iv, NEW.kind = 'fill', CASE WHEN NEW.kind = 'fill' THEN COALESCE(NEW.fee, 0) ELSE 0 END,
               NEW.kind = 'create'
        FROM (SELECT 60000 AS iv UNION ALL SELECT 3600000) v WHERE true
        ON CONFLICT (iv, t) DO UPDATE SET fills = fills + excluded.fills, fees = fees + excluded.fees, orders = orders + excluded.orders;
END;
CREATE TRIGGER IF NOT EXISTS activity_delete AFTER DELETE ON order_events
    WHEN OLD.kind IN ('fill', 'create') AND NOT EXISTS (SELECT 1 FROM meta WHERE k = 'pruning') BEGIN
    UPDATE activity SET fills = fills - (OLD.kind = 'fill'), fees = fees - CASE WHEN OLD.kind = 'fill' THEN COALESCE(OLD.fee, 0) ELSE 0 END,
                        orders = orders - (OLD.kind = 'create')
        WHERE (iv = 60000 AND t = OLD.ts - OLD.ts % 60000) OR (iv = 3600000 AND t = OLD.ts - OLD.ts % 3600000);
    DELETE FROM activity WHERE ((iv = 60000 AND t = OLD.ts - OLD.ts % 60000) OR (iv = 3600000 AND t = OLD.ts - OLD.ts % 3600000))
        AND fills <= 0 AND orders <= 0 AND txs <= 0;
END;
CREATE TRIGGER IF NOT EXISTS activity_update AFTER UPDATE OF kind, ts, fee ON order_events
    WHEN (OLD.kind IN ('fill', 'create') OR NEW.kind IN ('fill', 'create'))
     AND (OLD.kind IS NOT NEW.kind OR OLD.ts IS NOT NEW.ts OR OLD.fee IS NOT NEW.fee) BEGIN
    UPDATE activity SET fills = fills - (OLD.kind = 'fill'), fees = fees - CASE WHEN OLD.kind = 'fill' THEN COALESCE(OLD.fee, 0) ELSE 0 END,
                        orders = orders - (OLD.kind = 'create')
        WHERE OLD.kind IN ('fill', 'create')
          AND ((iv = 60000 AND t = OLD.ts - OLD.ts % 60000) OR (iv = 3600000 AND t = OLD.ts - OLD.ts % 3600000));
    DELETE FROM activity WHERE ((iv = 60000 AND t = OLD.ts - OLD.ts % 60000) OR (iv = 3600000 AND t = OLD.ts - OLD.ts % 3600000))
        AND fills <= 0 AND orders <= 0 AND txs <= 0;
    INSERT INTO activity (iv, t, fills, fees, orders)
        SELECT v.iv, NEW.ts - NEW.ts % v.iv, NEW.kind = 'fill', CASE WHEN NEW.kind = 'fill' THEN COALESCE(NEW.fee, 0) ELSE 0 END,
               NEW.kind = 'create'
        FROM (SELECT 60000 AS iv UNION ALL SELECT 3600000) v WHERE NEW.kind IN ('fill', 'create')
        ON CONFLICT (iv, t) DO UPDATE SET fills = fills + excluded.fills, fees = fees + excluded.fees, orders = orders + excluded.orders;
END;

-- Schema 11: one row per transaction an executor sent (it spends a tracked order by anything but the maker's cancel: a fill, a
-- refund, a kill, an expiry, a keeper's arm or trail, a merge), stamped with its block (a revert deletes it) and never updated:
-- * `income`: what the transaction left to its sender before the network fee, in sompi: the KAS of the KOB order inputs it spent
--   (order UTXOs and their custody carriers) minus the KAS of the outputs the orders own or pay (maker payouts, refunds,
--   deliveries, continuations, custodies, exits; `indexer::income`), so the crossing spread, auction margins, priority tips and
--   keeper tips. NULL: unknown (an order input whose state is unproven, a maker's cancel in the same transaction, a spend this
--   build cannot classify, or a transaction a migration found already indexed);
-- * `own_trade` (schema 13): 1 when the sender trades for itself (`indexer::income`: its own tokens go in, or tokens come out that no
--   order owns and no covenant pins): its income is kept here but not counted in the totals (`own_n`); its network fee is;
-- * `miner_fee`: its network fee, what its inputs held (`record::TxRecord::in_value`, the node's own UTXO entries) minus its
--   outputs. NULL: unknown (a record written before 2026-11-12, or a node that did not report every input's value).
CREATE TABLE IF NOT EXISTS executor_txs (
    id        INTEGER PRIMARY KEY,
    block_seq INTEGER NOT NULL,
    daa       INTEGER NOT NULL,
    ts        INTEGER NOT NULL,
    txid      BLOB NOT NULL,
    income    INTEGER,
    miner_fee INTEGER,
    own_trade INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS executor_txs_block ON executor_txs (block_seq);

CREATE TRIGGER IF NOT EXISTS executor_txs_insert AFTER INSERT ON executor_txs BEGIN
    INSERT INTO activity (iv, t, fills, fees, orders, txs, income, income_n, miner_fees, miner_fee_n, net, net_n, own_n)
        SELECT v.iv, NEW.ts - NEW.ts % v.iv, 0, 0, 0, 1, COALESCE(c.income, 0), c.income IS NOT NULL,
               COALESCE(NEW.miner_fee, 0), NEW.miner_fee IS NOT NULL, COALESCE(c.income - NEW.miner_fee, 0),
               c.income IS NOT NULL AND NEW.miner_fee IS NOT NULL, NEW.own_trade
        FROM (SELECT 60000 AS iv UNION ALL SELECT 3600000) v, (SELECT CASE WHEN NEW.own_trade = 0 THEN NEW.income END AS income) c WHERE true
        ON CONFLICT (iv, t) DO UPDATE SET txs = txs + 1, income = income + excluded.income, income_n = income_n + excluded.income_n,
            miner_fees = miner_fees + excluded.miner_fees, miner_fee_n = miner_fee_n + excluded.miner_fee_n,
            net = net + excluded.net, net_n = net_n + excluded.net_n, own_n = own_n + excluded.own_n;
END;
CREATE TRIGGER IF NOT EXISTS executor_txs_delete AFTER DELETE ON executor_txs
    WHEN NOT EXISTS (SELECT 1 FROM meta WHERE k = 'pruning') BEGIN
    UPDATE activity SET txs = txs - 1,
                        income = income - (CASE WHEN OLD.own_trade = 0 THEN COALESCE(OLD.income, 0) ELSE 0 END),
                        income_n = income_n - (OLD.own_trade = 0 AND OLD.income IS NOT NULL),
                        miner_fees = miner_fees - COALESCE(OLD.miner_fee, 0), miner_fee_n = miner_fee_n - (OLD.miner_fee IS NOT NULL),
                        net = net - (CASE WHEN OLD.own_trade = 0 THEN COALESCE(OLD.income - OLD.miner_fee, 0) ELSE 0 END),
                        net_n = net_n - (OLD.own_trade = 0 AND OLD.income IS NOT NULL AND OLD.miner_fee IS NOT NULL),
                        own_n = own_n - OLD.own_trade
        WHERE (iv = 60000 AND t = OLD.ts - OLD.ts % 60000) OR (iv = 3600000 AND t = OLD.ts - OLD.ts % 3600000);
    DELETE FROM activity WHERE ((iv = 60000 AND t = OLD.ts - OLD.ts % 60000) OR (iv = 3600000 AND t = OLD.ts - OLD.ts % 3600000))
        AND fills <= 0 AND orders <= 0 AND txs <= 0;
END;

-- The actors' rows: the lean pruning marks the actor `kept` and leaves its block (the pruned row was real history); any other delete
-- takes it back to the newest row left, and drops it with its last row unless it is kept (then block 0: all time only).
CREATE TRIGGER IF NOT EXISTS actors_order_insert AFTER INSERT ON orders WHEN NEW.maker_id IS NOT NULL BEGIN
    INSERT INTO actors (kind, actor_id, last_block) VALUES (1, NEW.maker_id, NEW.genesis_block)
        ON CONFLICT (kind, actor_id) DO UPDATE SET last_block = MAX(last_block, excluded.last_block);
END;
CREATE TRIGGER IF NOT EXISTS actors_order_delete AFTER DELETE ON orders WHEN OLD.maker_id IS NOT NULL BEGIN
    UPDATE actors SET kept = 1 WHERE kind = 1 AND actor_id = OLD.maker_id AND EXISTS (SELECT 1 FROM meta WHERE k = 'pruning');
    DELETE FROM actors WHERE kind = 1 AND actor_id = OLD.maker_id AND kept = 0
        AND NOT EXISTS (SELECT 1 FROM orders WHERE maker_id = OLD.maker_id);
    UPDATE actors SET last_block = COALESCE((SELECT MAX(genesis_block) FROM orders WHERE maker_id = OLD.maker_id), 0)
        WHERE kind = 1 AND actor_id = OLD.maker_id AND NOT EXISTS (SELECT 1 FROM meta WHERE k = 'pruning');
END;
CREATE TRIGGER IF NOT EXISTS actors_order_update AFTER UPDATE OF maker_id, genesis_block ON orders
    WHEN OLD.maker_id IS NOT NEW.maker_id OR OLD.genesis_block IS NOT NEW.genesis_block BEGIN
    DELETE FROM actors WHERE kind = 1 AND actor_id = OLD.maker_id AND kept = 0
        AND NOT EXISTS (SELECT 1 FROM orders WHERE maker_id = OLD.maker_id);
    UPDATE actors SET last_block = COALESCE((SELECT MAX(genesis_block) FROM orders WHERE maker_id = OLD.maker_id), 0)
        WHERE kind = 1 AND actor_id = OLD.maker_id;
    INSERT INTO actors (kind, actor_id, last_block) SELECT 1, NEW.maker_id, NEW.genesis_block WHERE NEW.maker_id IS NOT NULL
        ON CONFLICT (kind, actor_id) DO UPDATE SET last_block = MAX(last_block, excluded.last_block);
END;
CREATE TRIGGER IF NOT EXISTS actors_fill_insert AFTER INSERT ON order_events WHEN NEW.kind = 'fill' AND NEW.executor_id IS NOT NULL BEGIN
    INSERT INTO actors (kind, actor_id, last_block) VALUES (2, NEW.executor_id, NEW.block_seq)
        ON CONFLICT (kind, actor_id) DO UPDATE SET last_block = MAX(last_block, excluded.last_block);
END;
CREATE TRIGGER IF NOT EXISTS actors_fill_delete AFTER DELETE ON order_events WHEN OLD.kind = 'fill' AND OLD.executor_id IS NOT NULL BEGIN
    UPDATE actors SET kept = 1 WHERE kind = 2 AND actor_id = OLD.executor_id AND EXISTS (SELECT 1 FROM meta WHERE k = 'pruning');
    DELETE FROM actors WHERE kind = 2 AND actor_id = OLD.executor_id AND kept = 0
        AND NOT EXISTS (SELECT 1 FROM order_events WHERE kind = 'fill' AND executor_id = OLD.executor_id);
    UPDATE actors SET last_block = COALESCE((SELECT MAX(block_seq) FROM order_events WHERE kind = 'fill' AND executor_id = OLD.executor_id), 0)
        WHERE kind = 2 AND actor_id = OLD.executor_id AND NOT EXISTS (SELECT 1 FROM meta WHERE k = 'pruning');
END;
CREATE TRIGGER IF NOT EXISTS actors_fill_update AFTER UPDATE OF kind, executor_id, block_seq ON order_events
    WHEN (OLD.kind = 'fill' AND OLD.executor_id IS NOT NULL) OR (NEW.kind = 'fill' AND NEW.executor_id IS NOT NULL) BEGIN
    DELETE FROM actors WHERE kind = 2 AND actor_id = OLD.executor_id AND kept = 0
        AND NOT EXISTS (SELECT 1 FROM order_events WHERE kind = 'fill' AND executor_id = OLD.executor_id);
    UPDATE actors SET last_block = COALESCE((SELECT MAX(block_seq) FROM order_events WHERE kind = 'fill' AND executor_id = OLD.executor_id), 0)
        WHERE kind = 2 AND actor_id = OLD.executor_id;
    INSERT INTO actors (kind, actor_id, last_block) SELECT 2, NEW.executor_id, NEW.block_seq
        WHERE NEW.kind = 'fill' AND NEW.executor_id IS NOT NULL
        ON CONFLICT (kind, actor_id) DO UPDATE SET last_block = MAX(last_block, excluded.last_block);
END;

-- The plain outputs of the recorded transactions (`indexer::outputs`): what an input of a later recorded transaction held when its record
-- has no input values (a frame written before 2026-11-12), so its network fee is still known when every input resolves. Stamped with the
-- block that created and the one that spent them (a revert deletes and un-spends); a spent row goes once final, an unspent one after
-- `outputs::RETENTION_DAA`.
CREATE TABLE IF NOT EXISTS recorded_outputs (
    txid          BLOB NOT NULL,
    idx           INTEGER NOT NULL,
    value         INTEGER NOT NULL,
    created_block INTEGER NOT NULL,
    created_daa   INTEGER NOT NULL,
    spent_block   INTEGER,
    spent_daa     INTEGER,
    PRIMARY KEY (txid, idx)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS recorded_outputs_created ON recorded_outputs (created_block);
CREATE INDEX IF NOT EXISTS recorded_outputs_spent ON recorded_outputs (spent_block) WHERE spent_block IS NOT NULL;
CREATE INDEX IF NOT EXISTS recorded_outputs_spent_daa ON recorded_outputs (spent_daa) WHERE spent_daa IS NOT NULL;
CREATE INDEX IF NOT EXISTS recorded_outputs_live_daa ON recorded_outputs (created_daa) WHERE spent_daa IS NULL;

-- (finding R4C2-2) The live books, kept by the triggers below from `orders` and `order_state`, and their fillable window by the writer
-- (`db::maintain_live_books`, at every commit); `db::backfill_book_live` fills them once (`meta.book_live`). The book and pair
-- reads take a bounded prefix of the rows fillable now (`open` = 1), in their order: a row that cannot be filled now is outside
-- the index range they read, so it costs them nothing and takes no place.
-- `book_live`: each order of a KAS book that is open or partial, listed, in a book and priced, best first per token side: keyed by
-- its price per base unit (`price / scale`, a REAL; a bid's negated, so both sides read ascending; a curve's current level), then
-- age and covenant id (`reads::book_from`). `auction`: its quote moves (a decaying ask, a rising bid, an armed entry), read apart.
CREATE TABLE IF NOT EXISTS book_live (
    order_id      INTEGER PRIMARY KEY,    -- orders.id
    token_id      INTEGER NOT NULL,
    side          INTEGER NOT NULL,
    key           REAL NOT NULL,
    genesis_block INTEGER NOT NULL,
    covenant_id   BLOB NOT NULL,
    -- When the current state can be filled, set by the writer (`db::maintain_live_books`): NULL until then. `open`: 0 not yet
    -- (`open_from` after the store's DAA score), 1 fillable, 2 past `closed_from` (soft expiry, idle, expiry), 3 never as it
    -- stands (`ok` 0: no exact custody, possibly frozen, a taker kind, an unarmed entry, nothing left), 4 past its day-order
    -- `deadline` (unix seconds). A row the writer has not set yet (`ok` NULL, an older build's write) counts as 1, and the
    -- reads decide it row by row.
    open_from     INTEGER,
    closed_from   INTEGER,
    deadline      INTEGER,
    ok            INTEGER,
    open          INTEGER NOT NULL DEFAULT 1,
    auction       INTEGER NOT NULL DEFAULT 0,
    -- The resting levels a read counts (a curve: its remaining levels), set by the writer. An older store gains the
    -- column at open (`db::migrate`).
    levels        INTEGER,
    -- The base units one fill can take, set by the writer (`takeable::kas_offer`, finding R6C2a-2): what a read shows at most.
    offer         INTEGER,
    -- A curve's smallest valid fill (its minimum fill as KIP-9 raises it), set by the writer: a read shows and ranks the
    -- curve by it (finding R7C2a-2).
    take_min      INTEGER,
    -- A curve's least payout to its maker of a partial fill (`matcher::candidate::curve_pay_floor`: KIP-9 over the whole
    -- fill, bounded by its carrier and custody), set by the writer; NULL: every fill ends the curve (or not a curve). The
    -- reads apply it to the curve's later steps. An older store gains the column at open (`db::ensure_live_columns`).
    pay_floor     INTEGER
);
CREATE INDEX IF NOT EXISTS book_live_key ON book_live (token_id, side, open, auction, key, genesis_block, covenant_id);
CREATE INDEX IF NOT EXISTS book_live_pending ON book_live (token_id, side, open, open_from);
CREATE INDEX IF NOT EXISTS book_live_unset ON book_live (order_id) WHERE ok IS NULL;
CREATE INDEX IF NOT EXISTS book_live_opens ON book_live (open, open_from);
CREATE INDEX IF NOT EXISTS book_live_closes ON book_live (open, closed_from);
CREATE INDEX IF NOT EXISTS book_live_deadline ON book_live (open, deadline) WHERE deadline IS NOT NULL;
-- `pair_live`: each pair order that is open or partial and listed, oldest first (`pairs::pair_orders`, `pairs::pairs`).
CREATE TABLE IF NOT EXISTS pair_live (
    order_id      INTEGER PRIMARY KEY,    -- orders.id
    token_id      INTEGER NOT NULL,       -- the base token A
    quote_id      INTEGER NOT NULL,       -- the quote token B
    genesis_block INTEGER NOT NULL,
    covenant_id   BLOB NOT NULL,
    -- When the current state can be filled, set by the writer (`db::maintain_live_books`): NULL until then. `open`: 0 not yet
    -- (`open_from` after the store's DAA score), 1 fillable, 2 past `closed_from` (soft expiry, idle, expiry), 3 never as it
    -- stands (`ok` 0: no exact custody, possibly frozen, a taker kind, an unarmed entry, nothing left), 4 past its day-order
    -- `deadline` (unix seconds). A row the writer has not set yet (`ok` NULL, an older build's write) counts as 1, and the
    -- reads decide it row by row.
    open_from     INTEGER,
    closed_from   INTEGER,
    deadline      INTEGER,
    ok            INTEGER,
    open          INTEGER NOT NULL DEFAULT 1,
    -- What the reads take of the order, set by the writer with `ok` (`pairs::PairSpec`): its side (ask: it sells A),
    -- `entry` (a `KobIfdPair`), scale(A), the amount one fill can take, and its quote as a function of the DAA score. An
    -- older store gains the columns at open (`db::migrate`).
    ask           INTEGER,
    entry         INTEGER,
    scale         INTEGER,
    amount        INTEGER,
    q_kind        INTEGER,
    quote         INTEGER,
    q_end         INTEGER,
    q_slope       INTEGER,
    q_step        INTEGER,
    q_origin      INTEGER
);
CREATE INDEX IF NOT EXISTS pair_live_pair ON pair_live (token_id, quote_id, open, genesis_block, covenant_id);
CREATE INDEX IF NOT EXISTS pair_live_base ON pair_live (token_id, open, genesis_block, covenant_id);
CREATE INDEX IF NOT EXISTS pair_live_quote ON pair_live (quote_id, open, genesis_block, covenant_id);
CREATE INDEX IF NOT EXISTS pair_live_age ON pair_live (open, genesis_block, covenant_id);
CREATE INDEX IF NOT EXISTS pair_live_pending ON pair_live (token_id, quote_id, open, open_from);
CREATE INDEX IF NOT EXISTS pair_live_unset ON pair_live (order_id) WHERE ok IS NULL;
CREATE INDEX IF NOT EXISTS pair_live_opens ON pair_live (open, open_from);
CREATE INDEX IF NOT EXISTS pair_live_closes ON pair_live (open, closed_from);
CREATE INDEX IF NOT EXISTS pair_live_deadline ON pair_live (open, deadline) WHERE deadline IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS book_live_state_insert AFTER INSERT ON order_state BEGIN
    DELETE FROM book_live WHERE order_id = NEW.order_id;
    DELETE FROM pair_live WHERE order_id = NEW.order_id;
    INSERT INTO book_live (order_id, token_id, side, key, genesis_block, covenant_id)
        SELECT o.id, o.token_id, o.side, CASE o.side WHEN 2 THEN -1.0 ELSE 1.0 END * o.price / MAX(COALESCE(o.scale, 1), 1),
               o.genesis_block, o.covenant_id
        FROM orders o WHERE o.id = NEW.order_id AND NEW.status IN ('open','partial') AND o.listed = 1 AND o.in_book = 1
            AND o.price IS NOT NULL AND o.token_id IS NOT NULL;
    INSERT INTO pair_live (order_id, token_id, quote_id, genesis_block, covenant_id)
        SELECT o.id, o.token_id, o.quote_id, o.genesis_block, o.covenant_id
        FROM orders o WHERE o.id = NEW.order_id AND NEW.status IN ('open','partial') AND o.listed = 1 AND o.quote_id IS NOT NULL
            AND o.token_id IS NOT NULL;
END;
CREATE TRIGGER IF NOT EXISTS book_live_state_update AFTER UPDATE OF status ON order_state BEGIN
    DELETE FROM book_live WHERE order_id = OLD.order_id;
    DELETE FROM pair_live WHERE order_id = OLD.order_id;
    INSERT INTO book_live (order_id, token_id, side, key, genesis_block, covenant_id)
        SELECT o.id, o.token_id, o.side, CASE o.side WHEN 2 THEN -1.0 ELSE 1.0 END * o.price / MAX(COALESCE(o.scale, 1), 1),
               o.genesis_block, o.covenant_id
        FROM orders o WHERE o.id = NEW.order_id AND NEW.status IN ('open','partial') AND o.listed = 1 AND o.in_book = 1
            AND o.price IS NOT NULL AND o.token_id IS NOT NULL;
    INSERT INTO pair_live (order_id, token_id, quote_id, genesis_block, covenant_id)
        SELECT o.id, o.token_id, o.quote_id, o.genesis_block, o.covenant_id
        FROM orders o WHERE o.id = NEW.order_id AND NEW.status IN ('open','partial') AND o.listed = 1 AND o.quote_id IS NOT NULL
            AND o.token_id IS NOT NULL;
END;
CREATE TRIGGER IF NOT EXISTS book_live_state_delete AFTER DELETE ON order_state BEGIN
    DELETE FROM book_live WHERE order_id = OLD.order_id;
    DELETE FROM pair_live WHERE order_id = OLD.order_id;
END;
CREATE TRIGGER IF NOT EXISTS book_live_order_insert AFTER INSERT ON orders BEGIN
    DELETE FROM book_live WHERE order_id = NEW.id;
    DELETE FROM pair_live WHERE order_id = NEW.id;
    INSERT INTO book_live (order_id, token_id, side, key, genesis_block, covenant_id)
        SELECT NEW.id, NEW.token_id, NEW.side, CASE NEW.side WHEN 2 THEN -1.0 ELSE 1.0 END * NEW.price / MAX(COALESCE(NEW.scale, 1), 1),
               NEW.genesis_block, NEW.covenant_id
        FROM order_state s WHERE s.order_id = NEW.id AND s.status IN ('open','partial') AND NEW.listed = 1 AND NEW.in_book = 1
            AND NEW.price IS NOT NULL AND NEW.token_id IS NOT NULL;
    INSERT INTO pair_live (order_id, token_id, quote_id, genesis_block, covenant_id)
        SELECT NEW.id, NEW.token_id, NEW.quote_id, NEW.genesis_block, NEW.covenant_id
        FROM order_state s WHERE s.order_id = NEW.id AND s.status IN ('open','partial') AND NEW.listed = 1 AND NEW.quote_id IS NOT NULL
            AND NEW.token_id IS NOT NULL;
END;
CREATE TRIGGER IF NOT EXISTS book_live_order_update
    AFTER UPDATE OF id, token_id, side, price, scale, listed, in_book, genesis_block, covenant_id, quote_id, tif, active_from, expiry_daa,
    deadline ON orders BEGIN
    DELETE FROM book_live WHERE order_id = OLD.id;
    DELETE FROM pair_live WHERE order_id = OLD.id;
    INSERT INTO book_live (order_id, token_id, side, key, genesis_block, covenant_id)
        SELECT NEW.id, NEW.token_id, NEW.side, CASE NEW.side WHEN 2 THEN -1.0 ELSE 1.0 END * NEW.price / MAX(COALESCE(NEW.scale, 1), 1),
               NEW.genesis_block, NEW.covenant_id
        FROM order_state s WHERE s.order_id = NEW.id AND s.status IN ('open','partial') AND NEW.listed = 1 AND NEW.in_book = 1
            AND NEW.price IS NOT NULL AND NEW.token_id IS NOT NULL;
    INSERT INTO pair_live (order_id, token_id, quote_id, genesis_block, covenant_id)
        SELECT NEW.id, NEW.token_id, NEW.quote_id, NEW.genesis_block, NEW.covenant_id
        FROM order_state s WHERE s.order_id = NEW.id AND s.status IN ('open','partial') AND NEW.listed = 1 AND NEW.quote_id IS NOT NULL
            AND NEW.token_id IS NOT NULL;
END;
CREATE TRIGGER IF NOT EXISTS book_live_order_delete AFTER DELETE ON orders BEGIN
    DELETE FROM book_live WHERE order_id = OLD.id;
    DELETE FROM pair_live WHERE order_id = OLD.id;
END;
-- What else decides whether a live order can be filled: its custody and the possibly-frozen flag. A change sends its rows back to
-- the writer (`ok` NULL).
CREATE TRIGGER IF NOT EXISTS book_live_custody_insert AFTER INSERT ON token_utxos WHEN NEW.role IN ('custody','bought') BEGIN
    UPDATE book_live SET ok = NULL, open = 1 WHERE order_id = NEW.order_id;
    UPDATE pair_live SET ok = NULL, open = 1 WHERE order_id = NEW.order_id;
END;
CREATE TRIGGER IF NOT EXISTS book_live_custody_update AFTER UPDATE OF spent_block, amount, role, order_id ON token_utxos WHEN OLD.role IN ('custody','bought') OR NEW.role IN ('custody','bought') BEGIN
    UPDATE book_live SET ok = NULL, open = 1 WHERE order_id = NEW.order_id;
    UPDATE pair_live SET ok = NULL, open = 1 WHERE order_id = NEW.order_id;
END;
CREATE TRIGGER IF NOT EXISTS book_live_custody_delete AFTER DELETE ON token_utxos WHEN OLD.role IN ('custody','bought') BEGIN
    UPDATE book_live SET ok = NULL, open = 1 WHERE order_id = OLD.order_id;
    UPDATE pair_live SET ok = NULL, open = 1 WHERE order_id = OLD.order_id;
END;
CREATE TRIGGER IF NOT EXISTS book_live_flag_insert AFTER INSERT ON order_flags BEGIN
    UPDATE book_live SET ok = NULL, open = 1 WHERE order_id = (SELECT id FROM orders WHERE covenant_id = NEW.covenant_id);
    UPDATE pair_live SET ok = NULL, open = 1 WHERE order_id = (SELECT id FROM orders WHERE covenant_id = NEW.covenant_id);
END;
-- A flag moved to the order's next UTXO is an upsert (`flags::set`), which fires no insert or delete trigger.
CREATE TRIGGER IF NOT EXISTS book_live_flag_update AFTER UPDATE ON order_flags BEGIN
    UPDATE book_live SET ok = NULL, open = 1 WHERE order_id IN (SELECT id FROM orders WHERE covenant_id IN (OLD.covenant_id, NEW.covenant_id));
    UPDATE pair_live SET ok = NULL, open = 1 WHERE order_id IN (SELECT id FROM orders WHERE covenant_id IN (OLD.covenant_id, NEW.covenant_id));
END;
CREATE TRIGGER IF NOT EXISTS book_live_flag_delete AFTER DELETE ON order_flags BEGIN
    UPDATE book_live SET ok = NULL, open = 1 WHERE order_id = (SELECT id FROM orders WHERE covenant_id = OLD.covenant_id);
    UPDATE pair_live SET ok = NULL, open = 1 WHERE order_id = (SELECT id FROM orders WHERE covenant_id = OLD.covenant_id);
END;

-- Previous transactions (`prev_txs.rs`): the transaction that created an output the store tracks (an order UTXO, a custody,
-- bought-custody or stray of an order, a token holding), in the fields its version 1 id commits to with its whole payload, in the
-- record-log encoding (`kcc23::encode_tx`). A client recomputes the id from them and reads the output (`kob_protocol::prev_tx`), so
-- the store can withhold a transaction but never misstate one. Written when the creating transaction is applied and its id
-- recomputes, stamped with that block (reverted with it); deleted once no output it created is unspent and every spend of them is
-- final (`prev_txs::prune`). A lean store keeps none. Created in place; a store that had no table keeps the transactions of the
-- outputs created from then on (`meta.prev_txs_since_daa`).
CREATE TABLE IF NOT EXISTS prev_txs (
    txid          BLOB PRIMARY KEY,
    tx            BLOB NOT NULL,
    created_block INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS prev_txs_created ON prev_txs (created_block);
-- `prev_txs` and `prev_tx_bytes` (`GET /v1/health` counters): the transactions kept and the bytes of their encoding. Counted
-- once for a store without them (`db::backfill_prev_tx_counters`).
CREATE TRIGGER IF NOT EXISTS counters_prev_txs_insert AFTER INSERT ON prev_txs BEGIN
    INSERT INTO counters (name, n) VALUES ('prev_txs', 1) ON CONFLICT (name) DO UPDATE SET n = n + 1;
    INSERT INTO counters (name, n) VALUES ('prev_tx_bytes', length(NEW.tx)) ON CONFLICT (name) DO UPDATE SET n = n + excluded.n;
END;
CREATE TRIGGER IF NOT EXISTS counters_prev_txs_delete AFTER DELETE ON prev_txs BEGIN
    UPDATE counters SET n = n - 1 WHERE name = 'prev_txs';
    UPDATE counters SET n = n - length(OLD.tx) WHERE name = 'prev_tx_bytes';
END;
