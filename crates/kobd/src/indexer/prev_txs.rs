//! Previous transactions: the transaction that created each output the store tracks, kept whole
//! in the fields its id commits to.
//!
//! A wallet signature binds of an input it does not sign only the outpoint. A client that holds
//! the transaction that created the output recomputes its id with consensus hashing, compares it
//! with the outpoint, and reads the output's value, script public key and covenant id as facts
//! (`kob_protocol::prev_tx`). This module keeps those transactions and serves them
//! (`GET /v1/txs/{txid}`). Whoever serves them can withhold one, never misstate one: a changed
//! field changes the id.
//!
//! # What is kept
//!
//! The transaction of every applied record that created at least one output of:
//! - `order_utxos`: an order's UTXO (a placement, a fill's continuation, an amend);
//! - `token_utxos`: the custody, bought-custody or stray of an order;
//! - `token_holdings`: a proven token output of a pinned program, KCC-20 or KRON, whoever owns it
//!   (a key's units, a receive UTXO, a creator lock's share, an order's custody).
//!
//! It is the [`ProofTx`] of the transaction: the version, each input's outpoint and sequence, each
//! output's value, script public key and covenant binding, the lock time, subnetwork and gas, and
//! the whole payload. It is stored in the record-log encoding ([`kcc23::encode_tx`]) and served as
//! the `ProofTx` JSON that kob-wasm `prevOutput` reads. Signature scripts are not kept: no id
//! commits to them.
//!
//! # Where the fields come from
//!
//! From the window that carries the transaction. A node client asks the chain authority's windows
//! at `Full` verbosity (`rpc::ChainSource::authority_verbosity`), which carries every field above.
//! Nothing is fetched for this. A window without a field (a `High` answer, which only a test source
//! gives) keeps nothing ([`fields_of`]).
//!
//! Before a transaction is kept, its id is recomputed from the stored form and must equal the id the
//! chain data named. One whose id does not recompute is not kept and is counted ([`refused_total`],
//! `/v1/health` `counters.prev_txs_refused_total`). Its record is applied like any other: the check
//! decides what is served here, not what the store believes of the chain (`rpc::proof` does that).
//! So a transaction whose id does not recompute is never stored or served, and no window can stop
//! the store through this check.
//!
//! # Lifetime
//!
//! - **Kept** while an output it created is unspent, and while a spend of one is inside the reorg
//!   window (`blocks`), so a revert of that spend finds it again.
//! - **Deleted** by [`prune`] when the last spend leaves the window. Each commit visits the outputs
//!   spent in the blocks that left the window since the last one (`meta.prev_txs_floor`).
//! - **Reverted** with the block that created it ([`revert`]), like the rows it belongs to.
//! - **Logged.** The record of a kept transaction carries it (`record::TxRecord::prev_tx`, record-log
//!   format 7) when its encoding is at most [`MAX_LOGGED_BYTES`], so `kobd db replay` keeps it too.
//!   A larger one is kept in the database only.
//!
//! A lean store (`IngestConfig::keeps_prev_txs`) keeps none.
//!
//! # A store from before
//!
//! The table is created in place. Outputs created before it are served as not kept
//! ([`Missing::NotKept`]). `meta.prev_txs_since_daa` is the cursor at which it was created.

use super::db::{meta_get, meta_set, DbError, DbResult};
use super::kcc23;
use crate::hex::Hash32;
use crate::rpc::types::Tx;
use kob_protocol::kcc23::ProofTx;
use rusqlite::{params, Connection, OptionalExtension};

/// The largest kept transaction whose record carries it in the record log, in bytes of its
/// encoding.
///
/// The record log is permanent. A KOB transaction is a few KB in this form; anyone can send a
/// token transfer with a large payload to an order id, and that one is kept in the database only.
pub const MAX_LOGGED_BYTES: usize = kcc23::MAX_CANDIDATE_BYTES;

/// The most transactions one batch read returns.
///
/// It is the web signer's bound on the previous transactions of one signature (`MAX_PREV_TXS`).
pub const MAX_BATCH: usize = 64;

