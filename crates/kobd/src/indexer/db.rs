//! SQLite access for the indexer: opening the database, the single writer and the API's read pool.
//!
//! The store is SQLite in WAL mode, not RocksDB or a hand-rolled file. The indexer needs one atomic
//! commit of the cursor, the order delta, the undo stamps and the raw-log position. It needs ad-hoc
//! queries for the read API (books by token and price, orders by maker, recent fills). It also
//! needs operational transparency: an operator can open the file with the `sqlite3` shell, back it
//! up online with `VACUUM INTO` and diff two instances. SQLite is one small C dependency, its
//! readers never block the writer in WAL mode, and the data volume (KOB orders only, not the
//! chain) is small.

use super::packed::{sql_genesis, sql_order_ids, sql_order_ids_more};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

/// The schema version of the store layout.
///
/// A build reads only a store of its own schema. A store of an older schema is refused until
/// `kobd db migrate` has rebuilt it ([`refuse_old_layout`]). A store written before protocol v3
/// (schema 4 or older) cannot be migrated ([`refuse_pre_v3`]), and `kobd db replay` rebuilds it
/// from the record log. What each version changed is in the "Schema" paragraph of
/// docs/ops/indexer.md.
pub const SCHEMA_VERSION: i64 = 14;
const SCHEMA_SQL: &str = include_str!("schema.sql");

/// Errors of the indexer's database layer.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("database schema version {found} is newer than this binary supports ({supported})")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("database belongs to network `{found}`, configured `{expected}`")]
    NetworkMismatch { found: String, expected: String },
    #[error(
        "database {0} was written by a build before protocol v3 (schema 4 or older: its orders are of templates this build does not \
         pin and its quantities are not base units) and cannot be migrated: move it aside (or delete it) and run `kobd db replay`, \
         which rebuilds it from the record log"
    )]
    PreV3(String),
    #[error(
        "database {0} is of schema {1}: this build reads schema {SCHEMA_VERSION} only. Stop every writer of the data directory and run `kobd db migrate` on it (offline; it builds the new store beside the old one and keeps the old file as `index.sqlite3.before-migrate`)"
    )]
    OldLayout(String, i64),
    #[error("{0}")]
    Invalid(String),
    /// An API client's read waited [`CLIENT_WAIT`] for one of its own lane permits, which its other reads hold. The API
    /// answers `503 overloaded` to that client (finding R4C2-1).
    #[error("too many reads of this client in flight")]
    Overloaded,
    /// A public API read ran past its budget of work ([`READ_BUDGET_STEPS`], [`READ_BUDGET_WALL`]) and was stopped. The API
    /// answers `503 read_budget` to that request only.
    #[error("the read ran past its budget of work")]
    ReadBudget,
}

/// Result of a database operation.
pub type DbResult<T> = Result<T, DbError>;

/// Names what a failed write says about the storage, or `None` when the disk is not at fault.
///
/// The cases are a full disk, an I/O error, a corrupt or foreign database file and a read-only
/// file. Anything else, such as a bug or a constraint, gives `None`.
pub fn storage_problem(e: &super::ingest::IngestError) -> Option<&'static str> {
    use rusqlite::ErrorCode;
    let super::ingest::IngestError::Db(db) = e else { return None };
    match db {
        DbError::Io(_) => Some("an I/O error on the data directory: check the disk"),
        DbError::Sqlite(rusqlite::Error::SqliteFailure(f, _)) => match f.code {
            ErrorCode::DiskFull => Some(
                "the disk of the data directory is full: free space (the indexer goes on by itself once it can write; kob_data_dir_free_bytes shows the space)",
            ),
            ErrorCode::SystemIoFailure => Some("an I/O error writing the database: check the disk"),
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => Some(
                "the database file is corrupt: stop the executor and move the data directory's index.sqlite3 aside; a lean store (the Executor's) is rebuilt by its fast start, a full one by `kobd db replay` from the record log",
            ),
            ErrorCode::ReadOnly | ErrorCode::CannotOpen | ErrorCode::PermissionDenied => {
                Some("the database cannot be written (a read-only or inaccessible file or directory): check its permissions")
            }
            _ => None,
        },
        _ => None,
    }
}

fn pragmas(conn: &Connection, writer: bool) -> rusqlite::Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    if writer {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // FULL: a committed batch survives power loss, which the raw-log ordering relies on.
        conn.pragma_update(None, "synchronous", "FULL")?;
        // The write path re-reads the rows of the orders it touches: 64 MiB of page cache (the
        // default is 2 MiB).
        conn.pragma_update(None, "cache_size", -65_536)?;
        // The WAL file keeps its largest size, because a checkpoint resets it only while no read
        // holds an older snapshot. Once a reset happens, the file is cut back to this limit
        // (docs/ops/indexer.md, B 5.5).
        conn.pragma_update(None, "journal_size_limit", 64 * 1024 * 1024)?;
    }
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    // `kob_pack`, `kob_ustate`, `kob_hpack` and `kob_hstate`: how queries read and write the packed
    // state spans.
    super::packed::register(conn)?;
    // The row counters' triggers count an INSERT OR REPLACE of `order_state` once (schema.sql,
    // `counters`), so a REPLACE must not fire the delete trigger as well.
    conn.pragma_update(None, "recursive_triggers", "OFF")?;
    // Every statement of the write path and the reads is prepared once and kept: about 60 distinct
    // ones per KOB transaction cycle. The default capacity of 16 evicts them in turn, so nearly
    // every execution re-prepares its statement. Parsing and planning cost more than the statement
    // itself, about 40 % of the per-transaction time on a KOB-heavy chain (docs/ops/indexer.md,
    // "Processing capacity").
    conn.set_prepared_statement_cache_capacity(256);
    Ok(())
}

/// Opens the writer connection, creating the file if needed, and applies the schema.
pub fn open_writer(path: &Path, network: &str) -> DbResult<Connection> {
    open_writer_with(path, network, false)
}

/// Like [`open_writer`], and with `lean` the store gives freed pages back to the file.
///
/// A lean store uses `auto_vacuum = INCREMENTAL` ([`super::lean`]). It is set before the schema on
/// a new store, and an older store is rewritten once.
pub fn open_writer_with(path: &Path, network: &str, lean: bool) -> DbResult<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)?;
    pragmas(&conn, true)?;
    if lean {
        // A lean store is small (500 MB at most by default) and its host often is too: 16 MiB.
        conn.pragma_update(None, "cache_size", -16_384)?;
    }
    // Before anything is created or altered, an older database is refused as it is.
    refuse_pre_v3(&conn, path)?;
    refuse_old_layout(&conn, path)?;
    refuse_newer_or_foreign(&conn, network)?;
    if lean {
        // A lean store keeps its WAL smaller still: 8 MiB instead of the default 64 MiB.
        conn.pragma_update(None, "journal_size_limit", 8 * 1024 * 1024)?;
        if super::lean::ensure_incremental(&conn)? {
            // The rewrite went through the WAL, so cut it back.
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
            tracing::info!(file = %path.display(), "lean storage: the store was rewritten once so that it can give freed pages back");
        }
    }
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch(crate::logo_reports::SCHEMA)?;
    conn.execute_batch(crate::logo_votes::SCHEMA)?;
    if lean {
        // The indexes only the pruning reads (a few seconds once, on a store of a million orders).
        super::lean::ensure_indexes(&conn)?;
    }
    migrate(&conn)?;
    init_meta(&conn, network)?;
    super::candles::configure(&conn, lean)?;
    Ok(conn)
}

/// Refuses a store of an older schema than this build's, untouched.
///
/// The tables have an earlier layout, so opening the store with this build would build the new
/// indexes on columns that are not there. The error names the way out (`kobd db migrate`). The
/// check runs before the schema is applied.
pub fn refuse_old_layout(conn: &Connection, path: &Path) -> DbResult<()> {
    let has_meta: bool = conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'")?.exists([])?;
    if !has_meta {
        return Ok(());
    }
    if let Some(v) = meta_get(conn, "schema_version")?.and_then(|v| v.parse::<i64>().ok()) {
        if v < SCHEMA_VERSION {
            return Err(DbError::OldLayout(path.display().to_string(), v));
        }
    }
    Ok(())
}

/// Refuses a store of a newer schema than this build's, or of another network, untouched.
///
/// The check runs before the schema, the migrations and the lean rewrite, so an older build never
/// creates its tables and indexes in a newer store or rewrites its rows, and no build writes into a
/// store of another network. [`init_meta`] checks the same after a fresh store is created.
fn refuse_newer_or_foreign(conn: &Connection, network: &str) -> DbResult<()> {
    let has_meta: bool = conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'")?.exists([])?;
    if !has_meta {
        return Ok(());
    }
    let Some(v) = meta_get(conn, "schema_version")? else { return Ok(()) };
    let found: i64 = v.parse().unwrap_or(0);
    if found > SCHEMA_VERSION {
        return Err(DbError::SchemaTooNew { found, supported: SCHEMA_VERSION });
    }
    let net = meta_get(conn, "network")?.unwrap_or_default();
    if net != network {
        return Err(DbError::NetworkMismatch { found: net, expected: network.to_string() });
    }
    Ok(())
}

/// Refuses a database written before protocol v3 (schema 4 or older), untouched.
///
/// Such a database has the column `orders.lot_units` of the older templates' layouts. It cannot be
/// migrated: every order in it is of a template this build does not pin (never listed), and every
/// stored quantity counts in the old layouts. The record log rebuilds the database. `kobd db
/// replay` drops the reveals of templates this build does not pin and skips the frames it cannot
/// decode. The check runs before the schema is applied, so the refused file is left exactly as it
/// was.
pub fn refuse_pre_v3(conn: &Connection, path: &Path) -> DbResult<()> {
    let old: bool = conn.prepare("SELECT 1 FROM pragma_table_info('orders') WHERE name = 'lot_units'")?.exists([])?;
    if old {
        return Err(DbError::PreV3(path.display().to_string()));
    }
    Ok(())
}