/// The bytes of stored transactions one batch read returns before it defers the rest.
///
/// The first one is always returned. A transaction is at most about 250 KB, by the transient mass
/// limit.
pub const MAX_BATCH_BYTES: usize = 1 << 20;

/// The fields of `tx` its id commits to, checked against the id the chain data names.
///
/// `Ok(None)` when the window lacks a field (`High` verbosity). An error when the fields do not
/// hash to the id: the caller keeps nothing of it ([`note_refused`]).
pub fn fields_of(tx: &Tx) -> DbResult<Option<ProofTx>> {
    let complete = tx.version.is_some()
        && tx.lock_time.is_some()
        && tx.subnetwork_id.is_some()
        && tx.gas.is_some()
        && tx.inputs.iter().all(|i| i.sequence.is_some());
    if !complete {
        return Ok(None);
    }
    let txid = tx.verbose_data.transaction_id;
    let p = kcc23::proof_fields(tx, false)
        .ok_or_else(|| DbError::Invalid(format!("transaction {txid}: an output script has no version")))?;
    check(&p, &txid)?;
    Ok(Some(p))
}

/// Refuses `p` unless its recomputed id is `txid`.
pub fn check(p: &ProofTx, txid: &Hash32) -> DbResult<()> {
    match kcc23::proof_txid(p) {
        Some(id) if id == *txid => Ok(()),
        Some(id) => Err(DbError::Invalid(format!("transaction {txid}: its fields hash to {id}, not to its id"))),
        None => Err(DbError::Invalid(format!("transaction {txid}: a subnetwork id that is not 20 bytes"))),
    }
}

/// The transactions not kept since the process started because their fields did not hash to their id.
static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The transactions not kept since the process started because their fields, as the window carried
/// them, did not hash to their id. `/v1/health` reports it: above 0, a node served a transaction
/// that is not the one its id names, or a field of one was read wrongly.
pub fn refused_total() -> u64 {
    REFUSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Counts a transaction not kept because its id did not recompute, and logs why.
pub fn note_refused(why: &DbError) {
    REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tracing::warn!(%why, "a transaction that created a tracked output is not kept: its id does not recompute");
}

/// Whether transaction `txid` created an output the store tracks.
///
/// Three primary-key range reads.
pub fn creates_tracked(conn: &Connection, txid: &Hash32) -> DbResult<bool> {
    for sql in [
        "SELECT 1 FROM order_utxos WHERE txid = ?1",
        "SELECT 1 FROM token_utxos WHERE txid = ?1",
        concat!("SELECT 1 FROM token_holdings WHERE tx_id = ", super::ids::tx_of!("?1")),
    ] {
        if conn.prepare_cached(sql)?.exists([&txid.0[..]])? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Keeps `p`, the transaction `txid` that block `seq` applied, after its id is checked.
///
/// Returns the bytes of its encoding.
pub fn keep(conn: &Connection, txid: &Hash32, p: &ProofTx, seq: i64) -> DbResult<usize> {
    check(p, txid)?;
    let b = kcc23::encode_tx(p);
    // The bytes under one id are always the same, so a second write only restamps the block. An
    // upsert, not a replace: the counters' delete trigger does not fire on a replace.
    conn.prepare_cached(
        "INSERT INTO prev_txs (txid, tx, created_block) VALUES (?1, ?2, ?3) \
         ON CONFLICT (txid) DO UPDATE SET created_block = excluded.created_block",
    )?
    .execute(params![&txid.0[..], &b, seq])?;
    Ok(b.len())
}

/// Undoes block `seq` after a revert: the transactions it created go.
pub fn revert(conn: &Connection, seq: i64) -> DbResult<usize> {
    Ok(conn.prepare_cached("DELETE FROM prev_txs WHERE created_block = ?1")?.execute([seq])?)
}

/// The lowest block of the reorg window, or `None` while the store holds no block.
fn window_floor(conn: &Connection) -> DbResult<Option<i64>> {
    Ok(conn.query_row("SELECT MIN(seq) FROM blocks", [], |r| r.get(0))?)
}

/// Deletes the transactions whose outputs are all spent, each spend final.
///
/// It runs in the commit of every batch, after the blocks past the reorg window are deleted. It
/// visits the outputs spent in the blocks that left the window since its last run, three range
/// reads of the tables' spent-block indexes, and deletes a visited output's transaction when none
/// of its outputs is unspent or spent inside the window.
pub fn prune(conn: &Connection) -> DbResult<usize> {
    let Some(floor) = window_floor(conn)? else { return Ok(0) };
    let from: Option<i64> = meta_get(conn, "prev_txs_floor")?.and_then(|v| v.parse().ok());
    let n = match from {
        Some(from) if from < floor => conn
            .prepare_cached(concat!(
                "DELETE FROM prev_txs WHERE txid IN (\
                   SELECT txid FROM order_utxos WHERE spent_block >= ?1 AND spent_block < ?2 \
                   UNION SELECT txid FROM token_utxos WHERE spent_block >= ?1 AND spent_block < ?2 \
                   UNION SELECT t.h FROM token_holdings h JOIN txs t ON t.id = h.tx_id WHERE h.spent_block >= ?1 AND h.spent_block < ?2) \
                 AND NOT EXISTS (SELECT 1 FROM order_utxos u WHERE u.txid = prev_txs.txid AND (u.spent_block IS NULL OR u.spent_block >= ?2)) \
                 AND NOT EXISTS (SELECT 1 FROM token_utxos u WHERE u.txid = prev_txs.txid AND (u.spent_block IS NULL OR u.spent_block >= ?2)) \
                 AND NOT EXISTS (SELECT 1 FROM token_holdings h WHERE h.tx_id = ",
                super::ids::tx_of!("prev_txs.txid"),
                " AND (h.spent_block IS NULL OR h.spent_block >= ?2))"
            ))?
            .execute(params![from, floor])?,
        _ => 0,
    };
    if from != Some(floor) {
        meta_set(conn, "prev_txs_floor", &floor.to_string())?;
    }
    Ok(n)
}

/// Starts keeping transactions in a store that has not: it records where (`meta.prev_txs_since_daa`,
/// the cursor's DAA score) and the window floor [`prune`] starts at. It does nothing once done.
pub fn ensure(conn: &Connection) -> DbResult<bool> {
    if meta_get(conn, "prev_txs_since_daa")?.is_some() {
        return Ok(false);
    }
    let since = super::book::cursor_daa(conn)?;
    meta_set(conn, "prev_txs_since_daa", &since.to_string())?;
    if let Some(floor) = window_floor(conn)? {
        meta_set(conn, "prev_txs_floor", &floor.to_string())?;
    }
    Ok(true)
}

/// Why a transaction is not served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// The store tracks no output of it.
    Unknown,
    /// The store tracks an output of it, unspent or spent inside the reorg window, but holds no
    /// copy it can serve. It was created before the store kept transactions, the record that
    /// created it did not carry it (an operator import, a replay of an earlier log), its id did
    /// not recompute, or its stored row does not decode.
    NotKept,
    /// Every output of it the store tracked is spent, and each spend is final.
    Spent,
}

impl Missing {
    /// The machine-readable code.
    pub fn code(self) -> &'static str {
        match self {
            Missing::Unknown => "not_found",
            Missing::NotKept => "not_kept",
            Missing::Spent => "spent",
        }
    }

    /// The message a client can show.
    pub fn message(self) -> &'static str {
        match self {
            Missing::Unknown => "this index tracks no output of this transaction",
            Missing::NotKept => "this index tracks an output of this transaction but keeps no copy of the transaction",
            Missing::Spent => "every output of this transaction that this index tracked is spent",
        }
    }
}

/// A transaction as the store has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The stored fields.
    Kept(ProofTx),
    /// Why there are none.
    Missing(Missing),
}