/// Brings a store of this build up to date at every open.
///
/// It counts the row counters and the program counts once, and the triggers keep them from then
/// on. It then runs the idempotent backfills below. They repair rows an earlier build wrote and do
/// nothing on rows this build wrote. `kobd db migrate` carries such rows over, and the first open
/// of the new store repairs them. A store of an older schema is refused before this runs
/// ([`refuse_old_layout`]). The layout of the tables is what `schema.sql` says.
fn migrate(conn: &Connection) -> DbResult<()> {
    ensure_live_columns(conn)?;
    if ensure_priced_fills(conn)? > 0 {
        tracing::info!("marked the fills that make prices once (kept by triggers from now on)");
    }
    if backfill_counters(conn)? {
        tracing::info!("counted the orders, statuses, fills and rejects once for the health counters (kept by triggers from now on)");
    }
    ensure_kas_locked(conn)?;
    ensure_actor_counts(conn)?;
    ensure_token_presence(conn)?;
    if backfill_candidate_bytes(conn)? {
        tracing::info!("counted the bytes of the KCC-23 candidate preparations once (kept by triggers from now on)");
    }
    if backfill_prev_tx_counters(conn)? {
        tracing::info!("counted the kept previous transactions once (kept by triggers from now on)");
    }
    if super::prev_txs::ensure(conn)? {
        tracing::info!("the store keeps the transactions that create its tracked outputs from now on");
    }
    let (programs, holdings) = backfill_holding_programs(conn)?;
    if holdings > 0 {
        tracing::info!(programs, holdings, "counted the programs of the token holdings once (kept by triggers from now on)");
    }
    let (exits, events) = backfill_exit_extensions(conn)?;
    if exits > 0 || events > 0 {
        tracing::info!(exits, events, "backfilled the extension commitment of if-done exits booked by an earlier build");
    }
    let stops = backfill_stop_entry_books(conn)?;
    if stops > 0 {
        tracing::info!(stops, "took the unarmed stop entries an earlier build listed as resting liquidity out of the books");
    }
    // KCC-23 proofs that an earlier build stored once per covenant id are shared per transaction,
    // in short transactions of 200 rows.
    let mut compacted = 0;
    loop {
        let n = super::kcc23::compact_legacy(conn, 200)?;
        compacted += n;
        if n == 0 {
            break;
        }
    }
    if compacted > 0 {
        tracing::info!(compacted, "KCC-23 declarations: the proofs are stored once per transaction instead of once per covenant id");
    }
    if let Some(n) = super::kcc23::backfill_locks(conn)? {
        if n > 0 {
            tracing::info!(
                locks = n,
                "KCC-23 declarations: indexed the creator locks by key once (kept with each declaration from now on)"
            );
        }
    }
    if backfill_activity(conn)? {
        tracing::info!("counted the activity totals once (kept by triggers from now on)");
    }
    if let Some(n) = backfill_auto_live(conn)? {
        tracing::info!(locks = n, "indexed the automatic creator locks still holding once (kept by triggers from now on)");
    }
    if let Some(n) = backfill_book_live(conn)? {
        tracing::info!(orders = n, "indexed the live KAS books once (kept by triggers from now on)");
    }
    // The windows of rows an older build wrote (or the fill above), and of every row when the rules
    // behind them changed, are set before anything reads. The listing minimum is the one the
    // store last ran with; the writer's first commit applies its own.
    if let Some(n) = super::pair_volume::backfill(conn)? {
        tracing::info!(minutes = n, "built the pair volume of the existing pair fills once (kept by triggers from now on)");
    }
    // One transaction: outside one, every row's update is a commit and a disk sync.
    let daa = super::book::cursor_daa(conn)?.min(i64::MAX as u64) as i64;
    let tx = conn.unchecked_transaction()?;
    let recreated = refresh_schema_objects(&tx)?;
    if !recreated.is_empty() {
        tracing::info!(objects = ?recreated, "recreated the triggers and indexes an earlier build stored with another body");
    }
    let dust = book_dust_sompi(&tx)?;
    if ensure_book_rules(&tx, dust)? {
        tracing::info!("the live books are decided again: the rules behind them changed with this build");
    }
    // Fills an earlier build wrote or pruned since (its triggers marked them) before anything reads.
    super::pair_volume::refresh(&tx)?;
    let set = maintain_live_books(&tx, daa, unix_now())?;
    tx.commit()?;
    if set > 0 {
        tracing::info!(rows = set, "set the fillable windows of the live books");
    }
    let unknown_txs = backfill_executor_txs(conn)?;
    if unknown_txs > 0 {
        tracing::info!(
            unknown_txs,
            "counted the executors' transactions indexed before their income was recorded (income and network fee unknown)"
        );
    }
    backfill_all_time(conn)?;
    backfill_genesis_values(conn)?;
    let unknown = backfill_unknown_pair_extensions(conn)?;
    if unknown > 0 {
        tracing::info!(unknown, "token events: an unknown pair-token commitment an earlier build recorded as zero is now none");
    }
    Ok(())
}

/// Counts the row counters (`counters`, schema.sql) once, for a database that has not had them.
///
/// The counting is one transaction, after which the triggers keep the counters. It does nothing
/// (returns false) once done (`meta.counters`). A fresh database counts its empty tables.
pub fn backfill_counters(conn: &Connection) -> DbResult<bool> {
    if meta_get(conn, "counters")?.is_some() {
        return Ok(false);
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "DELETE FROM counters; \
         INSERT INTO counters (name, n) SELECT 'orders', COUNT(*) FROM orders; \
         INSERT INTO counters (name, n) SELECT 'orders_listed', COUNT(*) FROM orders WHERE listed = 1; \
         INSERT INTO counters (name, n) SELECT 'rejects', COUNT(*) FROM rejects; \
         INSERT INTO counters (name, n) SELECT 'fills', COUNT(*) FROM order_events WHERE kind = 'fill'; \
         INSERT INTO counters (name, n) SELECT 'status:' || status, COUNT(*) FROM order_state GROUP BY status; \
         INSERT INTO counters (name, n) SELECT 'kcc23_candidate_bytes', COALESCE(SUM(length(tx) + 64), 0) FROM kcc23_candidates;",
    )?;
    meta_set(&tx, "counters", "1")?;
    tx.commit()?;
    Ok(true)
}

/// Fills `book_live` and `pair_live` (schema.sql, finding R4C2-2) once, for a store whose rows were written
/// without their triggers.
///
/// It is one pass over the live orders (`order_state_status`), at the first open of this build. It
/// does nothing (`None`) once done (`meta.book_live`); the triggers keep them from then on.
pub fn backfill_book_live(conn: &Connection) -> DbResult<Option<usize>> {
    if meta_get(conn, "book_live")?.is_some() {
        return Ok(None);
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch("DELETE FROM book_live; DELETE FROM pair_live;")?;
    let pairs = tx.execute(
        "INSERT INTO pair_live (order_id, token_id, quote_id, genesis_block, covenant_id) \
         SELECT o.id, o.token_id, o.quote_id, o.genesis_block, o.covenant_id \
         FROM order_state s CROSS JOIN orders o ON o.id = s.order_id \
         WHERE s.status IN ('open','partial') AND o.listed = 1 AND o.quote_id IS NOT NULL AND o.token_id IS NOT NULL",
        [],
    )?;
    let n = pairs
        + tx.execute(
            "INSERT INTO book_live (order_id, token_id, side, key, genesis_block, covenant_id) \
         SELECT o.id, o.token_id, o.side, CASE o.side WHEN 2 THEN -1.0 ELSE 1.0 END * o.price / MAX(COALESCE(o.scale, 1), 1), \
                o.genesis_block, o.covenant_id \
         FROM order_state s CROSS JOIN orders o ON o.id = s.order_id \
         WHERE s.status IN ('open','partial') AND o.listed = 1 AND o.in_book = 1 AND o.price IS NOT NULL AND o.token_id IS NOT NULL",
            [],
        )?;
    meta_set(&tx, "book_live", "1")?;
    tx.commit()?;
    Ok(Some(n))
}

/// Fills `kcc23_auto_live` (schema.sql) once: the automatic locks whose locked output is an
/// unspent holding. It does nothing (`None`) once done (`meta.kcc23_auto_live`).
pub fn backfill_auto_live(conn: &Connection) -> DbResult<Option<usize>> {
    if meta_get(conn, "kcc23_auto_live")?.is_some() {
        return Ok(None);
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM kcc23_auto_live", [])?;
    let n = tx.execute(
        "INSERT OR IGNORE INTO kcc23_auto_live (until, covenant_id) SELECT a.until, a.covenant_id FROM kcc23_auto_locks a \
         WHERE EXISTS (SELECT 1 FROM token_holdings h WHERE h.idx = a.idx AND h.spent_block IS NULL \
                       AND h.tx_id = (SELECT id FROM txs WHERE substr(h, 1, 8) = substr(a.genesis_txid, 1, 8) AND h = a.genesis_txid))",
        [],
    )?;
    meta_set(&tx, "kcc23_auto_live", "1")?;
    tx.commit()?;
    Ok(Some(n))
}

fn unix_now() -> Option<i64> {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs().min(i64::MAX as u64) as i64)
}

/// The `open` of a row whose window the writer set, at DAA `?1` and the wall clock `?2` (unix
/// seconds, `i64::MIN`: none): 4 past its deadline, 0 not yet open, 2 closed, else 1.
const OPEN_AT: &str = "CASE WHEN ok = 0 THEN 3 WHEN deadline IS NOT NULL AND deadline <= ?2 THEN 4 WHEN open_from > ?1 THEN 0 \
                       WHEN closed_from <= ?1 THEN 2 ELSE 1 END";

/// Keeps the fillable windows of `book_live` and `pair_live` (schema.sql, finding R4C2-2) at DAA `daa`
/// and the wall clock `unix`. The writer runs it in every commit (`ingest::commit_batch`).
///
/// - A row the triggers wrote or sent back (`ok` NULL: a new state, custody or flag) gets its
///   window from the order's state ([`super::reads::book_window`], [`super::pairs::pair_window_of`]).
/// - A row whose window opened or closed at `daa` (or opened again after a revert) moves, through
///   the `(open, open_from)`, `(open, closed_from)` and `(open, deadline)` indexes: the work is the
///   rows that change, never the rows that wait.
///
/// The reads take only rows with `open` 1 (a row the writer has not set yet counts as 1 and is
/// decided row by row). Returns the rows set.
pub fn maintain_live_books(conn: &Connection, daa: i64, unix: Option<i64>) -> DbResult<usize> {
    let unix = unix.unwrap_or(i64::MIN);
    let dust = book_dust_sompi(conn)?;
    let mut set = 0;
    for table in ["book_live", "pair_live"] {
        let ids: Vec<i64> = conn
            .prepare_cached(&format!("SELECT order_id FROM {table} INDEXED BY {table}_unset WHERE ok IS NULL"))?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in ids {
            // A row whose decision panics is not open, is counted, and the commit goes on.
            let decided = crate::indexer::processor::guarded(|| {
                if table == "book_live" {
                    super::reads::book_window(conn, id, dust / 2, daa)
                } else {
                    super::pairs::pair_window_of(conn, id, daa)
                }
            });
            let Some(w) = decided else {
                super::reads::UNDECIDED_ROWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(order_id = id, "live book: the decision of the row panicked, so it is not open");
                conn.prepare_cached(&format!("UPDATE {table} SET ok = 0, open = 3 WHERE order_id = ?1"))?.execute([id])?;
                set += 1;
                continue;
            };
            let w = w?;
            let Some(w) = w else {
                conn.prepare_cached(&format!("DELETE FROM {table} WHERE order_id = ?1"))?.execute([id])?;
                continue;
            };
            // What the reads take of the row without decoding its state.
            let extra = if table == "book_live" {
                ", auction = ?8, key = COALESCE(?9, key), levels = ?10, offer = ?11, take_min = ?12, pay_floor = ?13"
            } else {
                ", ask = ?8, entry = ?9, scale = ?10, amount = ?11, q_kind = ?12, quote = ?13, q_end = ?14, q_slope = ?15, q_step = ?16, q_origin = ?17"
            };
            let sql = format!(
                "UPDATE {table} SET ok = ?3, open_from = ?4, closed_from = ?5, deadline = ?6{extra}, open = \
                 CASE WHEN ?3 = 0 THEN 3 WHEN ?6 IS NOT NULL AND ?6 <= ?2 THEN 4 WHEN ?4 > ?1 THEN 0 WHEN ?5 <= ?1 THEN 2 ELSE 1 END \
                 WHERE order_id = ?7"
            );
            let mut st = conn.prepare_cached(&sql)?;
            if table == "book_live" {
                st.execute(rusqlite::params![
                    daa,
                    unix,
                    w.ok as i64,
                    w.open_from,
                    w.closed_from,
                    w.deadline,
                    id,
                    w.class(),
                    w.key,
                    w.levels,
                    w.offer,
                    w.take_min,
                    w.pay_floor
                ])?;
            } else {
                let p = w.pair;
                st.execute(rusqlite::params![
                    daa,
                    unix,
                    w.ok as i64,
                    w.open_from,
                    w.closed_from,
                    w.deadline,
                    id,
                    p.map(|p| p.ask),
                    p.map(|p| p.entry),
                    p.map(|p| p.scale),
                    p.map(|p| p.amount),
                    p.map(|p| p.kind),
                    p.map(|p| p.quote),
                    p.map(|p| p.end),
                    p.map(|p| p.slope),
                    p.map(|p| p.step),
                    p.map(|p| p.origin)
                ])?;
            }
            set += 1;
        }
        // The rows whose window opened or closed, and after a revert the other way: each through an
        // index range of the rows that change.
        for cand in [
            "open = 0 AND open_from <= ?1",
            "open = 1 AND closed_from <= ?1",
            "open = 1 AND deadline <= ?2",
            "open = 1 AND open_from > ?1",
            "open = 2 AND closed_from > ?1",
            // a host clock that jumped ahead and came back
            "open = 4 AND deadline > ?2",
        ] {
            conn.prepare_cached(&format!("UPDATE {table} SET open = {OPEN_AT} WHERE {cand}"))?
                .execute(rusqlite::params![daa, unix])?;
        }
    }
    Ok(set)
}

/// The version of the rules behind `book_live.ok` / `pair_live.ok` and the book class
/// (`reads::book_window`, `pairs::pair_window_of`). Bump it whenever they change: a store whose rows
/// an older rule set decided recomputes them all at its next open or commit ([`ensure_book_rules`]).
///
/// 2: what one fill can take (finding R5A-1) and the dust class (finding R5C2-1). 3: the columns the reads take
/// instead of decoding states (`book_live.levels`, the `pair_live` spec). 4: every kind by the matcher's own
/// candidate rules and KIP-9 (`book_live.offer`), an auction at its least favourable quote, dust below half the
/// listing minimum (findings R6C2a-1, R6C2a-2). 5: the least of both ends of the window (findings R7C2a-1, R7C2a-3), a curve ranked
/// and shown by its smallest valid fill (`book_live.take_min`, finding R7C2a-2). 6: a curve's `levels` count the sequence of its
/// successive smallest fills, its whole depth.
/// 7: a curve's smallest valid fill is the smallest its rules accept (the whole rest when KIP-9 leaves no partial fill:
/// finding R8C2a-1).
/// 8: KOB state is created only by native-lane transactions; an order spent on a user lane is closed (R9-K,
/// `docs/spec/indexer-lanes.md`). The rows are decided again so that no live row reflects a user-lane continuation.
/// 9: what one fill can take is bounded by KIP-9 over the WHOLE fill (the builder's own `output_storage_mass` of every
/// output it builds, with the operator's outputs), not by each output alone; a curve's later steps use its least partial
/// payout (`book_live.pay_floor`); a bid's ending fill follows the refund split (a remainder of 1 KAS or more goes back to
/// its maker and the delivery keeps only its carrier, finding R9C2a-1). A store decided under 8 gains the column and decides every
/// row again at its first open.
pub const BOOK_RULES_VERSION: u32 = 9;

/// The columns of `book_live` and `pair_live` that a store an earlier build of schema 14 created lacks
/// (`CREATE TABLE IF NOT EXISTS` keeps an existing table as it is). They are derived: added empty, they
/// are set by the reset [`BOOK_RULES_VERSION`] triggers.
fn ensure_live_columns(conn: &Connection) -> DbResult<()> {
    let want: [(&str, &[&str]); 2] = [
        ("book_live", &["levels", "offer", "take_min", "pay_floor"]),
        ("pair_live", &["ask", "entry", "scale", "amount", "q_kind", "quote", "q_end", "q_slope", "q_step", "q_origin"]),
    ];
    for (table, cols) in want {
        let have: Vec<String> = conn
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for c in cols {
            if !have.iter().any(|h| h == c) {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {c} INTEGER"))?;
            }
        }
    }
    Ok(())
}

/// The KAS locked in live order UTXOs, kept in `counters` (`kas_locked`) by triggers on `order_utxos`, so
/// `/v1/stats?since=` reads one row instead of summing every live UTXO. Recounted at every open from the live
/// UTXOs (one range of `order_utxos_spent`): no marker of "counted" is trusted, so a store an older build wrote to after
/// this one (whose triggers it lacked) is right again at the next open.
fn ensure_kas_locked(conn: &Connection) -> DbResult<()> {
    let live = |r: &str| format!("CASE WHEN {r}.spent_block IS NULL THEN COALESCE({r}.value, 0) ELSE 0 END");
    let add = |e: String| {
        format!("INSERT INTO counters (name, n) VALUES ('kas_locked', {e}) ON CONFLICT(name) DO UPDATE SET n = n + excluded.n;")
    };
    conn.execute_batch(&format!(
        "CREATE TRIGGER IF NOT EXISTS order_utxos_locked_ins AFTER INSERT ON order_utxos BEGIN {} END; \
         CREATE TRIGGER IF NOT EXISTS order_utxos_locked_upd AFTER UPDATE OF spent_block, value ON order_utxos BEGIN {} END; \
         CREATE TRIGGER IF NOT EXISTS order_utxos_locked_del AFTER DELETE ON order_utxos BEGIN {} END;",
        add(live("NEW")),
        add(format!("{} - {}", live("NEW"), live("OLD"))),
        add(format!("-{}", live("OLD")))
    ))?;
    conn.execute(
        "INSERT INTO counters (name, n) SELECT 'kas_locked', COALESCE(SUM(value), 0) FROM order_utxos WHERE spent_block IS NULL \
         ON CONFLICT(name) DO UPDATE SET n = excluded.n",
        [],
    )?;
    Ok(())
}

/// The actors of each kind of all time, kept in `counters` (`actors:1` makers, `actors:2` executors) by triggers on
/// `actors`, so the all-time `/v1/stats` reads two rows instead of counting the table. Recounted at every
/// open (no marker is trusted).
pub(crate) fn ensure_actor_counts(conn: &Connection) -> DbResult<()> {
    let bump = |kind: &str, d: &str| {
        format!("INSERT INTO counters (name, n) VALUES ('actors:' || {kind}, {d}) ON CONFLICT(name) DO UPDATE SET n = n + excluded.n;")
    };
    conn.execute_batch(&format!(
        "CREATE TRIGGER IF NOT EXISTS actors_count_ins AFTER INSERT ON actors BEGIN {} END; \
         CREATE TRIGGER IF NOT EXISTS actors_count_del AFTER DELETE ON actors BEGIN {} END; \
         CREATE TRIGGER IF NOT EXISTS actors_count_upd AFTER UPDATE OF kind ON actors WHEN OLD.kind IS NOT NEW.kind BEGIN {} {} END; \
         DELETE FROM counters WHERE name IN ('actors:1', 'actors:2'); \
         INSERT INTO counters (name, n) SELECT 'actors:' || k, (SELECT COUNT(*) FROM actors WHERE kind = k) FROM (SELECT 1 AS k UNION ALL SELECT 2);",
        bump("NEW.kind", "1"),
        bump("OLD.kind", "-1"),
        bump("OLD.kind", "-1"),
        bump("NEW.kind", "1"),
    ))?;
    Ok(())
}

/// The market presence of each token (`token_presence`): the sompi of its fillable fixed-price bids, the KAS anyone who
/// holds the token can take now (`book_live` rows of side 2, `ok` and `open` 1, class 0: not an auction, not dust;
/// one fill's buying power at its price). Kept by triggers on `book_live` in the transaction of every write, and
/// recounted at every open (no marker is trusted). The token list ranks the tokens the chain proves by it
/// (`reads::token_page`), so a place on its first page is held by KAS at risk of being taken, never by age or by the
/// number of placements (follow-up of finding R9C2b-2).
pub(crate) fn ensure_token_presence(conn: &Connection) -> DbResult<()> {
    let value = |r: &str| {
        format!(
            "(CASE WHEN {r}.side = 2 AND {r}.ok = 1 AND {r}.open = 1 AND {r}.auction = 0 AND {r}.offer > 0 AND {r}.key < 0 \
             THEN CAST(MIN({r}.offer * -{r}.key, 4.0e18) AS INTEGER) ELSE 0 END)"
        )
    };
    let add = |token: &str, d: String| {
        format!(
            "INSERT INTO token_presence (token_id, value) SELECT {token}, {d} WHERE {d} != 0 \
             ON CONFLICT(token_id) DO UPDATE SET value = value + excluded.value; \
             DELETE FROM token_presence WHERE token_id = {token} AND value <= 0;"
        )
    };
    // the triggers are created once (their bodies are this build's), so an open with nothing to change writes nothing
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS token_presence (token_id INTEGER PRIMARY KEY, value INTEGER NOT NULL); \
         CREATE INDEX IF NOT EXISTS token_presence_rank ON token_presence (value DESC, token_id); \
         CREATE TRIGGER IF NOT EXISTS book_live_presence_ins AFTER INSERT ON book_live BEGIN {} END; \
         CREATE TRIGGER IF NOT EXISTS book_live_presence_upd AFTER UPDATE ON book_live BEGIN {} {} END; \
         CREATE TRIGGER IF NOT EXISTS book_live_presence_del AFTER DELETE ON book_live BEGIN {} END;",
        add("NEW.token_id", value("NEW")),
        add("OLD.token_id", format!("-{}", value("OLD"))),
        add("NEW.token_id", value("NEW")),
        add("OLD.token_id", format!("-{}", value("OLD"))),
    ))?;
    // recounted from the rows, written only where a row differs (the lean rewrite's check of free pages)
    conn.execute_batch(&format!(
        "DELETE FROM token_presence WHERE token_id NOT IN (SELECT token_id FROM book_live GROUP BY token_id HAVING SUM({v}) > 0); \
         INSERT INTO token_presence (token_id, value) SELECT token_id, SUM({v}) FROM book_live WHERE true GROUP BY token_id \
         HAVING SUM({v}) > 0 ON CONFLICT(token_id) DO UPDATE SET value = excluded.value WHERE value != excluded.value;",
        v = value("book_live")
    ))?;
    Ok(())
}

/// Whether a fill (the row `e`, written `NEW` in a trigger and `order_events` in an update: a trigger takes no alias)
/// makes a price: a positive amount at a price on a side, not a take its own maker's key paid for. Never NULL (a NULL
/// side is 0, not "unknown", so the row leaves `order_events_unpriced`).
const PRICED_EXPR: &str =
    "COALESCE((e.amount IS NOT NULL AND e.amount > 0 AND e.price IS NOT NULL AND e.side IN (1, 2) AND NOT EXISTS \
    (SELECT 1 FROM scripts sc JOIN orders o ON o.id = e.order_id WHERE sc.id = e.executor_id AND length(sc.spk) = 36 \
     AND substr(sc.spk, 1, 3) = x'000020' AND substr(sc.spk, 36, 1) = x'ac' \
     AND substr(sc.spk, 4, 32) = (SELECT mk.h FROM ids mk WHERE mk.id = o.maker_id))), 0)";