/// Why `txid` is not kept: a primary-key range read of each tracked table.
fn missing(conn: &Connection, txid: &Hash32) -> DbResult<Missing> {
    let floor = window_floor(conn)?.unwrap_or(i64::MAX);
    let mut tracked = false;
    for sql in [
        "SELECT MAX(spent_block IS NULL OR spent_block >= ?2), COUNT(*) FROM order_utxos WHERE txid = ?1",
        "SELECT MAX(spent_block IS NULL OR spent_block >= ?2), COUNT(*) FROM token_utxos WHERE txid = ?1",
        concat!(
            "SELECT MAX(spent_block IS NULL OR spent_block >= ?2), COUNT(*) FROM token_holdings WHERE tx_id = ",
            super::ids::tx_of!("?1")
        ),
    ] {
        let (live, n): (Option<bool>, i64) =
            conn.prepare_cached(sql)?.query_row(params![&txid.0[..], floor], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if live == Some(true) {
            return Ok(Missing::NotKept);
        }
        tracked |= n > 0;
    }
    Ok(if tracked { Missing::Spent } else { Missing::Unknown })
}

/// The stored transaction `txid`, or why there is none.
pub fn get(conn: &Connection, txid: &Hash32) -> DbResult<Lookup> {
    let row: Option<Vec<u8>> =
        conn.prepare_cached("SELECT tx FROM prev_txs WHERE txid = ?1")?.query_row([&txid.0[..]], |r| r.get(0)).optional()?;
    match row.as_deref().map(|b| decode(txid, b)) {
        Some(Some(p)) => Ok(Lookup::Kept(p)),
        Some(None) => Ok(Lookup::Missing(Missing::NotKept)),
        None => Ok(Lookup::Missing(missing(conn, txid)?)),
    }
}

/// A stored row, decoded. `None`, with a warning, for a row that does not decode: it is answered
/// as not kept, so one bad row fails neither its own read nor a batch that names it.
fn decode(txid: &Hash32, b: &[u8]) -> Option<ProofTx> {
    match kcc23::decode_tx(b) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(%txid, error = %e.0, "a stored previous transaction does not decode: answered as not kept");
            None
        }
    }
}

/// One id of a batch read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchItem {
    /// The stored fields.
    Kept(ProofTx),
    /// Why there are none.
    Missing(Missing),
    /// Kept, but past the answer's size ([`MAX_BATCH_BYTES`]): ask again.
    Deferred,
}

/// The stored transactions of `ids` (at most [`MAX_BATCH`], distinct), in their order.
///
/// Once the stored bytes returned reach [`MAX_BATCH_BYTES`], a further kept one is
/// [`BatchItem::Deferred`].
pub fn get_many(conn: &Connection, ids: &[Hash32]) -> DbResult<Vec<(Hash32, BatchItem)>> {
    let mut out = Vec::with_capacity(ids.len());
    let mut bytes = 0usize;
    for id in ids.iter().take(MAX_BATCH) {
        // Past the answer's size only the row's presence is read, never its bytes.
        let row: Option<Option<Vec<u8>>> = conn
            .prepare_cached("SELECT CASE WHEN ?2 THEN NULL ELSE tx END FROM prev_txs WHERE txid = ?1")?
            .query_row(params![&id.0[..], bytes >= MAX_BATCH_BYTES], |r| r.get(0))
            .optional()?;
        let item = match row {
            Some(None) => BatchItem::Deferred,
            Some(Some(b)) => match decode(id, &b) {
                Some(p) => {
                    bytes += b.len();
                    BatchItem::Kept(p)
                }
                None => BatchItem::Missing(Missing::NotKept),
            },
            None => BatchItem::Missing(missing(conn, id)?),
        };
        out.push((*id, item));
    }
    Ok(out)
}

/// The transactions kept and the bytes of their encoding (`counters`).
pub fn totals(conn: &Connection) -> DbResult<(i64, i64)> {
    let get = |name: &str| -> DbResult<i64> {
        Ok(conn.prepare_cached("SELECT n FROM counters WHERE name = ?1")?.query_row([name], |r| r.get(0)).optional()?.unwrap_or(0))
    };
    Ok((get("prev_txs")?, get("prev_tx_bytes")?))
}