/// The stored "priced" flag of every fill (finding R7C2b-1): the column (an earlier store gains it), the triggers that set it at
/// every write of a fill, its two partial indexes, and once the flag of the fills an earlier build wrote. Returns the
/// fills it marked now.
pub(crate) fn ensure_priced_fills(conn: &Connection) -> DbResult<usize> {
    let have: bool = conn.prepare("SELECT 1 FROM pragma_table_info('order_events') WHERE name = 'priced'")?.exists([])?;
    if !have {
        conn.execute_batch("ALTER TABLE order_events ADD COLUMN priced INTEGER")?;
    }
    let set = format!("UPDATE order_events SET priced = {} WHERE id = NEW.id;", PRICED_EXPR.replace("e.", "NEW."));
    // The triggers are this build's whatever an earlier build created under the same names (`IF NOT EXISTS` keeps an
    // older body): they are recreated at every open. `order_events_priced_tx` serves the cross check of
    // `market::NEWEST_PRICED`: one seek of a transaction's priced fills, not every fill of a block time.
    conn.execute_batch("DROP TRIGGER IF EXISTS order_events_priced_ins; DROP TRIGGER IF EXISTS order_events_priced_upd;")?;
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS order_events_priced ON order_events (token_id, id) WHERE kind = 'fill' AND priced = 1; \
         CREATE INDEX IF NOT EXISTS order_events_priced_ts ON order_events (token_id, ts) WHERE kind = 'fill' AND priced = 1; \
         CREATE INDEX IF NOT EXISTS order_events_priced_tx ON order_events (token_id, txid) WHERE kind = 'fill' AND priced = 1; \
         CREATE INDEX IF NOT EXISTS order_events_unpriced ON order_events (id) WHERE kind = 'fill' AND priced IS NULL; \
         CREATE TRIGGER IF NOT EXISTS order_events_priced_ins AFTER INSERT ON order_events WHEN NEW.kind = 'fill' BEGIN {} END; \
         CREATE TRIGGER IF NOT EXISTS order_events_priced_upd AFTER UPDATE OF executor_id, amount, price, side, order_id ON order_events \
         WHEN NEW.kind = 'fill' BEGIN {} END;",
        set,
        set
    ))?;
    // Every fill without its flag gets it, at every open, whatever wrote the row (a migration or a compaction copies the
    // rows without it, an import, a store whose meta came from elsewhere): no marker of "done" is trusted, only the rows are.
    // With none left it is one probe of `order_events_unpriced`.
    let n = conn.execute(
        &format!(
            "UPDATE order_events SET priced = {} WHERE id IN (SELECT id FROM order_events INDEXED BY order_events_unpriced WHERE kind = 'fill' AND priced IS NULL)",
            PRICED_EXPR.replace("e.", "order_events.")
        ),
        [],
    )?;
    Ok(n)
}

/// Drops and recreates every trigger and index of this build's schema whose stored SQL differs from
/// this build's (`CREATE ... IF NOT EXISTS` keeps an older body as it is): an older trigger body would
/// go on firing, an older index would serve another column list. The build's SQL is that of the
/// schema applied to an empty store in memory, so the texts compare as SQLite stores them. Objects only
/// an older build had are left (none of them is in a path this build reads). Returns their names.
pub fn refresh_schema_objects(conn: &Connection) -> DbResult<Vec<String>> {
    let mem = Connection::open_in_memory()?;
    super::packed::register(&mem)?;
    mem.execute_batch(SCHEMA_SQL)?;
    mem.execute_batch(crate::logo_reports::SCHEMA)?;
    mem.execute_batch(crate::logo_votes::SCHEMA)?;
    let want: Vec<(String, String, String)> = mem
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE type IN ('trigger', 'index') AND sql IS NOT NULL ORDER BY type DESC, name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut done = vec![];
    for (kind, name, sql) in want {
        let stored: Option<String> =
            conn.query_row("SELECT sql FROM sqlite_master WHERE type = ?1 AND name = ?2", [&kind, &name], |r| r.get(0)).optional()?;
        if stored.is_some_and(|s| s != sql) {
            conn.execute_batch(&format!("DROP {kind} {name}; {sql};"))?;
            done.push(name);
        }
    }
    Ok(done)
}

/// The listing minimum the book class was decided with (`meta.book_dust_sompi`), else the default.
pub fn book_dust_sompi(conn: &Connection) -> DbResult<i64> {
    Ok(meta_get(conn, "book_dust_sompi")?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(crate::tokens::ListingRules::default().min_order_value_sompi))
}

/// Sends every row of `book_live` and `pair_live` back to the writer (`ok` NULL) when the rules that
/// decided them differ from this build's: [`BOOK_RULES_VERSION`], the pinned templates and the
/// listing minimum `dust_sompi` (`meta.book_live_rules`). The writer runs it in its transaction
/// before [`maintain_live_books`], which then decides them again; when nothing changed it reads one
/// meta row. Returns whether the rows were reset.
pub fn ensure_book_rules(conn: &Connection, dust_sompi: i64) -> DbResult<bool> {
    let dust = dust_sompi.max(0);
    let pinned = blake3::hash(super::reads::pinned_template().as_bytes()).to_hex();
    let want = format!("{BOOK_RULES_VERSION}/{}/{dust}", &pinned[..16]);
    if meta_get(conn, "book_live_rules")?.as_deref() == Some(want.as_str()) {
        return Ok(false);
    }
    conn.execute_batch("UPDATE book_live SET ok = NULL, open = 1; UPDATE pair_live SET ok = NULL, open = 1;")?;
    meta_set(conn, "book_dust_sompi", &dust.to_string())?;
    meta_set(conn, "book_live_rules", &want)?;
    Ok(true)
}

/// Counts the bytes the KCC-23 candidates hold (`counters.kcc23_candidate_bytes`, schema.sql) once, for
/// a store whose row counters an earlier build counted.
///
/// The triggers keep it from then on, and [`super::kcc23::prune`] reads it. It does nothing (returns
/// false) when the row is there.
pub fn backfill_candidate_bytes(conn: &Connection) -> DbResult<bool> {
    let n = conn.execute(
        "INSERT INTO counters (name, n) SELECT 'kcc23_candidate_bytes', \
           (SELECT COALESCE(SUM(length(tx) + 64), 0) FROM kcc23_candidates) \
         WHERE NOT EXISTS (SELECT 1 FROM counters WHERE name = 'kcc23_candidate_bytes')",
        [],
    )?;
    Ok(n > 0)
}

/// Counts the previous transactions the store keeps and their bytes (`counters.prev_txs`,
/// `counters.prev_tx_bytes`, schema.sql) once, for a store whose row counters an earlier build counted.
///
/// The triggers keep them from then on. It does nothing (returns false) when the rows are there.
pub fn backfill_prev_tx_counters(conn: &Connection) -> DbResult<bool> {
    let n = conn.execute(
        "INSERT INTO counters (name, n) SELECT 'prev_txs', (SELECT COUNT(*) FROM prev_txs) \
         WHERE NOT EXISTS (SELECT 1 FROM counters WHERE name = 'prev_txs')",
        [],
    )? + conn.execute(
        "INSERT INTO counters (name, n) SELECT 'prev_tx_bytes', (SELECT COALESCE(SUM(length(tx)), 0) FROM prev_txs) \
         WHERE NOT EXISTS (SELECT 1 FROM counters WHERE name = 'prev_tx_bytes')",
        [],
    )?;
    Ok(n > 0)
}

/// Counts the activity totals (`activity`, `actors`, schema.sql) once, for a database without them.
///
/// They are counted from the events and orders in one transaction, after which the triggers keep
/// them. It does nothing (returns false) once done (`meta.activity`). A fresh database counts its
/// empty tables. The minute buckets are counted from the events in one pass, and the hour buckets
/// from the minutes.
///
/// The fees of a bucket saturate at `i64::MAX` rather than fail, as `SUM` does past 64 bits. They are
/// summed as their high and low 32 bits, which cannot overflow, and an integer product or sum past
/// 64 bits turns into a real that `MIN` takes back to `i64::MAX`. A store that an earlier build
/// indexed with the tips that hostile terms name (`activity::fill_tip`) could not open otherwise.
pub fn backfill_activity(conn: &Connection) -> DbResult<bool> {
    if meta_get(conn, "activity")?.is_some() {
        return Ok(false);
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "DELETE FROM activity; DELETE FROM actors; \
         INSERT INTO activity (iv, t, fills, fees, orders, txs, income, income_n, miner_fees, miner_fee_n, net, net_n, own_n) \
           SELECT 60000, t, SUM(fills), MIN(SUM(fees >> 32) * 4294967296 + SUM(fees & 4294967295), 9223372036854775807), SUM(orders), SUM(txs), SUM(income), SUM(income_n), SUM(miner_fees), SUM(miner_fee_n), \
                  SUM(net), SUM(net_n), SUM(own_n) FROM ( \
             SELECT ts - ts % 60000 AS t, kind = 'fill' AS fills, CASE WHEN kind = 'fill' THEN COALESCE(fee, 0) ELSE 0 END AS fees, \
                    kind = 'create' AS orders, 0 AS txs, 0 AS income, 0 AS income_n, 0 AS miner_fees, 0 AS miner_fee_n, 0 AS net, 0 AS net_n, \
                    0 AS own_n \
               FROM order_events WHERE kind IN ('fill', 'create') \
             UNION ALL SELECT ts - ts % 60000, 0, 0, 0, 1, COALESCE(ci, 0), ci IS NOT NULL, COALESCE(miner_fee, 0), \
                    miner_fee IS NOT NULL, COALESCE(ci - miner_fee, 0), ci IS NOT NULL AND miner_fee IS NOT NULL, own_trade \
               FROM (SELECT ts, miner_fee, own_trade, CASE WHEN own_trade = 0 THEN income END AS ci FROM executor_txs)) \
           GROUP BY t; \
         INSERT INTO activity (iv, t, fills, fees, orders, txs, income, income_n, miner_fees, miner_fee_n, net, net_n, own_n) \
           SELECT 3600000, t - t % 3600000, SUM(fills), MIN(SUM(fees >> 32) * 4294967296 + SUM(fees & 4294967295), 9223372036854775807), SUM(orders), SUM(txs), SUM(income), SUM(income_n), SUM(miner_fees), \
                  SUM(miner_fee_n), SUM(net), SUM(net_n), SUM(own_n) FROM activity WHERE iv = 60000 GROUP BY t - t % 3600000; \
         INSERT INTO actors (kind, actor_id, last_block) \
           SELECT 1, maker_id, MAX(genesis_block) FROM orders WHERE maker_id IS NOT NULL GROUP BY maker_id; \
         INSERT INTO actors (kind, actor_id, last_block) \
           SELECT 2, executor_id, MAX(block_seq) FROM order_events WHERE kind = 'fill' AND executor_id IS NOT NULL GROUP BY executor_id;",
    )?;
    meta_set(&tx, "activity", "1")?;
    tx.commit()?;
    Ok(true)
}

/// The event kinds of an executor's transaction.
///
/// They are all the kinds but the maker's cancel, amend and sweep and the placement.
/// [`backfill_executor_txs`] counts a transaction with one of them.
pub const EXECUTOR_EVENT_KINDS: &str = "('fill', 'kill', 'refund', 'arm', 'trail', 'update', 'rearm', 'unknown')";

/// Counts the executors' transactions of a store that indexed them before recording their income.
///
/// It adds one row to `executor_txs` per transaction with an event of an executor (a kind of
/// [`EXECUTOR_EVENT_KINDS`]), with neither its income nor its network fee. The totals then count
/// them as unknown instead of leaving them out unseen. It runs once, in one transaction
/// (`meta.executor_txs`). A fresh database has none. Returns the transactions counted.
pub fn backfill_executor_txs(conn: &Connection) -> DbResult<usize> {
    if meta_get(conn, "executor_txs")?.is_some() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;
    let n = tx.execute(
        &format!(
            "INSERT INTO executor_txs (block_seq, daa, ts, txid, income, miner_fee) \
             SELECT block_seq, MIN(daa), MIN(ts), txid, NULL, NULL FROM order_events \
             WHERE kind IN {EXECUTOR_EVENT_KINDS} AND block_seq > 0 GROUP BY block_seq, txid ORDER BY MIN(id)"
        ),
        [],
    )?;
    meta_set(&tx, "executor_txs", "1")?;
    tx.commit()?;
    Ok(n)
}

/// Counts the all-time orders counter (`counters.orders_all`) for a store that did not have it.
///
/// The lean pruning does not take this counter back. It holds the orders the store has. It runs
/// once (`meta.orders_all`).
pub fn backfill_all_time(conn: &Connection) -> DbResult<bool> {
    if meta_get(conn, "orders_all")?.is_some() {
        return Ok(false);
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO counters (name, n) SELECT 'orders_all', COUNT(*) FROM orders WHERE true ON CONFLICT (name) DO UPDATE SET n = excluded.n",
        [],
    )?;
    meta_set(&tx, "orders_all", "1")?;
    tx.commit()?;
    Ok(true)
}

/// Fills `orders.genesis_value` for a store that did not keep the KAS of the genesis outputs.
///
/// The value is read from the genesis UTXO rows, which no build before schema 12 deleted. An order
/// whose row is not there keeps NULL, and the archive pruning keeps its genesis row whatever
/// happens. It runs once, in one transaction (`meta.genesis_values`). A fresh database has no
/// orders. Returns the orders filled.
pub fn backfill_genesis_values(conn: &Connection) -> DbResult<usize> {
    if meta_get(conn, "genesis_values")?.is_some() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;
    let n = tx.execute(
        "UPDATE orders SET genesis_value = (SELECT u.value FROM order_utxos u WHERE u.txid = orders.genesis_txid AND u.idx = orders.genesis_out) \
         WHERE genesis_value IS NULL AND genesis_txid IS NOT NULL",
        [],
    )?;
    meta_set(&tx, "genesis_values", "1")?;
    tx.commit()?;
    Ok(n)
}

/// Counts the (token, program) pairs of `holding_programs` once, for a database without them.
///
/// They are counted from the holdings in one transaction, after which the triggers keep them
/// (schema.sql). It does nothing (`(0, 0)`) once done (`meta.holding_programs`). A fresh database
/// counts its empty table. Returns (rows of the table, holdings counted).
pub fn backfill_holding_programs(conn: &Connection) -> DbResult<(usize, usize)> {
    if meta_get(conn, "holding_programs")?.is_some() {
        return Ok((0, 0));
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch("DELETE FROM holding_programs;")?;
    let programs = tx.execute(
        "INSERT INTO holding_programs (token_id, program, n) SELECT h.token_id, p.name, COUNT(*) FROM token_holdings h JOIN programs p ON p.id = h.program_id \
         GROUP BY h.token_id, p.name",
        [],
    )?;
    let holdings: i64 = tx.query_row("SELECT COALESCE(SUM(n), 0) FROM holding_programs", [], |r| r.get(0))?;
    meta_set(&tx, "holding_programs", "1")?;
    tx.commit()?;
    Ok((programs, holdings as usize))
}

/// A token identity: (token, program, extension commitment).
type Identity = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);
/// The token identities that the order `(contract, token, program, commitment, genesis state)`
/// placed.
///
/// They are the identities as the processor records them
/// ([`super::processor::placement_identities`]).
fn identities_of_order(
    contract: &str,
    token: Option<Vec<u8>>,
    tpl: Option<Vec<u8>>,
    ext: Option<Vec<u8>>,
    genesis_state: Vec<u8>,
) -> Vec<Identity> {
    let h = |b: &Option<Vec<u8>>| b.as_deref().and_then(|b| <[u8; 32]>::try_from(b).ok());
    let plain = || token.clone().map(|t| (t, tpl.clone(), ext.clone())).into_iter().collect();
    let (Some(state), Some(tok)) = (super::reads::tip_state(contract, Some(genesis_state)), h(&token)) else { return plain() };
    super::processor::placement_identities(&state, crate::hex::Hash32(tok), h(&tpl).map(crate::hex::Hash32), h(&ext))
        .into_iter()
        .map(|(t, p, e)| (t.0.to_vec(), p.map(|p| p.0.to_vec()), e.map(|e| e.to_vec())))
        .collect()
}

/// A `seen` row with the zero commitment: (id, token, program, txid).
type ZeroRow = (i64, Vec<u8>, Option<Vec<u8>>, Vec<u8>);
/// An order of a token: (genesis txid, genesis block, genesis daa, it names the row's identity).
type Naming = (Option<Vec<u8>>, i64, i64, bool);

/// Re-derives the `seen` token events with the all-zero commitment from the orders.
///
/// An earlier build recorded the token identity of a pair order's token with the all-zero
/// commitment when the order's state does not carry one (a family code other than KCC-20). The
/// token list then could not tell it from the real zero commitment of the standard fixed-supply
/// class, and reported none for every KCC-20 token of that class.
///
/// - A row that no order of its transaction names with the zero commitment becomes the identity
///   without a commitment. It is dropped when that identity is already recorded.
/// - The first order that does name the zero commitment gets the zero row that the processor
///   skipped, because the identity looked seen.
///
/// It is idempotent, and a no-op on a database written by this build. `kobd db replay` records the
/// same identities. Returns the rows changed.
pub fn backfill_unknown_pair_extensions(conn: &Connection) -> DbResult<usize> {
    let zero = [0u8; 32];
    let rows: Vec<ZeroRow> = conn
        .prepare("SELECT id, token_cov_id, tpl_hash, txid FROM token_events WHERE kind = 'seen' AND ext_commit = ?1 ORDER BY id")?
        .query_map([&zero[..]], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(0);
    }
    // The orders that name one of these tokens, each as (genesis txid, genesis block, genesis daa,
    // whether it names the row's identity). With `txid`, only the orders of that transaction.
    let names = |tok: &[u8], tpl: &Option<Vec<u8>>, txid: Option<&[u8]>| -> DbResult<Vec<Naming>> {
        let mut st = conn.prepare_cached(concat!(
            "SELECT o.contract, o_tk.h, o_tp.h, o_ex.h, ",
            sql_genesis!("o"),
            ", o.genesis_txid, o.genesis_block, o.genesis_daa FROM orders o",
            sql_order_ids!("o"),
            sql_order_ids_more!("o"),
            "WHERE (o.token_id = (SELECT id FROM ids WHERE h = ?1) OR o.quote_id = (SELECT id FROM ids WHERE h = ?1)) \
                 AND (?2 IS NULL OR o.genesis_txid = ?2) ORDER BY o.genesis_block, o.genesis_daa, o.rowid"
        ))?;
        let out = st
            .query_map(rusqlite::params![tok, txid], |r| {
                let ids = identities_of_order(&r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
                let named = ids.iter().any(|(t, p, e)| t == tok && p == tpl && e.as_deref() == Some(&zero[..]));
                Ok((r.get(5)?, r.get(6)?, r.get(7)?, named))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(out)
    };
    let mut changed = 0;
    for (id, tok, tpl, txid) in rows {
        // The orders of the row's own transaction say whether it stands, so only their states are
        // decoded. This runs at every start-up, and decoding every order of the token for every
        // row took 12 s on a store of 300,000 orders.
        if names(&tok, &tpl, Some(&txid))?.iter().any(|(t, _, _, named)| *named && t.as_deref() == Some(&txid[..])) {
            continue;
        }
        let orders = names(&tok, &tpl, None)?;
        changed += 1;
        conn.execute("UPDATE token_events SET ext_commit = NULL WHERE id = ?1", [id])?;
        // The identity without a commitment once: its first sighting stays.
        conn.execute(
            "DELETE FROM token_events WHERE kind = 'seen' AND token_cov_id = ?1 AND tpl_hash IS ?2 AND ext_commit IS NULL \
             AND id > (SELECT MIN(id) FROM token_events WHERE kind = 'seen' AND token_cov_id = ?1 AND tpl_hash IS ?2 AND ext_commit IS NULL)",
            rusqlite::params![tok, tpl],
        )?;
        // The zero commitment's first real sighting, which the processor skipped (the identity
        // looked seen).
        if let Some((Some(t), block, daa, _)) = orders.iter().find(|o| o.3 && o.0.is_some()) {
            conn.execute(
                "INSERT INTO token_events (token_cov_id, tpl_hash, ext_commit, kind, txid, block_seq, daa) VALUES (?1,?2,?3,'seen',?4,?5,?6)",
                rusqlite::params![tok, tpl, &zero[..], t, block, daa],
            )?;
        }
    }
    Ok(changed)
}

/// Takes the unarmed stop entries out of the KAS books.
///
/// An earlier build listed every if-done entry in its KAS book at its limit, unarmed stop entries
/// too, which nothing fills before their trigger. This re-derives the live entries' state, which
/// keeps an unarmed stop entry out of the books (`processor::refresh_order_state`). It is
/// idempotent. Returns the entries taken out.
///
/// It runs at every open, over every live if-done entry in a book. So it is one transaction, not
/// one commit (and sync) per entry, and each refresh keeps the stored filled amount instead of
/// summing the entry's fills. With 10^5 entries it took minutes per restart.
pub fn backfill_stop_entry_books(conn: &Connection) -> DbResult<usize> {
    let tx = conn.unchecked_transaction()?;
    let ids: Vec<Vec<u8>> = tx
        .prepare(
            "SELECT o.covenant_id FROM order_state s CROSS JOIN orders o ON o.id = s.order_id              WHERE o.in_book = 1 AND o.contract IN ('KobIfdAsk','KobIfdBid','KobIfdAskKron','KobIfdBidKron')                AND s.status IN ('open','partial')",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = 0;
    for id in ids {
        let Ok(cov) = <[u8; 32]>::try_from(id.as_slice()) else { continue };
        super::processor::refresh_order_state_adding(&tx, &crate::hex::Hash32(cov), 0)?;
        let in_book: i64 = tx.query_row("SELECT in_book FROM orders WHERE covenant_id = ?1", [&cov[..]], |r| r.get(0))?;
        out += usize::from(in_book == 0);
    }
    tx.commit()?;
    Ok(out)
}

/// Copies the extension commitment of each if-done exit from its entry, where the exit has none.
///
/// Exits booked by an earlier build were stored without an extension commitment (`orders.ext_id`
/// NULL). Their views could not rebuild the custody token state, so cancel, cancel-replace and
/// refund failed, and the matcher rebuilt it with a zero commitment. An exit's commitment is its
/// entry's: the entry covenant writes it into the exit's custody, and a `KobCondBid` exit also
/// carries it in its state. The database already holds it, so it is copied.
///
/// This also drops the `seen` token registry events that those exits recorded for the bogus
/// (token, program, no commitment) identity. A replay does not record them, because the entry saw
/// the identity first. They stay when some order of that token still has no commitment.
///
/// It is idempotent, and a no-op on a database written by this build. `kobd db replay` gives the
/// same rows. Returns (exits fixed, events dropped).
pub fn backfill_exit_extensions(conn: &Connection) -> DbResult<(usize, usize)> {
    let exits = conn.execute(
        "UPDATE orders SET ext_id = (SELECT p.ext_id FROM orders p WHERE p.covenant_id = orders.parent) \
         WHERE ext_id IS NULL AND parent IS NOT NULL \
           AND EXISTS (SELECT 1 FROM orders p WHERE p.covenant_id = orders.parent AND p.ext_id IS NOT NULL)",
        [],
    )?;
    let events = conn.execute(
        "DELETE FROM token_events WHERE kind = 'seen' AND ext_commit IS NULL \
           AND EXISTS (SELECT 1 FROM orders x JOIN ids xt ON xt.id = x.token_id LEFT JOIN ids xp ON xp.id = x.token_tpl_id \
                       WHERE x.genesis_txid = token_events.txid AND x.parent IS NOT NULL \
                       AND xt.h = token_events.token_cov_id AND xp.h IS token_events.tpl_hash \
                       AND x.ext_id IS NOT NULL) \
           AND NOT EXISTS (SELECT 1 FROM orders o JOIN ids ot ON ot.id = o.token_id LEFT JOIN ids op ON op.id = o.token_tpl_id \
                           WHERE ot.h = token_events.token_cov_id \
                           AND op.h IS token_events.tpl_hash AND o.ext_id IS NULL)",
        [],
    )?;
    Ok((exits, events))
}

/// Opens an existing database read-only, with no schema change and no lock.
///
/// It works next to the writer, for example `kobd db export-orders` while `run` is running. It
/// refuses a database of another network or of another schema version. A writer of this build
/// migrates it first.
pub fn open_reader(path: &Path, network: &str) -> DbResult<Connection> {
    if !path.exists() {
        return Err(DbError::Invalid(format!("{} does not exist", path.display())));
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    pragmas(&conn, false)?;
    refuse_pre_v3(&conn, path)?;
    refuse_old_layout(&conn, path)?;
    let found: i64 = meta_get(&conn, "schema_version")?.and_then(|v| v.parse().ok()).unwrap_or(0);
    if found != SCHEMA_VERSION {
        return Err(DbError::Invalid(format!(
            "database schema version {found}, this binary reads {SCHEMA_VERSION}: open it once with a writer of this build (`run` or `index`)"
        )));
    }
    let net = meta_get(&conn, "network")?.unwrap_or_default();
    if net != network {
        return Err(DbError::NetworkMismatch { found: net, expected: network.to_string() });
    }
    Ok(conn)
}

/// Opens an in-memory database with the schema applied, for tests.
pub fn open_memory(network: &str) -> DbResult<Connection> {
    let conn = Connection::open_in_memory()?;
    super::packed::register(&conn)?;
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch(crate::logo_reports::SCHEMA)?;
    conn.execute_batch(crate::logo_votes::SCHEMA)?;
    migrate(&conn)?;
    init_meta(&conn, network)?;
    super::candles::configure(&conn, false)?;
    Ok(conn)
}

fn init_meta(conn: &Connection, network: &str) -> DbResult<()> {
    match meta_get(conn, "schema_version")? {
        None => {
            meta_set(conn, "schema_version", &SCHEMA_VERSION.to_string())?;
            meta_set(conn, "network", network)?;
        }
        Some(v) => {
            let found: i64 = v.parse().unwrap_or(0);
            if found > SCHEMA_VERSION {
                return Err(DbError::SchemaTooNew { found, supported: SCHEMA_VERSION });
            }
            let net = meta_get(conn, "network")?.unwrap_or_default();
            if net != network {
                return Err(DbError::NetworkMismatch { found: net, expected: network.to_string() });
            }
            if found < SCHEMA_VERSION {
                // `migrate` has brought the tables up to date.
                meta_set(conn, "schema_version", &SCHEMA_VERSION.to_string())?;
            }
        }
    }
    Ok(())
}

/// Reads the `meta` value of `key`.
pub fn meta_get(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT v FROM meta WHERE k = ?1")?.query_row([key], |r| r.get(0)).optional()
}

/// Sets the `meta` value of `key`, replacing an existing one.
pub fn meta_set(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v", [key, value])?;
    Ok(())
}

/// Most SQLite VM steps one public API request may run, over all its statements on the read pool. A shared
/// computation of the response cache (one per key and data generation) has a budget of its own. About 5 times the
/// largest honest worst case measured (`docs/ops/api-bounds.md`: a lean store's chart, 1.4 million steps), so an honest
/// answer never meets it; a read an attacker's rows made larger stops there, whatever its plan.
pub const READ_BUDGET_STEPS: u64 = 5_000_000;

/// Longest wall time one public API request (or one shared computation) may spend on its reads, the Rust work between
/// its statements included: checked at every [`READ_BUDGET_TICK`] VM steps and when each read ends.
pub const READ_BUDGET_WALL: std::time::Duration = std::time::Duration::from_millis(1_500);

/// The VM steps between two checks of the budget (`sqlite3_progress_handler`).
pub const READ_BUDGET_TICK: i32 = 1_000;

/// The work a public API request has done so far on the read pool ([`READ_BUDGET_STEPS`]).
#[derive(Debug)]
pub struct ReadBudget {
    steps: std::sync::atomic::AtomicU64,
    /// Microseconds spent in the reads that ended (the wait for a connection is not counted).
    wall_us: std::sync::atomic::AtomicU64,
    hit: std::sync::atomic::AtomicBool,
}

impl ReadBudget {
    pub fn new() -> Arc<ReadBudget> {
        Arc::new(ReadBudget { steps: Default::default(), wall_us: Default::default(), hit: Default::default() })
    }
    /// The VM steps counted so far.
    pub fn steps(&self) -> u64 {
        self.steps.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Whether it is spent, with `running` the time of the read in progress.
    fn over(&self, max_steps: u64, max_wall: std::time::Duration, running: std::time::Duration) -> bool {
        let used = std::time::Duration::from_micros(self.wall_us.load(std::sync::atomic::Ordering::Relaxed)) + running;
        self.hit.load(std::sync::atomic::Ordering::Relaxed) || self.steps() > max_steps || used > max_wall
    }
}

thread_local! {
    /// The VM steps the read running on this thread has spent so far, when it runs under a budget ([`with_step_meter`]).
    static STEP_METER: std::cell::RefCell<Option<Box<dyn Fn() -> u64>>> = const { std::cell::RefCell::new(None) };
}

/// The VM steps the read on this thread has spent so far (its request's, in the read pool), or `None` outside a budgeted
/// read. A read that is a list of what outsiders write checks it between rows, to stop at a budget of its own and say
/// `truncated` before the request's budget fails it whole (`reads::OPEN_LIST_STEPS_MAX`, finding R9C2b-1).
pub fn steps_spent() -> Option<u64> {
    STEP_METER.with(|m| m.borrow().as_ref().map(|f| f()))
}

/// Runs `f` with `meter` as this thread's [`steps_spent`], and restores the previous one after it (also on a panic).
pub fn with_step_meter<T>(meter: impl Fn() -> u64 + 'static, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Box<dyn Fn() -> u64>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0.take();
            STEP_METER.with(|m| *m.borrow_mut() = prev);
        }
    }
    let _restore = Restore(STEP_METER.with(|m| m.replace(Some(Box::new(meter)))));
    f()
}

/// What the progress handler of a budgeted read checks.
struct BudgetTick {
    budget: Arc<ReadBudget>,
    started: std::time::Instant,
    max_steps: u64,
    max_wall: std::time::Duration,
}

/// The progress handler of a budgeted read: counts [`READ_BUDGET_TICK`] steps, and stops the statement (non-zero) once the
/// budget is spent.
unsafe extern "C" fn budget_tick(p: *mut std::ffi::c_void) -> std::ffi::c_int {
    use std::sync::atomic::Ordering::Relaxed;
    // SAFETY: `p` is the `BudgetTick` the read set, alive while the handler is.
    let t = unsafe { &*(p as *const BudgetTick) };
    t.budget.steps.fetch_add(READ_BUDGET_TICK as u64, Relaxed);
    if t.budget.over(t.max_steps, t.max_wall, t.started.elapsed()) {
        t.budget.hit.store(true, Relaxed);
        1
    } else {
        0
    }
}

tokio::task_local! {
    /// The budget of the public API request a read serves, set by the API guard. A read outside it (a computation of
    /// the response cache, detached from its request) has a budget of its own for that read.
    pub static READ_BUDGET: Arc<ReadBudget>;
}

/// Longest time one pooled read may run before SQLite is told to interrupt it.
pub const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// A pool of read-only connections. WAL lets them read while the follower commits.
///
/// There are two lanes. [`ReadPool::with`] serves every read. [`ReadPool::with_light`] has a
/// connection of its own for the reads that cost a few index lookups (the health counters, one
/// order), so they never queue behind the heavy ones. The measurements are in docs/ops/indexer.md,
/// "Read pool".
#[derive(Clone)]
pub struct ReadPool {
    inner: Arc<PoolInner>,
}

/// Reads one API client may have on the light lane at once, waiting or running (finding R3C2-1).
pub const CLIENT_LIGHT_READS: usize = 1;
/// Reads one API client may have on the heavy lane at once, waiting or running: two of its
/// `read_pool_size` (4) connections at most.
pub const CLIENT_HEAVY_READS: usize = 2;
/// Requests one API client may have in flight at once, each holding one of the server's request permits.
///
/// A request past them waits for one of its client's own ([`CLIENT_QUEUE_WAIT`], at most [`CLIENT_QUEUED`] waiting) and
/// holds no server permit while it waits. So it takes 32 client keys (IPv4 addresses, or IPv6 /48 sites,
/// [`CLIENT_SITE_IN_FLIGHT`]) that each keep 8 requests in flight to fill the server's `max_concurrent_requests` (256),
/// however long they wait. `/v1/health` is outside that cap (finding R4C2-1).
pub const CLIENT_IN_FLIGHT: usize = 8;
/// Requests the IPv6 /64s of one site (`ipv6_site_prefix_bits`, a /48) may have in flight together. The /64s of one
/// allocation cost nothing to rotate through, so the site is the key that costs an attacker something (finding R4C2-1).
pub const CLIENT_SITE_IN_FLIGHT: usize = 32;
/// Longest a request past its client's [`CLIENT_IN_FLIGHT`] waits for one of them (and for its site's, the same), holding
/// no server permit. One honest page sends 12 to 20 reads at once (finding R5B-L1); the 20th waits for 12 to end, about 6
/// heavy reads in turn on the client's 2 heavy permits: 6 x 70 ms (the slowest common read, `/v1/stats`, on the TN10 soak
/// copy, `docs/ops/indexer.md` 5.5) is 0.4 s, so 2 s leaves room for a cold cache. Past it: `503 overloaded`.
pub const CLIENT_QUEUE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// Requests one client may have waiting for its in-flight permits; one more is answered `503 overloaded` at once. With
/// the 8 in flight it covers a page's burst of 20 and a second page opened beside it.
pub const CLIENT_QUEUED: usize = 24;
/// Requests the /64s of one IPv6 site may have waiting together for the site's [`CLIENT_SITE_IN_FLIGHT`].
pub const CLIENT_SITE_QUEUED: usize = 96;
/// Longest a read waits for its client's own lane permit, which that client's other reads hold, while its request holds a
/// server permit. Past it the read fails with [`DbError::Overloaded`] (`503` to that client only).
///
/// A client holds at most 8 server permits however long this is ([`CLIENT_IN_FLIGHT`]), so the bound on what fills
/// the 256 does not depend on it. It is sized for an honest burst: of 8 requests in flight, 6 wait behind the 2 heavy
/// reads, 3 reads in turn, 0.2 s at 70 ms and 1.8 s for 500-candle charts (0.6 s each); and 6 order views of one page's
/// book check wait on the single light permit, 5 x 3.5 ms (an order view at its bound, about 220,000 VM steps, test profile).
pub const CLIENT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What one API client (a rate-limit key: an IPv4 address or an IPv6 prefix) may use at once.
///
/// The API guard runs each request in [`CLIENT_LANES`] scope, and [`ReadPool`] takes the client's
/// permit of a lane before the lane's own. A client's extra reads then wait on its own permits, not
/// in the lane's queue, so each client has at most one place in that queue and the lanes are shared
/// in turn however many requests one client sends (finding R3C2-1).
pub struct ClientLanes {
    pub(crate) light: Arc<Semaphore>,
    pub(crate) heavy: Arc<Semaphore>,
    /// Requests in flight (`CLIENT_IN_FLIGHT`), taken by the guard.
    pub in_flight: Arc<Semaphore>,
    /// Requests waiting for `in_flight` (at most `CLIENT_QUEUED`).
    pub queued: Arc<std::sync::atomic::AtomicUsize>,
}

impl Default for ClientLanes {
    fn default() -> Self {
        ClientLanes {
            light: Arc::new(Semaphore::new(CLIENT_LIGHT_READS)),
            heavy: Arc::new(Semaphore::new(CLIENT_HEAVY_READS)),
            in_flight: Arc::new(Semaphore::new(CLIENT_IN_FLIGHT)),
            queued: Default::default(),
        }
    }
}

/// One of `permits`, waited for at most [`CLIENT_QUEUE_WAIT`] with at most `max_queued` others waiting (`queued`).
/// `None` when the wait is refused or runs out: the guard answers `503 overloaded`.
pub async fn queued_permit(
    permits: &Arc<Semaphore>,
    queued: &std::sync::atomic::AtomicUsize,
    max_queued: usize,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    use std::sync::atomic::Ordering;
    if let Ok(p) = permits.clone().try_acquire_owned() {
        return Some(p);
    }
    // Counted out when the wait ends, also when the request goes away while it waits.
    struct Waiting<'a>(&'a std::sync::atomic::AtomicUsize);
    impl Drop for Waiting<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let waiting = Waiting(queued);
    if queued.fetch_add(1, Ordering::AcqRel) >= max_queued {
        return None;
    }
    let p = tokio::time::timeout(CLIENT_QUEUE_WAIT, permits.clone().acquire_owned()).await;
    drop(waiting);
    p.ok().and_then(Result::ok)
}

/// The permit of the current API client ([`CLIENT_LANES`]) on the light or the heavy lane, waited for at most
/// [`CLIENT_WAIT`]. `None` outside a client's request.
///
/// A response the cache shares takes it before its computation starts and moves it into the computation, so the others
/// who ask for the same key never wait for this client's own queue (finding R4C2-3).
pub async fn client_permit(light: bool) -> DbResult<Option<tokio::sync::OwnedSemaphorePermit>> {
    let Ok(c) = CLIENT_LANES.try_with(|c| if light { c.light.clone() } else { c.heavy.clone() }) else { return Ok(None) };
    match tokio::time::timeout(CLIENT_WAIT, c.acquire_owned()).await {
        Ok(p) => Ok(Some(p.map_err(|_| DbError::Invalid("read pool closed".into()))?)),
        Err(_) => Err(DbError::Overloaded),
    }
}

tokio::task_local! {
    /// The client a request reads for, set by the API guard. Reads outside it (the follower, the
    /// executor, the API's own refreshes) take no client permit.
    pub static CLIENT_LANES: Arc<ClientLanes>;
}

/// One lane: its connections and the permits bounding the reads in flight on them.
struct Lane {
    conns: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}

struct PoolInner {
    heavy: Lane,
    light: Lane,
    /// [`READ_BUDGET_STEPS`] and [`READ_BUDGET_WALL`] (in ms), lowered by tests.
    budget_steps: std::sync::atomic::AtomicU64,
    budget_wall_ms: std::sync::atomic::AtomicU64,
}

/// Tells a read that its caller went away.
///
/// The caller's future is dropped, for example by the API guard's timeout or a client disconnect.
/// The read is then not started, or the statement it is running is interrupted
/// (`sqlite3_interrupt`), so it gives its connection back.
#[derive(Default)]
struct Cancel {
    gone: std::sync::atomic::AtomicBool,
    /// The connection the read runs on, while it does.
    ///
    /// It is cleared before the connection goes back to the pool, so a late interrupt never
    /// reaches the next read.
    running: Mutex<Option<rusqlite::InterruptHandle>>,
}

/// Cancels its read when dropped before [`CancelOnDrop::done`].
struct CancelOnDrop(Arc<Cancel>, bool);

impl CancelOnDrop {
    fn done(mut self) {
        self.1 = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.1 {
            self.0.gone.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(h) = self.0.running.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                h.interrupt();
            }
        }
    }
}

fn open_lane(path: &Path, size: usize) -> DbResult<Lane> {
    let mut conns = Vec::with_capacity(size);
    for _ in 0..size {
        let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        pragmas(&c, false)?;
        conns.push(c);
    }
    Ok(Lane { conns: Mutex::new(conns), permits: Arc::new(Semaphore::new(size)) })
}

impl ReadPool {
    /// Opens `size` read-only connections to an existing database file, and one for the light lane.
    pub fn open(path: &Path, size: usize) -> DbResult<Self> {
        Ok(ReadPool {
            inner: Arc::new(PoolInner {
                heavy: open_lane(path, size.max(1))?,
                light: open_lane(path, 1)?,
                budget_steps: READ_BUDGET_STEPS.into(),
                budget_wall_ms: (READ_BUDGET_WALL.as_millis() as u64).into(),
            }),
        })
    }

    /// Sets the read budget of this pool (tests: a small budget over a large store).
    #[cfg(test)]
    pub(crate) fn set_budget(&self, steps: u64, wall: std::time::Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        self.inner.budget_steps.store(steps, Relaxed);
        self.inner.budget_wall_ms.store(wall.as_millis() as u64, Relaxed);
    }

    /// Runs a read on a pooled connection on the blocking thread pool.
    pub async fn with<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
    {
        self.run(false, f).await
    }

    /// Like [`ReadPool::with`], on the light lane.
    ///
    /// Use it only for reads bounded by a few index lookups, whatever the request asks.
    pub async fn with_light<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
    {
        self.run(true, f).await
    }

    async fn run<T, F>(&self, light: bool, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
    {
        let permits = if light { &self.inner.light.permits } else { &self.inner.heavy.permits };
        // The client's permit first, so it never holds a place in the lane's queue while it waits.
        // It travels into the blocking task with the lane's.
        let client_permit = client_permit(light).await?;
        // The permit travels into the blocking task and is released only when the task ends. A
        // caller that is cancelled (request timeout, client disconnect) must not hand its permit to
        // the next request while the read still holds its pooled connection. Otherwise the pool
        // would run dry and the bound on concurrent reads would not hold.
        let permit = permits.clone().acquire_owned().await.map_err(|_| DbError::Invalid("read pool closed".into()))?;
        let inner = self.inner.clone();
        // Every statement of every read of the pool runs under the budget of its request: the pool serves the
        // public API only (the writer, the executor and the follower read their own connections).
        let budget = READ_BUDGET.try_with(Arc::clone).unwrap_or_else(|_| ReadBudget::new());
        let cancel = Arc::new(Cancel::default());
        let guard = CancelOnDrop(cancel.clone(), true);
        let r = tokio::task::spawn_blocking(move || {
            let _permit = (permit, client_permit);
            let lane = if light { &inner.light } else { &inner.heavy };
            let conn = lane.conns.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let Some(conn) = conn else { return Err(DbError::Invalid("read pool exhausted".into())) };
            *cancel.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn.get_interrupt_handle());
            // The caller went away while the read waited for the blocking pool, so it is not run.
            let r = if cancel.gone.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(Err(DbError::Invalid("read cancelled: the caller went away".into())))
            } else {
                // A read that outlives `READ_TIMEOUT` is interrupted, so that a hostile request
                // cannot hold a pooled connection for minutes.
                let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
                let handle = conn.get_interrupt_handle();
                let watchdog = std::thread::Builder::new().name("kob-read-watchdog".into()).spawn(move || {
                    if done_rx.recv_timeout(READ_TIMEOUT) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                        handle.interrupt();
                    }
                });
                use std::sync::atomic::Ordering::Relaxed;
                let (max_steps, max_wall) =
                    (inner.budget_steps.load(Relaxed), std::time::Duration::from_millis(inner.budget_wall_ms.load(Relaxed)));
                let started = std::time::Instant::now();
                let tick = BudgetTick { budget: budget.clone(), started, max_steps, max_wall };
                // SAFETY: `tick` outlives every statement of the read: the handler is removed below, before it is dropped.
                unsafe {
                    rusqlite::ffi::sqlite3_progress_handler(
                        conn.handle(),
                        READ_BUDGET_TICK,
                        Some(budget_tick),
                        &tick as *const BudgetTick as *mut std::ffi::c_void,
                    )
                };
                // The connection goes back even if the read panics.
                let r = if budget.over(max_steps, max_wall, std::time::Duration::ZERO) {
                    Ok(Err(DbError::ReadBudget))
                } else {
                    let meter = budget.clone();
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| with_step_meter(move || meter.steps(), || f(&conn))))
                };
                // SAFETY: removes the handler set above.
                unsafe { rusqlite::ffi::sqlite3_progress_handler(conn.handle(), 0, None, std::ptr::null_mut()) };
                drop(tick);
                let spent = started.elapsed();
                // A read past its budget fails, whatever its statement made of the interrupt.
                let r = if budget.over(max_steps, max_wall, spent) { Ok(Err(DbError::ReadBudget)) } else { r };
                budget.wall_us.fetch_add(spent.as_micros().min(u64::MAX as u128) as u64, Relaxed);
                drop(done_tx);
                if let Ok(w) = watchdog {
                    let _ = w.join();
                }
                r
            };
            *cancel.running.lock().unwrap_or_else(|e| e.into_inner()) = None;
            lane.conns.lock().unwrap_or_else(|e| e.into_inner()).push(conn);
            match r {
                Ok(r) => r,
                Err(_) => Err(DbError::Invalid("read task panicked".into())),
            }
        })
        .await
        .map_err(|e| DbError::Invalid(format!("read task failed: {e}")))?;
        guard.done();
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full disk, an I/O error and a corrupt file are told as what they are, not as "node
    /// unavailable".
    #[test]
    fn storage_failures_are_named() {
        use super::super::ingest::IngestError;
        let sql = |code: i32| IngestError::Db(DbError::Sqlite(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)));
        assert!(storage_problem(&sql(rusqlite::ffi::SQLITE_FULL)).unwrap().contains("disk of the data directory is full"));
        assert!(storage_problem(&sql(rusqlite::ffi::SQLITE_IOERR)).unwrap().contains("I/O error"));
        for c in [rusqlite::ffi::SQLITE_CORRUPT, rusqlite::ffi::SQLITE_NOTADB] {
            let m = storage_problem(&sql(c)).unwrap();
            assert!(m.contains("corrupt") && m.contains("fast start"), "{m}");
        }
        assert!(storage_problem(&sql(rusqlite::ffi::SQLITE_READONLY)).unwrap().contains("permissions"));
        assert!(storage_problem(&IngestError::Db(DbError::Io(std::io::Error::other("x")))).is_some());
        // Not the disk's fault.
        assert_eq!(storage_problem(&sql(rusqlite::ffi::SQLITE_CONSTRAINT)), None);
        assert_eq!(storage_problem(&IngestError::NoCursor), None);
    }

    fn programs(c: &Connection) -> Vec<(u8, String, i64)> {
        let mut st = c
            .prepare("SELECT t.h, p.program, p.n FROM holding_programs p JOIN ids t ON t.id = p.token_id ORDER BY t.h, p.program")
            .unwrap();
        st.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?[0], r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect()
    }

    fn holding(c: &Connection, txid: u8, token: u8, program: &str) {
        super::super::ids::intern(c, &[token; 32]).unwrap();
        super::super::ids::intern(c, &[9u8; 32]).unwrap();
        let tx = super::super::ids::intern_tx(c, &[txid; 32]).unwrap();
        let program = super::super::ids::intern_program(c, program).unwrap();
        c.execute(
            "INSERT OR IGNORE INTO token_holdings (tx_id, idx, token_id, program_id, family, owner_id, owner_kind, amount, value, state, role_code, created_block, created_daa) \
             VALUES (?1, 0, (SELECT id FROM ids WHERE h = ?2), ?3, 1, (SELECT id FROM ids WHERE h = ?4), 0, 5, 1, x'08', 0, 1, 1)",
            rusqlite::params![tx, vec![token; 32], program, vec![9u8; 32]],
        )
        .unwrap();
    }

    /// `holding_programs` is the (token, program) set of the holdings with a count.
    ///
    /// The triggers keep it through inserts (an ignored one counts nothing), deletes and a change
    /// of the key columns. A database without it gets it counted once.
    #[test]
    fn the_programs_of_the_holdings_are_counted_by_triggers_and_backfilled_once() {
        let c = open_memory("testnet-10").unwrap();
        holding(&c, 1, 1, "KCC20Ref_8x8");
        holding(&c, 2, 1, "KCC20Ref_8x8");
        holding(&c, 2, 1, "KCC20Ref_8x8"); // ignored: the same outpoint
        holding(&c, 3, 1, "KronToken2433");
        holding(&c, 4, 2, "KCC20Ref_8x8");
        assert_eq!(programs(&c), [(1, "KCC20Ref_8x8".into(), 2), (1, "KronToken2433".into(), 1), (2, "KCC20Ref_8x8".into(), 1)]);
        let tx = |t: u8| super::super::ids::lookup_tx(&c, &[t; 32]).unwrap().unwrap();
        c.execute("DELETE FROM token_holdings WHERE tx_id = ?1", [tx(3)]).unwrap();
        c.execute("UPDATE token_holdings SET spent_block = 2 WHERE tx_id = ?1", [tx(1)]).unwrap();
        assert_eq!(
            programs(&c),
            [(1, "KCC20Ref_8x8".into(), 2), (2, "KCC20Ref_8x8".into(), 1)],
            "a spend changes nothing, the last of a program takes its row"
        );
        c.execute(
            "UPDATE token_holdings SET token_id = (SELECT id FROM ids WHERE h = ?1) WHERE tx_id = ?2",
            rusqlite::params![vec![2u8; 32], tx(1)],
        )
        .unwrap();
        assert_eq!(programs(&c), [(1, "KCC20Ref_8x8".into(), 1), (2, "KCC20Ref_8x8".into(), 2)]);
        // A database that never had the table is counted at the next open, once.
        let before = programs(&c);
        c.execute_batch("DELETE FROM holding_programs; DELETE FROM meta WHERE k = 'holding_programs';").unwrap();
        assert_eq!(backfill_holding_programs(&c).unwrap(), (2, 3));
        assert_eq!(programs(&c), before);
        assert_eq!(backfill_holding_programs(&c).unwrap(), (0, 0));
        // The reads: the skip-scan of a token's programs.
        assert_eq!(crate::indexer::reads::proven_programs(&c, &[1u8; 32]).unwrap().len(), 1);
    }

    #[test]
    fn meta_roundtrip_and_network_guard() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.sqlite3");
        {
            let c = open_writer(&p, "testnet-10").unwrap();
            meta_set(&c, "a", "b").unwrap();
            assert_eq!(meta_get(&c, "a").unwrap().as_deref(), Some("b"));
        }
        assert!(matches!(open_writer(&p, "mainnet"), Err(DbError::NetworkMismatch { .. })));
        let c = open_writer(&p, "testnet-10").unwrap();
        assert_eq!(meta_get(&c, "a").unwrap().as_deref(), Some("b"));
    }

    /// A store of a newer schema, or of another network, is refused before this build's schema and
    /// migrations run, so nothing is created or rewritten in it.
    #[test]
    fn a_newer_or_foreign_store_is_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.sqlite3");
        {
            let c = open_writer(&p, "testnet-10").unwrap();
            // What a newer build's store lacks of this one's: an index this build's schema creates.
            c.execute_batch("DROP INDEX orders_genesis_page").unwrap();
        }
        let index = |p: &Path| {
            Connection::open(p)
                .unwrap()
                .prepare("SELECT 1 FROM sqlite_master WHERE name = 'orders_genesis_page'")
                .unwrap()
                .exists([])
                .unwrap()
        };
        assert!(matches!(open_writer(&p, "mainnet"), Err(DbError::NetworkMismatch { .. })));
        assert!(matches!(open_writer_with(&p, "mainnet", true), Err(DbError::NetworkMismatch { .. })));
        assert!(!index(&p), "nothing was created in a store of another network");
        meta_set(&Connection::open(&p).unwrap(), "schema_version", &(SCHEMA_VERSION + 1).to_string()).unwrap();
        assert!(matches!(open_writer(&p, "testnet-10"), Err(DbError::SchemaTooNew { .. })));
        assert!(matches!(open_writer_with(&p, "testnet-10", true), Err(DbError::SchemaTooNew { .. })));
        assert!(!index(&p), "nothing was created in a newer store");
        let c = Connection::open(&p).unwrap();
        assert_eq!(meta_get(&c, "schema_version").unwrap(), Some((SCHEMA_VERSION + 1).to_string()));
        // The lean rewrite did not run either.
        assert_eq!(c.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    /// A database written before protocol v3 is refused by the writer and the reader.
    ///
    /// Its `orders` table has the `lot_units` column of the older layouts. The refusal comes before
    /// anything touches the file, and names the way out (`kobd db replay`).
    #[test]
    fn a_pre_v3_database_is_refused_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.sqlite3");
        {
            // The shape a schema-4 build left behind (only what the check and the reader look at).
            let c = Connection::open(&p).unwrap();
            c.execute_batch(
                "CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL) WITHOUT ROWID; \
                 INSERT INTO meta VALUES ('schema_version', '4'), ('network', 'testnet-10'); \
                 CREATE TABLE orders (covenant_id BLOB PRIMARY KEY, unit INTEGER, lot_units INTEGER);",
            )
            .unwrap();
        }
        for e in [open_writer(&p, "testnet-10").unwrap_err(), open_reader(&p, "testnet-10").unwrap_err()] {
            assert!(matches!(e, DbError::PreV3(_)), "{e}");
            let m = e.to_string();
            assert!(m.contains("kobd db replay") && m.contains("move it aside"), "{m}");
        }
        // Nothing was created or altered: no other table, the old version.
        let c = Connection::open(&p).unwrap();
        let tables: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'", [], |r| r.get(0)).unwrap();
        assert_eq!(tables, 2);
        assert_eq!(meta_get(&c, "schema_version").unwrap().as_deref(), Some("4"));
        // A database of this build opens.
        let fresh = dir.path().join("y.sqlite3");
        drop(open_writer(&fresh, "testnet-10").unwrap());
        assert!(open_reader(&fresh, "testnet-10").is_ok());
    }

    #[test]
    fn a_schema_2_database_is_refused_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.sqlite3");
        {
            let c = open_writer(&p, "testnet-10").unwrap();
            // What a schema-2 build left behind.
            c.execute_batch("CREATE TABLE receipts (txid BLOB NOT NULL, idx INTEGER NOT NULL, PRIMARY KEY (txid, idx))").unwrap();
            c.execute_batch("CREATE INDEX receipts_created ON receipts (txid); INSERT INTO receipts VALUES (x'00', 0)").unwrap();
            meta_set(&c, "schema_version", "2").unwrap();
        }
        let has_receipts =
            |c: &Connection| c.prepare("SELECT 1 FROM sqlite_master WHERE name LIKE 'receipts%'").unwrap().exists([]).unwrap();
        // A store of an older schema is refused untouched (`kobd db migrate` rebuilds it), so
        // nothing is dropped from it.
        assert!(matches!(open_writer(&p, "testnet-10"), Err(DbError::OldLayout(_, 2))));
        assert!(has_receipts(&Connection::open(&p).unwrap()), "the refused store is left as it was");
    }

    #[tokio::test]
    async fn read_pool_reads_committed_data() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.sqlite3");
        let w = open_writer(&p, "testnet-10").unwrap();
        meta_set(&w, "k", "v1").unwrap();
        let pool = ReadPool::open(&p, 2).unwrap();
        let v = pool.with(|c| Ok(meta_get(c, "k")?)).await.unwrap();
        assert_eq!(v.as_deref(), Some("v1"));
        meta_set(&w, "k", "v2").unwrap();
        let v = pool.with(|c| Ok(meta_get(c, "k")?)).await.unwrap();
        assert_eq!(v.as_deref(), Some("v2"));
    }
}
