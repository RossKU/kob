//! The order-book state machine of the indexer.
//!
//! It turns extracted transaction records into order, UTXO, token and event rows, for every
//! protocol v3 order kind in both token families. Quantities are in token base units, and prices
//! are per whole token.
//!
//! Live placements require a pinned template. Log replay can also reconstruct the preceding
//! plain bid under its original hash, which keeps it out of the active book.
//!
//! Arms, trailing ratchets and triggered fills read their trigger evidence from a plain resting
//! `KobAsk` or `KobBid` filled in the same transaction. A pair conditional reads two such fills,
//! one of each token, or a resting `KobPair` of its pair. The event records which one it used in
//! `detail.evidence`.
//!
//! # Pair orders
//!
//! Pair orders are `KobPair`, `KobCondPair` and `KobIfdPair`. Base token A is in `token_cov_id`
//! and quote token B in `quote_cov_id`. There is one custody row per custody of the state, each in
//! its own token, and strays of either token are the order's own.
//!
//! A pair fill's event has no price, because prices come only from KAS-book fills. Its pair fields
//! are in `detail.pair`. Its volume is a `pair_fills` row with the counterparty (`route`,
//! `netting` or `inventory`, see [`pair_counterparty`]).
//!
//! # Hostile chain content
//!
//! These rules keep the processor safe against it:
//! - Malformed or lying transactions never abort a batch, because a stalled follower would be a
//!   DoS. They are recorded in `rejects` or ignored, and only database errors propagate.
//! - A live order exists only if `kob_protocol::payload::recover_orders` accepts its placement record.
//!   The P2SH rebuilt from the pinned template and the state must equal the output. The output
//!   must be a fresh covenant whose id is the consensus genesis id of a group that is this output
//!   alone. On the ask side the custody output must be exactly `amountLeft` base units owned by
//!   that id. The payload is never trusted.
//! - Later spends are classified from the signature script of the input. Its revealed redeem
//!   script hashes to the spent output, which is checked at extraction, and it must match a pinned
//!   template. Otherwise the spend is recorded as `unknown` and the lineage is closed
//!   conservatively.
//! - Continuations are derived by splicing the mutable windows
//!   (`kob_protocol::state::mutable_windows`) and checking the P2SH against the output. A state is
//!   stored only when it is proven.
//! - Everything mutable is stamped with the chain block that produced it, see `schema.sql`, so a
//!   reorg is an exact revert.

use super::db::{DbError, DbResult};
use super::delivery::{self, ROLE_BOUGHT};
use super::ids::{id_of, intern, intern_program, intern_tx, lookup_tx, order_of, program_name, role_code, tx_of};
use super::packed::{sql_genesis, sql_order_ids, sql_order_ids_more, sql_ustate};
use super::record::{Extractor, Reveal, TxRecord};
use super::recordlog::LogOp;
use super::status::FillNotice;
use crate::hex::Hash32;
use crate::model::{self, Mutable, Nb};
use crate::rpc::types::{ChainBlockHeader, Tx};
use crate::script::{p2sh_spk, spk_bytes};
use crate::tokens::{ListingInput, ListingRules, TokenAllowlist};
use kob_protocol::artifacts::{template, TemplateId};
use kob_protocol::family::Family;
use kob_protocol::payload::{self, Record};
use kob_protocol::state::{rpt_until, AnyState, BidState, Booking, IfdAskState, IfdBidState, IfdPairState, PairEvidence};
use kob_protocol::tx::{CovenantJson, TxInputJson, TxJson, TxOutputJson, UtxoJson};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// What a batch changed, for the change feed and metrics.
#[derive(Debug, Default, Clone)]
pub struct Delta {
    /// Orders the batch changed.
    pub orders: BTreeSet<Hash32>,
    /// Tokens whose books or holdings the batch changed.
    pub tokens: BTreeSet<Hash32>,
    /// The fills of the batch.
    pub fills: Vec<FillNotice>,
    /// Transactions of the batch that touched KOB state.
    pub relevant_txs: u64,
    /// Orders created by the batch.
    pub new_orders: u64,
    /// Transactions recorded as rejects.
    pub rejects: u64,
    /// A placement announced a release newer than this build and the stored sightings changed.
    ///
    /// See `super::release`.
    pub release_noticed: bool,
}

// Live extraction can run without precomputation. Only a record log carries historical placements.
enum Source<'a> {
    Live(Option<&'a super::record::PreTx>),
    Replay(&'a TxRecord),
}

/// The rules and token allowlist that decide what the indexer stores and lists.
pub struct Processor {
    /// The token allowlist.
    pub tokens: Arc<TokenAllowlist>,
    /// The listing rules.
    pub rules: ListingRules,
}

impl Processor {
    /// Whether the operator's own jobs, such as maintenance merges and sales, may touch `token`.
    ///
    /// A token qualifies when it is allowlisted. When the allowlist is not required, as in open
    /// listing, it also qualifies when an order trades it. Holdings are tracked for every token of
    /// a pinned program, so anyone can send the operator a token, but only these tokens are worth
    /// the operator's fees.
    pub fn operator_token(&self, conn: &Connection, token: &Hash32) -> DbResult<bool> {
        Ok(self.tokens.get(token).is_some()
            || ((!self.rules.require_allowlist || self.tokens.is_open()) && super::record::token_known(conn, token)?))
    }
}

/// A DAA score or time stamp as SQLite stores it: a node value above `i64::MAX` is `i64::MAX`.
///
/// The node supplies them. A plain `as i64` wraps such a value to a negative one, which reads as
/// long past (a block that the pruning drops at once, an order that expired before it was made).
pub(crate) fn sql_int(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// The chain block being applied.
pub struct BlockCtx<'a> {
    /// The header of the chain block.
    pub header: &'a ChainBlockHeader,
    /// The sequence number of the block's row.
    pub seq: i64,
}

impl<'a> BlockCtx<'a> {
    /// Stamps a row for the block.
    ///
    /// Every applied block gets one. The writer prunes the rows older than the reorg window.
    pub fn new(conn: &Connection, header: &'a ChainBlockHeader) -> DbResult<Self> {
        conn.prepare_cached("INSERT INTO blocks (hash, daa) VALUES (?1, ?2)")?
            .execute(params![&header.hash.0[..], sql_int(header.daa_score)])?;
        Ok(BlockCtx { header, seq: conn.last_insert_rowid() })
    }
}

fn hash_at(row: &Row<'_>, i: usize) -> rusqlite::Result<Hash32> {
    let b: Vec<u8> = row.get(i)?;
    Hash32::from_slice(&b).ok_or(rusqlite::Error::InvalidColumnType(i, "hash".into(), rusqlite::types::Type::Blob))
}

fn opt_hash_at(row: &Row<'_>, i: usize) -> rusqlite::Result<Option<Hash32>> {
    let b: Option<Vec<u8>> = row.get(i)?;
    Ok(b.and_then(|b| Hash32::from_slice(&b)))
}

/// Runs protocol arithmetic on chain-supplied values and returns `None` if it panics.
///
/// A hostile order can make the arithmetic overflow or divide by zero, which must never take the
/// indexer down.
pub fn guarded<T>(f: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok()
}

#[derive(Debug, Clone)]
struct OrderRow {
    template: TemplateId,
    side: u8,
    price: Option<i64>,
    token: Option<Hash32>,
    tif: Option<i64>,
    listed: bool,
    /// For pair orders, the quote token B. `token` is the base token A.
    quote: Option<Hash32>,
}

fn load_order(conn: &Connection, cov: &Hash32) -> DbResult<Option<OrderRow>> {
    let r = conn
        .prepare_cached(
            "SELECT o.contract, o.side, o.price, tk.h, o.tif, o.listed, qt.h FROM orders o LEFT JOIN ids tk ON tk.id = o.token_id \
             LEFT JOIN ids qt ON qt.id = o.quote_id WHERE o.covenant_id = ?1",
        )?
        .query_row([&cov.0[..]], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
                opt_hash_at(r, 3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, i64>(5)?,
                opt_hash_at(r, 6)?,
            ))
        })
        .optional()?;
    Ok(r.and_then(|(name, side, price, token, tif, listed, quote)| {
        Some(OrderRow { template: TemplateId::from_name(&name)?, side: side as u8, price, token, tif, listed: listed != 0, quote })
    }))
}

#[derive(Debug, Clone)]
struct UtxoRow {
    covenant_id: Hash32,
    value: i64,
    /// Whether the store knows the state of this output.
    proven: bool,
}

/// The `reason` of the closing event of an order spent on a user lane (R9-K).
pub const LANE_END_REASON: &str = "spent_on_other_lane";

fn load_order_utxo(conn: &Connection, txid: &Hash32, idx: u32) -> DbResult<Option<UtxoRow>> {
    Ok(conn
        .prepare_cached("SELECT o.covenant_id, u.value, u.state IS NOT NULL FROM order_utxos u JOIN orders o ON o.id = u.order_id WHERE u.txid = ?1 AND u.idx = ?2 AND u.spent_block IS NULL")?
        .query_row(params![&txid.0[..], idx], |r| Ok(UtxoRow { covenant_id: hash_at(r, 0)?, value: r.get(1)?, proven: r.get(2)? }))
        .optional()?)
}

/// Whether the maker's cancel continued the order with an output that proves no state of it: a `cancel` event that did not
/// close it.
///
/// A `cancel` constrains no output, so the script behind the order's id can be that of any state from there on: of another
/// token, scale or amount.
fn left_unproven(conn: &Connection, cov: &Hash32) -> DbResult<bool> {
    Ok(conn.prepare_cached(LEFT_UNPROVEN_SQL)?.exists([&cov.0[..]])?)
}

/// Whether `st` is of the template, the maker, the tokens and the terms in the store's row of the order `cov`, which the
/// books show.
///
/// Every entry but `cancel` keeps them, so a state with others is one that a maker's cancel put behind the id. The price of
/// a curve is not compared: its fills move it.
fn has_stored_terms(conn: &Connection, cov: &Hash32, st: &AnyState) -> DbResult<bool> {
    let t = model::terms_of(st);
    let blob = |h: [u8; 32]| h.to_vec();
    let price = t.price.filter(|_| st.template_id() != TemplateId::KobCurveAsk);
    let reserve = match st {
        AnyState::KobBid(b) | AnyState::KobBidKron(b) => Some(b.reserve),
        _ => None,
    };
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM orders o JOIN ids mk ON mk.id = o.maker_id JOIN ids tk ON tk.id = o.token_id \
             JOIN ids k ON k.id = o.template_id LEFT JOIN ids tp ON tp.id = o.token_tpl_id LEFT JOIN ids ex ON ex.id = o.ext_id LEFT JOIN ids qt ON qt.id = o.quote_id \
             WHERE o.covenant_id = ?1 AND mk.h = ?2 AND (?3 IS NULL OR tk.h = ?3) AND tp.h IS ?4 AND (?5 IS NULL OR ex.h IS NULL OR ex.h = ?5) \
             AND qt.h IS ?6 AND o.scale = ?7 AND o.min_fill = ?8 AND (?9 IS NULL OR o.price IS NULL OR o.price = ?9) AND o.tip = ?10 \
             AND o.tif IS ?11 AND o.expiry_daa = ?12 AND o.active_from = ?13 AND o.reserve IS ?14 AND k.h = ?15",
        )?
        .exists(params![
            &cov.0[..],
            blob(st.maker()),
            (!model::is_unbound(st)).then(|| blob(st.token_cov_id())),
            st.token_tpl_hash().map(blob),
            model::extension_of(st).map(blob),
            st.pair_tokens().map(|p| blob(p.b.cov_id)),
            t.scale,
            t.min_fill,
            price,
            t.tip,
            t.tif,
            t.expiry_daa,
            t.active_from,
            reserve,
            &template(st.template_id()).hash[..],
        ])?)
}

/// Whether the order `cov` is of a template this build pins, every one of which refuses a KIP-21
/// user lane in every entry (`docs/spec/indexer-lanes.md`).
pub(crate) fn order_pins_native_lane(conn: &Connection, cov: &Hash32) -> DbResult<bool> {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let sql = SQL.get_or_init(|| format!("SELECT {} FROM orders o WHERE o.covenant_id = ?1", super::reads::pinned_template()));
    Ok(conn.prepare_cached(sql)?.query_row([&cov.0[..]], |r| r.get::<_, bool>(0)).optional()?.unwrap_or(false))
}

/// The order whose live custody or bought-custody `txid:idx` is, when that order has a live
/// output.
///
/// Such an output has borrowing disabled ([`is_exact_custody`], [`delivery::is_bought_custody`]),
/// so its token program releases it only next to an input of the order's covenant (KCC-20 owner
/// scheme 4, KRON holder type 2). While the order has a live output, that input is the order's.
fn live_custody_owner(conn: &Connection, txid: &Hash32, idx: u32) -> DbResult<Option<Hash32>> {
    let row = conn
        .prepare_cached(concat!(
            "SELECT o.covenant_id FROM token_utxos t JOIN orders o ON o.id = t.order_id \
             WHERE t.txid = ?1 AND t.idx = ?2 AND t.spent_block IS NULL AND t.role IN ('custody', ?3) \
             AND EXISTS (SELECT 1 FROM order_utxos u WHERE u.order_id = o.id AND u.spent_block IS NULL) \
             UNION ALL SELECT o.covenant_id FROM token_holdings h JOIN ids w ON w.id = h.owner_id JOIN orders o ON o.covenant_id = w.h \
             WHERE h.tx_id = ",
            tx_of!("?1"),
            " AND h.idx = ?2 AND h.spent_block IS NULL AND h.role_code IN (?4, ?5) \
             AND EXISTS (SELECT 1 FROM order_utxos u WHERE u.order_id = o.id AND u.spent_block IS NULL) LIMIT 1"
        ))?
        .query_row(params![&txid.0[..], idx, ROLE_BOUGHT, role_code("custody"), role_code(ROLE_BOUGHT)], |r| hash_at(r, 0))
        .optional()?;
    Ok(row)
}

/// Why the user-lane transaction `rec` cannot exist on chain, if it cannot.
///
/// - It spends an output of an order whose template pins the native lane.
/// - It spends the live custody or bought-custody of an order without that order's live output.
///
/// The node that served it made it up. Strays and key-owned holdings are not checked: a stray may
/// allow borrowing, which spends it without its owner, and a key's spend needs only the key.
fn cannot_exist_on_other_lane(conn: &Connection, rec: &TxRecord) -> DbResult<Option<&'static str>> {
    let mut orders = HashSet::new();
    for inp in &rec.inputs {
        if let Some(u) = load_order_utxo(conn, &inp.txid, inp.index)? {
            if order_pins_native_lane(conn, &u.covenant_id)? {
                return Ok(Some("it spends an order whose template pins the native lane"));
            }
            orders.insert(u.covenant_id);
        }
    }
    for inp in &rec.inputs {
        if live_custody_owner(conn, &inp.txid, inp.index)?.is_some_and(|owner| !orders.contains(&owner)) {
            return Ok(Some("it spends an order's custody without the order's output"));
        }
    }
    Ok(None)
}

/// The user-lane transactions ignored since the process started because they cannot exist on chain.
static IMPOSSIBLE_OTHER_LANE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The user-lane transactions ignored since the process started because they cannot exist on chain
/// ([`cannot_exist_on_other_lane`]). `/v1/health` reports it: above 0, the chain authority served
/// what no chain holds, or an order template accepts a user lane after all.
pub fn impossible_other_lane_total() -> u64 {
    IMPOSSIBLE_OTHER_LANE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Counts a user-lane transaction ignored because it cannot exist on chain
/// ([`cannot_exist_on_other_lane`]) and logs, at most once a minute, the count since the last line.
fn note_impossible_other_lane(txid: &Hash32, why: &str) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static IGNORED: AtomicU64 = AtomicU64::new(0);
    static LOGGED_AT: AtomicU64 = AtomicU64::new(0);
    IMPOSSIBLE_OTHER_LANE.fetch_add(1, Relaxed);
    IGNORED.fetch_add(1, Relaxed);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let last = LOGGED_AT.load(Relaxed);
    if now >= last.saturating_add(60) && LOGGED_AT.compare_exchange(last, now, Relaxed, Relaxed).is_ok() {
        tracing::warn!(
            ignored = IGNORED.swap(0, Relaxed),
            last = %txid,
            reason = why,
            "user-lane transactions that cannot exist on chain were ignored: the chain authority served them"
        );
    }
}

/// Marks the holding `txid:idx` spent by transaction `by` in block `seq`, if it is a live one.
///
/// The spending transaction's id is interned only when a holding is spent by it, so `txs` holds no
/// id that no holding names (`ids::intern_tx`).
fn spend_holding(conn: &Connection, seq: i64, by: &Hash32, txid: &Hash32, idx: u32) -> DbResult<()> {
    let Some(tx) = lookup_tx(conn, &txid.0)? else { return Ok(()) };
    let live = conn
        .prepare_cached("SELECT 1 FROM token_holdings WHERE tx_id = ?1 AND idx = ?2 AND spent_block IS NULL")?
        .exists(params![tx, idx])?;
    if live {
        conn.prepare_cached(
            "UPDATE token_holdings SET spent_block = ?1, spent_tx_id = ?2 WHERE tx_id = ?3 AND idx = ?4 AND spent_block IS NULL",
        )?
        .execute(params![seq, intern_tx(conn, &by.0)?, tx, idx])?;
    }
    Ok(())
}

/// Deletes the holding row of `txid:idx`, if there is one.
fn delete_holding(conn: &Connection, txid: &Hash32, idx: u32) -> DbResult<()> {
    conn.prepare_cached(concat!("DELETE FROM token_holdings WHERE tx_id = ", tx_of!("?1"), " AND idx = ?2"))?
        .execute(params![&txid.0[..], idx])?;
    Ok(())
}

/// Whether the order with covenant id `cov` is stored.
pub fn order_exists(conn: &Connection, cov: &Hash32) -> DbResult<bool> {
    super::record::order_known(conn, cov)
}

/// Whether the order already has a live custody row. A second one never becomes custody.
fn has_live_custody(conn: &Connection, cov: &Hash32) -> DbResult<bool> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT 1 FROM token_utxos WHERE order_id = ",
            order_of!("?1"),
            " AND role = 'custody' AND spent_block IS NULL LIMIT 1"
        ))?
        .exists([&cov.0[..]])?)
}

/// Whether the order has a live token row of `role` (any token).
fn has_live_role(conn: &Connection, cov: &Hash32, role: &str) -> DbResult<bool> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT 1 FROM token_utxos WHERE order_id = ",
            order_of!("?1"),
            " AND role = ?2 AND spent_block IS NULL LIMIT 1"
        ))?
        .exists(params![&cov.0[..], role])?)
}

/// Whether transaction `txid` spent a stray of order `cov` of `token`, that is a look-alike named
/// in place of the order's custody.
fn spent_stray_of(conn: &Connection, txid: &Hash32, cov: &Hash32, token: &Hash32) -> DbResult<bool> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT 1 FROM token_utxos WHERE order_id = ",
            order_of!("?1"),
            " AND token_id = ",
            id_of!("?2"),
            " AND role = 'stray' AND spent_txid = ?3 LIMIT 1"
        ))?
        .exists(params![&cov.0[..], &token.0[..], &txid.0[..]])?)
}

/// The reject reason that records a demotion: `demoted:<role>:<txid hex>:<idx>`.
const DEMOTED: &str = "demoted:";

/// Makes every live `role` row of order `cov` of `token` that an earlier
/// transaction created a stray, and records each in `rejects` so that `revert_block` gives
/// the role back. Returns whether a row of this transaction may take the role: none of its rows
/// has it yet.
fn demote_role(
    conn: &Connection,
    seq: i64,
    txid: &Hash32,
    cov: &Hash32,
    token: &Hash32,
    role: &str,
    delta: &mut Delta,
) -> DbResult<bool> {
    let rows: Vec<(Vec<u8>, i64)> = conn
        .prepare_cached(concat!(
            "SELECT txid, idx FROM token_utxos WHERE order_id = ",
            order_of!("?1"),
            " AND token_id = ",
            id_of!("?3"),
            " AND role = ?2 AND spent_block IS NULL"
        ))?
        .query_map(params![&cov.0[..], role, &token.0[..]], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    if rows.iter().any(|(t, _)| t[..] == txid.0[..]) {
        return Ok(false);
    }
    for (t, idx) in rows {
        conn.prepare_cached("UPDATE token_utxos SET role = 'stray' WHERE txid = ?1 AND idx = ?2")?.execute(params![&t[..], idx])?;
        conn.prepare_cached("INSERT INTO rejects (block_seq, txid, reason) VALUES (?1, ?2, ?3)")?.execute(params![
            seq,
            &txid.0[..],
            format!("{DEMOTED}{role}:{}:{idx}", crate::hex::encode(&t))
        ])?;
        delta.rejects += 1;
    }
    Ok(true)
}

/// Gives back the roles that block `seq` demoted (`demote_role`).
fn restore_demoted(conn: &Connection, seq: i64) -> DbResult<usize> {
    let reasons: Vec<String> = conn
        .prepare_cached("SELECT reason FROM rejects WHERE block_seq = ?1 AND reason LIKE 'demoted:%'")?
        .query_map([seq], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut n = 0;
    for r in reasons {
        let mut it = r[DEMOTED.len()..].splitn(3, ':');
        let (Some(role), Some(t), Some(idx)) = (it.next(), it.next(), it.next()) else { continue };
        let (Ok(t), Ok(idx)) = (crate::hex::decode(t), idx.parse::<i64>()) else { continue };
        n += conn
            .prepare_cached("UPDATE token_utxos SET role = ?1 WHERE txid = ?2 AND idx = ?3 AND role = 'stray'")?
            .execute(params![role, &t[..], idx])?;
    }
    Ok(n)
}

/// Whether the order already has a live custody row of `token`.
///
/// A pair order holds at most one custody per token.
fn has_live_custody_of(conn: &Connection, cov: &Hash32, token: &Hash32) -> DbResult<bool> {
    Ok(conn
        .prepare_cached(concat!(
            "SELECT 1 FROM token_utxos WHERE order_id = ",
            order_of!("?1"),
            " AND token_id = ",
            id_of!("?2"),
            " AND role = 'custody' AND spent_block IS NULL LIMIT 1"
        ))?
        .exists(params![&cov.0[..], &token.0[..]])?)
}

/// The extension commitments that a pair order's custody of `token` may carry.
///
/// They are:
/// - The ones its custodies of that token carried so far. A rest keeps the extension commitment
///   of the custody it continues.
/// - The one the state names for new outputs of that token, as `aExt` or `bExt` of `KobIfdPair`
///   for the new custody of a merge.
/// - The one the order row stores, which is the first custody part of the placement record, or
///   the entry token of an exit.
fn pair_custody_exts(conn: &Connection, cov: &Hash32, token: &Hash32, state: &AnyState) -> DbResult<Vec<[u8; 32]>> {
    let mut v = vec![];
    let mut st = conn.prepare_cached(concat!(
        "SELECT ",
        program_name!("h.program_id"),
        ", kob_hstate(h.state, h.family, w.h, h.owner_kind, h.amount) FROM token_holdings h JOIN ids w ON w.id = h.owner_id \
             WHERE h.owner_id = ",
        id_of!("?1"),
        " AND h.token_id = ",
        id_of!("?2"),
        " AND h.role_code = 1 ORDER BY h.created_block DESC, h.idx DESC LIMIT 4"
    ))?;
    let rows = st.query_map(params![&cov.0[..], &token.0[..]], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
    for r in rows {
        let (program, bytes) = r?;
        let Some(tpl) = TemplateId::from_name(&program).filter(|t| t.is_token()) else { continue };
        if let Ok(ts) = kob_protocol::state::TokenState::decode_with(kob_protocol::artifacts::token_template(tpl), &bytes) {
            v.push(ts.extension());
        }
    }
    if let AnyState::KobIfdPair(s) = state {
        if token.0 == s.a_cov_id {
            v.push(s.a_ext);
        }
        if token.0 == s.b_cov_id {
            v.push(s.b_ext);
        }
    }
    if let Some(e) = order_ext_commit(conn, cov)? {
        v.push(e);
    }
    Ok(v)
}

/// [`is_exact_custody`] of a pair order.
///
/// The token output must be exactly one of the custodies that the CURRENT state of the order
/// requires, with that token and the exact amount ([`AnyState::custodies`]). It must be plain,
/// covenant-owned by the order id, and of the family of that token. A KCC-20 output must also carry
/// an extension commitment that the order's custody of that token may carry
/// ([`pair_custody_exts`]).
fn is_exact_pair_custody(
    conn: &Connection,
    cov: &Hash32,
    token: &Hash32,
    amount: i64,
    held: Option<&kob_protocol::state::TokenState>,
    state: &AnyState,
    tolerant: bool,
) -> DbResult<bool> {
    let Some(tokens) = state.pair_tokens() else { return Ok(false) };
    if crate::sanity::check(state).is_err() {
        return Ok(false);
    }
    if !state.custodies().iter().any(|(t, a)| *t == token.0 && *a == amount && *a > 0) {
        return Ok(false);
    }
    let fam = if tokens.a.cov_id == token.0 { tokens.a.family_of() } else { tokens.b.family_of() };
    let Some(held) = held else { return Ok(false) };
    if !(held.is_covenant_owned()
        && kob_protocol::build::custody_state_ok(held, tolerant)
        && held.owner() == cov.0
        && Some(held.family()) == fam)
    {
        return Ok(false);
    }
    if held.family() == Family::Kcc20 && !pair_custody_exts(conn, cov, token, state)?.contains(&held.extension()) {
        return Ok(false);
    }
    Ok(true)
}

/// Whether a token output owned by order `cov` is exactly the custody the covenant requires.
///
/// The covenant rules apply to the CURRENT state of the order. The custody holds the order's own
/// token, exactly `amountLeft` base units, and is plain: borrowing is disabled and it is
/// covenant-owned by the order id. It carries the extension commitment that the order's custody
/// carries. Orders that hold no tokens never have a custody. They are bids, exits of a sell-first
/// entry and an empty repeating entry.
fn is_exact_custody(
    conn: &Connection,
    cov: &Hash32,
    token: &Hash32,
    amount: i64,
    held: Option<&kob_protocol::state::TokenState>,
) -> DbResult<bool> {
    let row = conn
        .prepare_cached(concat!(
            "SELECT o.contract, o_tk.h, o_ex.h, o_tm.h, ",
            sql_ustate!("u", "o"),
            " FROM orders o JOIN order_utxos u ON u.order_id = o.id AND u.spent_block IS NULL",
            sql_order_ids!("o"),
            sql_order_ids_more!("o"),
            " WHERE o.covenant_id = ?1 ORDER BY u.created_block DESC, u.idx DESC LIMIT 1"
        ))?
        .query_row([&cov.0[..]], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<Vec<u8>>>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
                r.get::<_, Option<Vec<u8>>>(3)?,
                r.get::<_, Option<Vec<u8>>>(4)?,
            ))
        })
        .optional()?;
    let Some((contract, order_token, ext, template, state)) = row else { return Ok(false) };
    // The borrow setting the order's covenant requires of its custody, as the builders check it
    // (`kob_protocol::build::custody_state_ok`): a zero guard, unless the order's template ignores the
    // guard (a retired one). A guarded look-alike a taker adds ahead of the real custody is a stray (finding R10D-1).
    let tolerant = template
        .as_deref()
        .and_then(|h| <[u8; 32]>::try_from(h).ok())
        .is_some_and(|h| kob_protocol::build::template_ignores_guard(&h));
    if TemplateId::from_name(&contract).is_some_and(|t| t.is_pair()) {
        let Some(state) = super::reads::tip_state(&contract, state) else { return Ok(false) };
        return is_exact_pair_custody(conn, cov, token, amount, held, &state, tolerant);
    }
    if order_token.as_deref() != Some(&token.0[..]) {
        return Ok(false);
    }
    let Some(state) = super::reads::tip_state(&contract, state) else { return Ok(false) };
    // A state that fails the numeric gate has no custody amount at all.
    let Some(expect) = crate::sanity::custody_amount(&state).filter(|a| *a > 0) else { return Ok(false) };
    if amount != expect {
        return Ok(false);
    }
    let Some(held) = held else { return Ok(false) };
    if !(held.is_covenant_owned()
        && kob_protocol::build::custody_state_ok(held, tolerant)
        && held.owner() == cov.0
        && held.family() == state.family())
    {
        return Ok(false);
    }
    // The commitment that the covenant of the order requires of its custody. The state names it,
    // see `AnyState::custody_ext`.
    if state.family() == Family::Kcc20 && state.custody_ext(token.0).is_some_and(|e| e != held.extension()) {
        return Ok(false);
    }
    // The extension commitment the order stores. The one of an exit is its entry's, see step 3 of
    // `apply_tx`.
    if let Some(w) = ext {
        if state.family() == Family::Kcc20 && held.extension()[..] != w[..] {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The extension commitment an order stores, or `None` for an unknown order or none stored.
fn order_ext_commit(conn: &Connection, cov: &Hash32) -> DbResult<Option<[u8; 32]>> {
    let e: Option<Vec<u8>> = conn
        .prepare_cached("SELECT e.h FROM orders o JOIN ids e ON e.id = o.ext_id WHERE o.covenant_id = ?1")?
        .query_row([&cov.0[..]], |r| r.get(0))
        .optional()?;
    Ok(e.and_then(|e| <[u8; 32]>::try_from(e.as_slice()).ok()))
}

/// Everything needed to insert a new order lineage.
pub struct NewOrder {
    /// The state of the order at its genesis output.
    pub state: AnyState,
    /// The covenant id of the order.
    pub covenant_id: Hash32,
    /// Id of the transaction that created the output.
    pub txid: Hash32,
    /// Index of the output in that transaction.
    pub out_index: u32,
    /// KAS value of the output.
    pub out_value: u64,
    /// Script public key of the output.
    pub out_spk: Vec<u8>,
    /// Sequence number of the chain block that holds the output.
    pub block_seq: i64,
    /// DAA score of that chain block.
    pub daa: u64,
    /// Timestamp of that chain block.
    pub ts: u64,
    /// Position of the transaction in the chain block.
    pub tx_pos: i64,
    /// The order this one continues, for an if-done exit.
    pub parent: Option<Hash32>,
    /// For day orders, the deadline in UTC unix seconds from the placement record.
    pub deadline: Option<u64>,
    /// The token custody UTXO of an ask-side order, from the placement record or a verified import.
    ///
    /// For a pair order it is the first custody, see [`AnyState::custodies`].
    pub custody: Option<NewCustody>,
    /// The second custody of a sell-first `KobIfdPair`, its B prefund.
    pub prefund: Option<NewCustody>,
    /// The extension commitment of the custody.
    ///
    /// For ask-side kinds it is the custody part of the placement record, or the entry of an
    /// if-done exit.
    pub ext_commit: Option<[u8; 32]>,
    /// `chain` or `import`.
    pub origin: &'static str,
    /// The listing decision of the parent for an if-done exit. Otherwise the rules are evaluated.
    pub inherit_listed: Option<(bool, Option<String>)>,
}

/// A token custody UTXO of a new order.
pub struct NewCustody {
    /// Id of the transaction that created the output.
    pub txid: Hash32,
    /// Index of the output in that transaction.
    pub index: u32,
    /// KAS value of the output.
    pub value: u64,
    /// Token amount in base units.
    pub amount: i64,
    /// The token of the custody, or `None` for the token of the order.
    ///
    /// A pair order names the token of each custody, see [`custody_part_tokens`].
    pub token: Option<Hash32>,
}

/// The tokens of an order's custody parts in record order, with their program template hashes.
///
/// A KAS kind has its one token. A pair order has each custody of [`AnyState::custodies`]:
/// - The S of a `KobPair` or `KobCondPair`.
/// - The B escrow of a buy-first entry.
/// - The A custody and then the B prefund of a sell-first entry.
pub fn custody_part_tokens(s: &AnyState) -> Vec<(Hash32, Option<[u8; 32]>)> {
    match s.pair_tokens() {
        Some(t) => {
            s.custodies().iter().map(|(c, _)| (Hash32(*c), Some(if *c == t.a.cov_id { t.a.tpl_hash } else { t.b.tpl_hash }))).collect()
        }
        None => vec![(Hash32(s.token_cov_id()), s.token_tpl_hash())],
    }
}

/// The token outputs of a genesis an unbound curve `cov` could take as its custody: owned by it,
/// or of a state this indexer cannot read. The payload's order outputs are not token outputs.
fn curve_custody_candidates(rec: &TxRecord, p: &payload::Payload, cov: &Hash32) -> usize {
    let orders: HashSet<Hash32> = p
        .records
        .iter()
        .filter_map(|r| match r {
            Record::Order { output, .. } => rec.outputs.get(*output as usize).and_then(|o| o.cov).map(|c| c.1),
            _ => None,
        })
        .collect();
    rec.outputs
        .iter()
        .enumerate()
        .filter(|(_, o)| o.cov.is_some_and(|(_, c)| !orders.contains(&c)))
        .filter(|(j, _)| match rec.holds.iter().find(|h| h.out as usize == *j) {
            Some(h) => h.state.is_covenant_owned() && h.state.owner() == cov.0,
            None => true,
        })
        .count()
}

/// Whether a placement became an order.
#[derive(Debug, PartialEq, Eq)]
pub enum CreateOutcome {
    /// The order was created.
    Created,
    /// The placement was refused, with the reason.
    Rejected(String),
}

/// What an entry call did to the order, decoded from the revealed arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Fill(i64),
    Merge { k: usize, m: i64 },
    Refund,
    Cancel,
    Update,
    Unknown,
}

fn classify(entry: &str, nb: Option<Nb>) -> Act {
    match entry {
        "cancel" => Act::Cancel,
        "update" => Act::Update,
        "refund" | "close" => Act::Refund,
        "settle" | "fill" => match nb {
            Some(Nb::Zero) => Act::Refund,
            Some(Nb::Fill(n)) => Act::Fill(n),
            Some(Nb::Merge { k, m }) => Act::Merge { k, m },
            None => Act::Unknown,
        },
        _ => Act::Unknown,
    }
}

/// The `upd` flag of a pair conditional's `settle` or a pair entry's `fill`.
///
/// It is argument 11 of `settle` and argument 17 of `fill`.
///
/// 1 is an update, an arm or a trail, with nb = 0. 0 is a fill, a merge or a refund.
fn pair_upd(r: &Reveal) -> bool {
    match r.template {
        TemplateId::KobCondPair => r.int(11) == Some(1),
        TemplateId::KobIfdPair => r.int(17) == Some(1),
        _ => false,
    }
}

struct Spent {
    cov: Hash32,
    order: OrderRow,
    input_idx: usize,
    entry: Option<&'static str>,
    act: Act,
    reveal: Option<Reveal>,
    before: Option<AnyState>,
    utxo_daa: i64,
    /// The KAS of the spent order UTXO.
    value: i64,
    /// Filled by the continuation step.
    after: Option<AnyState>,
    /// A verified in-place amend continued the order (the record's day-order deadline).
    amend: Option<Option<u64>>,
    /// A verified sweep in place continued the order unchanged (SWEEP record).
    sweep: bool,
    /// The input that spends the order's live bought-custody (mode 1), when the transaction does.
    bought_in: Option<usize>,
    /// A verified claim (the maker's `cancel` that releases the bought-custody and continues the
    /// order with `bought = 0`): the base units it released.
    claim: Option<i64>,
}

impl Spent {
    /// How the fill of this spend delivered, for a delivering order whose state is proven.
    fn delivery(&self) -> Option<delivery::FillDelivery> {
        match self.act {
            Act::Fill(_) => delivery::fill_delivery(self.before.as_ref()?, self.reveal.as_ref()?),
            _ => None,
        }
    }
}

impl Processor {
    /// Live path: extracts the relevant transactions of one chain block and applies them.
    ///
    /// It returns the records to append to the log. The store keeps the transactions that create
    /// tracked outputs (`super::prev_txs`).
    pub fn extract_and_apply_block(
        &self,
        conn: &Connection,
        header: &ChainBlockHeader,
        txs: &[Tx],
        delta: &mut Delta,
    ) -> DbResult<Vec<TxRecord>> {
        self.extract_and_apply_block_pre(conn, header, txs, None, true, delta)
    }

    /// [`Processor::extract_and_apply_block`] with the precomputed pure work of the batch.
    ///
    /// See [`super::record::precompute`]. With `keep_prev_txs`, a transaction that creates an
    /// output the store tracks is kept whole (`super::prev_txs`), and its record carries it to the
    /// log when it is small enough. One whose id does not recompute from its fields is not kept
    /// and is counted; its record is applied all the same.
    pub fn extract_and_apply_block_pre(
        &self,
        conn: &Connection,
        header: &ChainBlockHeader,
        txs: &[Tx],
        pre: Option<&super::record::PreBatch>,
        keep_prev_txs: bool,
        delta: &mut Delta,
    ) -> DbResult<Vec<TxRecord>> {
        let ctx = BlockCtx::new(conn, header)?;
        let ex = Extractor { conn };
        let mut out = Vec::new();
        for (pos, tx) in txs.iter().enumerate() {
            let p = pre.and_then(|m| m.get(&tx.verbose_data.transaction_id));
            if let Some(mut rec) = ex.extract_with(tx, pos as u32, p)? {
                self.apply_tx(conn, &ctx, &rec, Source::Live(p), delta)?;
                if keep_prev_txs && super::prev_txs::creates_tracked(conn, &rec.txid)? {
                    match super::prev_txs::fields_of(tx) {
                        Ok(Some(full)) => {
                            if super::prev_txs::keep(conn, &rec.txid, &full, ctx.seq)? <= super::prev_txs::MAX_LOGGED_BYTES {
                                rec.prev_tx = Some(full);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => super::prev_txs::note_refused(&e),
                    }
                }
                // A candidate KCC-23 preparation that no genesis has bound is kept in the database
                // only. The record log is permanent, and any transaction can carry a 16 KiB
                // `0x00{..}` payload. A transaction with nothing of KOB in it is not logged at all.
                // One that is relevant to KOB for another reason, such as a token transfer or a
                // stray send, is logged without the section.
                if rec.kcc23.as_ref().is_some_and(|d| !d.is_logged()) {
                    if rec.is_declaration_only() {
                        continue;
                    }
                    rec.kcc23 = None;
                }
                delta.relevant_txs += 1;
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Replay path: applies the already extracted records of one logged chain block.
    ///
    /// With `keep_prev_txs`, the transaction a record carries is kept as the live path keeps it,
    /// when it creates an output the store tracks and its id recomputes. One whose id does not
    /// recompute is not kept and is counted.
    pub fn apply_records(
        &self,
        conn: &Connection,
        header: &ChainBlockHeader,
        recs: &[TxRecord],
        keep_prev_txs: bool,
        delta: &mut Delta,
    ) -> DbResult<()> {
        let ctx = BlockCtx::new(conn, header)?;
        for rec in recs {
            let tx = super::historical_bid::for_replay(rec);
            self.apply_tx(conn, &ctx, &tx, Source::Replay(rec), delta)?;
            if let Some(full) = rec.prev_tx.as_ref().filter(|_| keep_prev_txs) {
                if super::prev_txs::creates_tracked(conn, &rec.txid)? {
                    // As on the live path, one whose id does not recompute is not kept and the
                    // replay goes on.
                    match super::prev_txs::check(full, &rec.txid) {
                        Ok(()) => {
                            super::prev_txs::keep(conn, &rec.txid, full, ctx.seq)?;
                        }
                        Err(e) => super::prev_txs::note_refused(&e),
                    }
                }
            }
            delta.relevant_txs += 1;
        }
        Ok(())
    }

    fn apply_tx(&self, conn: &Connection, ctx: &BlockCtx<'_>, rec: &TxRecord, source: Source<'_>, delta: &mut Delta) -> DbResult<()> {
        let txid = rec.txid;
        let seq = ctx.seq;
        let daa = ctx.header.daa_score;
        // A user-lane transaction only ends what the store tracks (R9-K).
        if let Some(lane) = rec.lane {
            return self.apply_other_lane(conn, ctx, rec, lane, delta);
        }

        // Trigger evidence the transaction carries: the quotes of the plain resting `KobAsk` and
        // `KobBid` orders filled in it. A trailing `update` ratchets from one of them, see
        // `docs/spec/matcher.md` §4.
        let evidence_prices: Vec<i64> = rec.inputs.iter().filter_map(|i| evidence_touch(i.reveal.as_ref()?).map(|(_, p)| p)).collect();

        // 1. Spends of tracked outputs, and what the KOB inputs held, for the income of an executor
        // in step 8.
        let mut spent: Vec<Spent> = Vec::new();
        let mut kob_in: i128 = 0;
        let mut orphan = false;
        // A covenant input that is neither an order nor the custody or stray of an order. These are
        // the sender's own tokens, see step 8.
        let mut foreign_cov_in = false;
        // What every input held, from the outputs this store knows. It gives the network fee of a
        // record that lacks the input values of the node.
        let mut resolved_in: Option<i128> = Some(0);
        // The inputs that spend an order's bought-custody, by order.
        let mut bought_in: HashMap<Hash32, usize> = HashMap::new();
        // Covenant inputs of no order: `(input, value when known)`. A top-up's receive UTXO is one,
        // and is the maker's, not the sender's (below).
        let mut foreign_ins: Vec<(usize, Option<i64>)> = Vec::new();
        for (i, inp) in rec.inputs.iter().enumerate() {
            let known = match load_order_utxo(conn, &inp.txid, inp.index)? {
                Some(u) => Some(u.value),
                None => super::outputs::input_value(conn, &inp.txid, inp.index, daa)?,
            };
            resolved_in = resolved_in.zip(known).map(|(s, v)| s + i128::from(v));
            if let Some(u) = load_order_utxo(conn, &inp.txid, inp.index)? {
                kob_in += i128::from(u.value);
                match self.spend_order(conn, seq, rec, i, u)? {
                    Some(s) => spent.push(s),
                    None => orphan = true,
                }
            } else {
                // A custody, bought-custody or stray of an order, and its carrier.
                let owned: Option<(i64, String, Vec<u8>)> = conn
                    .prepare_cached(
                        "SELECT t.value, t.role, o.covenant_id FROM token_utxos t JOIN orders o ON o.id = t.order_id \
                         WHERE t.txid = ?1 AND t.idx = ?2 AND t.spent_block IS NULL",
                    )?
                    .query_row(params![&inp.txid.0[..], inp.index], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()?;
                let carrier = owned.as_ref().map(|o| o.0);
                if let Some((_, role, owner)) = &owned {
                    if role == ROLE_BOUGHT {
                        if let Some(h) = Hash32::from_slice(owner) {
                            bought_in.insert(h, i);
                        }
                    }
                }
                kob_in += i128::from(carrier.unwrap_or(0));
                if inp.cov.is_some() && carrier.is_none() {
                    foreign_ins.push((i, known));
                }
                conn.prepare_cached(
                    "UPDATE token_utxos SET spent_block = ?1, spent_txid = ?2 WHERE txid = ?3 AND idx = ?4 AND spent_block IS NULL",
                )?
                .execute(params![seq, &txid.0[..], &inp.txid.0[..], inp.index])?;
                spend_holding(conn, seq, &txid, &inp.txid, inp.index)?;
            }
        }
        super::outputs::record(conn, rec, seq, daa)?;
        for s in spent.iter_mut() {
            s.bought_in = bought_in.get(&s.cov).copied();
        }
        // A top-up (mode 2, form 2) builds the delivery from the maker's receive UTXO, its token
        // input `tokIn`. That input is the maker's: its KAS rides on the delivery, which the order
        // pays, and it is no token of the sender's. Any other covenant input of no order is.
        let topups: HashSet<usize> =
            spent.iter().filter_map(|s| s.delivery().filter(|d| d.form == delivery::Form::Topup).and_then(|d| d.tok_in)).collect();
        for (i, known) in foreign_ins {
            if topups.contains(&i) {
                match known {
                    Some(v) => kob_in += i128::from(v),
                    None => orphan = true,
                }
            } else {
                foreign_cov_in = true;
            }
        }
        let spent_covs: HashSet<Hash32> = spent.iter().map(|s| s.cov).collect();
        // The in-place amends and sweeps the payload announces, as AMEND and SWEEP records. Each is
        // verified against the continuation it names.
        let amends: Vec<Record> = match payload::decode(&rec.payload) {
            Ok(Some(p)) => p.records.into_iter().filter(|r| matches!(r, Record::Amend { .. } | Record::Sweep { .. })).collect(),
            _ => vec![],
        };

        // 2. Outputs: continuations. A maker's cancel continues the id only as a verified in-place
        // amend or sweep. Any other continuation of a cancel stays unproven: its state is unknown
        // and it is listed nowhere.
        let mut continued: HashSet<Hash32> = HashSet::new();
        for (j, out) in rec.outputs.iter().enumerate() {
            let Some((_, cov)) = out.cov else { continue };
            if let Some(si) = spent.iter().position(|s| s.cov == cov) {
                let after = match spent[si].act {
                    Act::Cancel => {
                        let rec = if super::historical_bid::holds(conn, &cov)? {
                            super::historical_bid::continued(rec, j, spent[si].input_idx, spent[si].before.as_ref(), &amends)
                        } else {
                            std::borrow::Cow::Borrowed(rec)
                        };
                        match self.amend_of(conn, &rec, &spent[si], j, &amends, seq, delta)? {
                            Some((st, deadline)) => {
                                spent[si].amend = Some(deadline);
                                Some(st)
                            }
                            None => match self.sweep_of(conn, &rec, &spent[si], j, &amends, seq, delta)? {
                                Some(st) => {
                                    spent[si].sweep = true;
                                    Some(st)
                                }
                                None => match self.claim_of(conn, &rec, &spent[si], j)? {
                                    Some((st, released)) => {
                                        spent[si].claim = Some(released);
                                        Some(st)
                                    }
                                    None => None,
                                },
                            },
                        }
                    }
                    Act::Fill(n)
                        if matches!(source, Source::Replay(original)
                        if super::historical_bid::is_fill(&original.inputs[spent[si].input_idx])) =>
                    {
                        super::historical_bid::continuation(spent[si].before.as_ref(), n, &out.spk)
                    }
                    _ => self.derive_after(&spent[si], out.spk.as_slice(), &evidence_prices, rec),
                };
                let state = after.as_ref().map(|a| a.encode());
                self.insert_utxo(conn, &cov, &txid, j as u32, out.value, &out.spk, state.as_deref(), seq, daa)?;
                spent[si].after = after;
                continued.insert(cov);
            }
        }

        // 3. If-done exits: a fresh covenant output that matches the exit the entry committed to.
        let mut exits: HashMap<Hash32, Hash32> = HashMap::new();
        let mut created: HashSet<Hash32> = HashSet::new();
        for s in spent.iter().filter(|s| matches!(s.act, Act::Fill(_)) && model::exit_template(s.order.template).is_some()) {
            let Some((exit_state, cov, j)) = self.derive_exit(s, rec, &spent_covs, conn)? else {
                self.record_reject(conn, seq, &txid, "ifd_exit:not_derivable", delta)?;
                continue;
            };
            let out = &rec.outputs[j];
            // The token identity of the exit is the one of its entry. A buy-first entry pays the
            // bought tokens to the custody of the exit with its own `extensionCommitment`, which
            // the covenant writes. The `KobCondBid` exit of a sell-first entry carries it in its
            // state. A pair entry's exit holds n of A when buy-first, or n of B when sell-first,
            // written with the `aExt` or `bExt` of the entry.
            //
            // It is stored like the one of a placed order, so every view of the exit has it,
            // including the custody the matcher rebuilds.
            let ext = match s.before.as_ref() {
                Some(AnyState::KobIfdPair(e)) => Some(if e.is_buy_first() { e.a_ext } else { e.b_ext }),
                b => match b.and_then(model::extension_of) {
                    Some(e) => Some(e),
                    None => order_ext_commit(conn, &s.cov)?,
                },
            };
            let outcome = self.create_order(
                conn,
                delta,
                NewOrder {
                    state: exit_state,
                    covenant_id: cov,
                    txid,
                    out_index: j as u32,
                    out_value: out.value,
                    out_spk: out.spk.clone(),
                    block_seq: seq,
                    daa,
                    ts: ctx.header.timestamp,
                    tx_pos: rec.pos as i64,
                    parent: Some(s.cov),
                    deadline: None,
                    custody: None,
                    prefund: None,
                    ext_commit: ext,
                    origin: "chain",
                    inherit_listed: Some((s.order.listed, if s.order.listed { None } else { Some("parent_unlisted".to_string()) })),
                },
            )?;
            match outcome {
                CreateOutcome::Created => {
                    exits.insert(s.cov, cov);
                    created.insert(cov);
                }
                CreateOutcome::Rejected(reason) => self.record_reject(conn, seq, &txid, &format!("ifd_exit:{reason}"), delta)?,
            }
        }

        // 4. placement records
        if !rec.payload.is_empty() {
            self.genesis_orders(conn, ctx, rec, source, delta, &mut created)?;
        }

        // 5. Token outputs owned by orders: the exact custody of the order, or a stray.
        //
        // Nothing on chain says which output of a transaction is the continuation custody. The ask
        // covenants pin ONE token output (`tokOut`) and only guard token INPUTS, so a taker can add
        // further outputs owned by the order id.
        //
        // An output is therefore the custody only if it is exactly what the covenant rules require
        // of the state of the order after this transaction. That is `amountLeft` base units of the
        // token of the order, plain, with the extension commitment of the order. The first such
        // output is the custody, and every other output with the same owner is a stray.
        //
        // A pair order holds one custody per token, see `AnyState::custodies`. A sell-first
        // `KobIfdPair` holds its A and its B prefund. Any other output of either pair token that it
        // owns is its own stray, not a foreign one.
        //
        // Kinds that hold KAS have no custody, so every token they own is a stray. They are bids,
        // exits of a sell-first entry and an empty repeating entry.
        let mut roles: HashMap<u32, String> = HashMap::new();
        for t in &rec.tok_outs {
            let Some(out) = rec.outputs.get(t.out as usize) else { continue };
            let Some((_, token)) = out.cov else { continue };
            if !order_exists(conn, &t.owner)? {
                continue;
            }
            let mut role = "stray";
            if created.contains(&t.owner) || spent_covs.contains(&t.owner) {
                let hold = rec.holds.iter().find(|h| h.out == t.out);
                let held = hold.map(|h| &h.state);
                // A fill may name an exact look-alike (a stray of the order, interchangeable by
                // design) in place of the live custody, which then stays unspent. The new exact
                // output is then the order's, and the old row, which no longer matches the order's
                // state, becomes a stray (`demote_role`, undone by a revert).
                let swapped = spent_stray_of(conn, &txid, &t.owner, &token)?;
                if is_exact_custody(conn, &t.owner, &token, t.amount, held)?
                    && (!has_live_custody_of(conn, &t.owner, &token)?
                        || swapped && demote_role(conn, seq, &txid, &t.owner, &token, "custody", delta)?)
                {
                    role = "custody";
                } else if spent.iter().any(|s| {
                    s.cov == t.owner
                        && s.after.as_ref().is_some_and(|a| delivery::is_bought_custody(a, &t.owner, &token, t.amount, hold))
                }) && (!has_live_role(conn, &t.owner, ROLE_BOUGHT)?
                    || swapped && demote_role(conn, seq, &txid, &t.owner, &token, ROLE_BOUGHT, delta)?)
                {
                    // The bought-custody of a mode-1 order that this transaction continued with
                    // `bought` > 0: the order's, never a stray.
                    role = ROLE_BOUGHT;
                }
            }
            conn.prepare_cached(concat!(
                "INSERT OR IGNORE INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa) VALUES (?1,?2,?3,",
                order_of!("?4"),
                ",?5,?6,?7,?8,?9)"
            ))?
            .execute(params![&txid.0[..], t.out, intern(conn, &token.0)?, &t.owner.0[..], t.amount, out.value as i64, role, seq, sql_int(daa)])?;
            // A placement record may already have stored this very output as the custody. Keep the
            // stored role.
            let stored: String = conn
                .prepare_cached("SELECT role FROM token_utxos WHERE txid = ?1 AND idx = ?2")?
                .query_row(params![&txid.0[..], t.out], |r| r.get(0))?;
            roles.insert(t.out, stored);
            delta.tokens.insert(token);
            delta.orders.insert(t.owner);
        }
        // 5b. Holdings: every proven token output of a pinned program, whoever owns it.
        for h in &rec.holds {
            let Some(out) = rec.outputs.get(h.out as usize) else { continue };
            let Some((_, token)) = out.cov else { continue };
            let role = roles.get(&h.out).map(|s| s.as_str()).unwrap_or("owned");
            self.insert_holding(conn, &txid, h.out, &token, h.program, &h.state, out.value, role, seq, daa)?;
            delta.tokens.insert(token);
        }

        // 6. Events. An in-place amend first takes the new terms of the order.
        for s in &spent {
            if let (Some(deadline), Some(after)) = (s.amend, &s.after) {
                let carrier = rec.outputs.iter().find(|o| o.cov.is_some_and(|(_, c)| c == s.cov)).map(|o| o.value).unwrap_or(0);
                self.apply_amend(conn, ctx, &s.cov, after, deadline, carrier)?;
            }
            let closes = !continued.contains(&s.cov);
            self.record_spend_events(conn, ctx, rec, s, closes, &exits, &spent, delta)?;
        }

        // 8. An executor's transaction: what it left to its sender and what it paid the miners.
        // See `executor_txs` and `super::income`.
        if !spent.is_empty() {
            self.executor_tx(conn, ctx, rec, &spent, kob_in, (orphan, foreign_cov_in), &continued, &created, resolved_in)?;
        }

        // 7. KCC-23: a candidate preparation, or the verified launch proofs of a genesis. See
        // `super::kcc23`.
        if let Some(d) = &rec.kcc23 {
            super::kcc23::apply(conn, seq, daa, &txid, d)?;
        }
        Ok(())
    }

    /// Stores the proven holding row of a custody that the node verified.
    ///
    /// Imports and gap adoptions use it.
    ///
    /// The node verified the custody at the script that
    /// `TokenState::custody(amount, order id, ext)` produces. The order views then carry the token
    /// state of the custody, as for a custody seen on chain. Nothing is stored without the
    /// extension commitment, or for a token program this build does not pin.
    #[allow(clippy::too_many_arguments)]
    fn custody_holding(
        &self,
        conn: &Connection,
        cov: &Hash32,
        st: &AnyState,
        c: &NewCustody,
        ext: Option<[u8; 32]>,
        seq: i64,
        daa: u64,
    ) -> DbResult<()> {
        // The token and program of the custody. A pair order names the token of each custody, and
        // its family is the family of that token.
        let (token, tpl_hash) = match c.token {
            Some(t) => (t, custody_part_tokens(st).into_iter().find(|x| x.0 == t).and_then(|x| x.1)),
            None => (Hash32(st.token_cov_id()), st.token_tpl_hash()),
        };
        let Some(tt) = tpl_hash
            .and_then(|h| kob_protocol::artifacts::token_template_by_hash(&h))
            .filter(|t| st.is_pair() || t.family == st.family())
        else {
            return Ok(());
        };
        let ext = match (tt.family, ext) {
            // A KRON token has no extension commitment.
            (Family::Kron, _) => [0; 32],
            (_, Some(e)) => e,
            _ => return Ok(()),
        };
        let ts = kob_protocol::state::TokenState::custody(tt.family, c.amount, cov.0, ext);
        delete_holding(conn, &c.txid, c.index)?;
        self.insert_holding(conn, &c.txid, c.index, &token, tt.id, &ts, c.value, "custody", seq, daa)
    }

    /// Stores a token output whose state was proven against its script public key.
    #[allow(clippy::too_many_arguments)]
    fn insert_holding(
        &self,
        conn: &Connection,
        txid: &Hash32,
        idx: u32,
        token: &Hash32,
        program: TemplateId,
        state: &kob_protocol::state::TokenState,
        value: u64,
        role: &str,
        seq: i64,
        daa: u64,
    ) -> DbResult<()> {
        let kind = match state {
            kob_protocol::state::TokenState::Kcc20(k) => k.owner_scheme,
            kob_protocol::state::TokenState::Kron(k) => k.id_type,
        };
        // The first holding under a program proves it. The orders already listed under another
        // program for the covenant id were placed before the proof existed.
        let token_id = intern(conn, &token.0)?;
        let proven_before = conn
            .prepare_cached("SELECT 1 FROM holding_programs WHERE token_id = ?1 AND program = ?2")?
            .exists(params![token_id, program.name()])?;
        // The first KCC-20 holding proves the token's extension commitment (finding C2-H1).
        let ext_first =
            matches!(state, kob_protocol::state::TokenState::Kcc20(_)) && super::reads::proven_extension(conn, &token.0)?.is_none();
        conn.prepare_cached(
            "INSERT OR IGNORE INTO token_holdings (tx_id, idx, token_id, program_id, family, owner_id, owner_kind, amount, value, state, role_code, created_block, created_daa) \
             VALUES (?1,?2,?3,?4,?5,?14,?7,?8,?9,kob_hpack(?10,?5,?6,?7,?8),?11,?12,?13)",
        )?
        .execute(params![
            intern_tx(conn, &txid.0)?,
            idx,
            token_id,
            intern_program(conn, program.name())?,
            state.family().code(),
            &state.owner()[..],
            kind,
            state.amount(),
            value as i64,
            state.encode(),
            role_code(role),
            seq,
            sql_int(daa),
            intern(conn, &state.owner()[..])?
        ])?;
        if !proven_before {
            self.unlist_conflicting(conn, token, seq)?;
            self.relist_proven(conn, token, program, seq)?;
        }
        if ext_first {
            if let Some(e) = super::reads::proven_extension(conn, &token.0)? {
                self.unlist_other_extensions(conn, token, &e, seq)?;
            }
        }
        Ok(())
    }

    /// Most orders one proof re-lists, oldest first. The rest stay out of the books until they are
    /// amended.
    const RELIST_MAX: i64 = 2_000;

    /// Relists the orders refused for a program that the chain newly proves for the token.
    ///
    /// These orders pin the newly proven program. They were refused as `token_program_conflict`
    /// while another program was the only one proved. That happens when a token has two programs,
    /// for example a KRON token upgraded from one to the other. They get the listing rules again,
    /// as of their placement. Without this, an honest order of the second program would stay out of
    /// the books for good, even though its own custody is the proof.
    ///
    /// The rows they had are kept in `order_amends`, stamped with the block, so a reorg gives them
    /// back exactly ([`revert_block`]).
    ///
    /// The carrier the rules measure is the KAS of the genesis output, `orders.genesis_value`. The
    /// archive pruning deletes the spent UTXO row, so the value of that row is used only where an
    /// order has no `genesis_value`.
    fn relist_proven(&self, conn: &Connection, token: &Hash32, program: TemplateId, seq: i64) -> DbResult<()> {
        let Some(tpl) = kob_protocol::artifacts::try_token_template(program).map(|t| t.hash.to_vec()) else { return Ok(()) };
        type Row = (Vec<u8>, String, Vec<u8>, i64, i64);
        let rows: Vec<Row> = conn
            .prepare_cached(
                concat!("SELECT o.covenant_id, o.contract, ", sql_genesis!("o"), ", o.genesis_daa, COALESCE(o.genesis_value, u.value) FROM orders o INDEXED BY orders_token_tpl                  LEFT JOIN order_utxos u ON u.txid = o.genesis_txid AND u.idx = o.genesis_out", sql_order_ids!("o"), " WHERE o.token_id = (SELECT id FROM ids WHERE h = ?1) AND o.token_tpl_id = (SELECT id FROM ids WHERE h = ?2) AND o.listed = 0 AND o.unlisted_reason = 'token_program_conflict'                  AND o.quote_id IS NULL AND COALESCE(o.genesis_value, u.value) IS NOT NULL ORDER BY o.genesis_block, o.covenant_id LIMIT ?3"),
            )?
            .query_map(params![&token.0[..], &tpl, Self::RELIST_MAX], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (cov, contract, span, daa, value) in rows {
            let Some(cov) = Hash32::from_slice(&cov) else { continue };
            let Some((listed, reason)) = self.listing_of_stored(conn, &cov, &contract, &span, daa, value)? else { continue };
            if !listed && reason.as_deref() == Some("token_program_conflict") {
                continue;
            }
            conn.prepare_cached(
                "INSERT INTO order_amends (order_id, block_seq, price, tip, tif, expiry_daa, active_from, deadline, listed, unlisted_reason, budget_rate, reserve, min_fill)                  SELECT id, ?2, price, tip, tif, expiry_daa, active_from, deadline, listed, unlisted_reason, budget_rate, reserve, min_fill FROM orders WHERE covenant_id = ?1",
            )?
            .execute(params![&cov.0[..], seq])?;
            conn.prepare_cached("UPDATE orders SET listed = ?2, unlisted_reason = ?3 WHERE covenant_id = ?1")?.execute(params![
                &cov.0[..],
                listed as i64,
                reason
            ])?;
        }
        Ok(())
    }

    /// The listing rules on a stored state of an order, with the DAA score and the KAS of its output. `None` when the state
    /// does not decode.
    fn listing_of_stored(
        &self,
        conn: &Connection,
        cov: &Hash32,
        contract: &str,
        span: &[u8],
        daa: i64,
        value: i64,
    ) -> DbResult<Option<(bool, Option<String>)>> {
        let Some(id) = TemplateId::from_name(contract) else { return Ok(None) };
        let Ok(state) = AnyState::decode(id, span) else { return Ok(None) };
        Ok(Some(match crate::sanity::check(&state) {
            Err(why) => (false, Some(why)),
            Ok(()) => self.listing(conn, &state, order_ext_commit(conn, cov)?, daa.max(0) as u64, value.max(0) as u64)?,
        }))
    }

    /// Lists the open orders of `token` again by the scale its declaration fixes. Returns how many came into the books and how
    /// many left them.
    ///
    /// A launch proof fetched from a peer can come after orders that were listed without it. An index that captured the
    /// declaration refused those at another scale (`non_standard_scale`), and listed those at the declared scale even
    /// where the program of the token has another default. So does this one from here on. The exits of an if-done entry come
    /// back with it, also when the entry itself is complete.
    ///
    /// It is an offline tool's step, not a block's, so it leaves no `order_amends` row. A reorg that takes back an amend from
    /// before it brings back the listing of that time too.
    pub fn relist_declared(&self, conn: &Connection, token: &Hash32) -> DbResult<(usize, usize)> {
        // A registry entry fixes the scale of its token, whatever is declared.
        if self.tokens.get(token).is_some() {
            return Ok((0, 0));
        }
        let Some(scale) = super::reads::open_standard_scale(conn, token, None)? else { return Ok((0, 0)) };
        let left = conn.execute(
            "UPDATE orders SET listed = 0, unlisted_reason = 'non_standard_scale' \
             WHERE token_id = (SELECT id FROM ids WHERE h = ?1) AND quote_id IS NULL AND listed = 1 AND scale > 0 AND scale != ?2 \
             AND id IN (SELECT order_id FROM order_state WHERE status IN ('open', 'partial'))",
            params![&token.0[..], scale],
        )?;
        // As of the latest amend, which was judged when it came, else as of the placement.
        // A lean store drops the output of an amend once a fill has spent it. Such an order is judged as it was placed.
        type Row = (Vec<u8>, String, Vec<u8>, i64, i64, bool);
        let rows: Vec<Row> = conn
            .prepare(concat!(
                "SELECT o.covenant_id, o.contract, COALESCE(",
                sql_ustate!("a", "o"),
                ", ",
                sql_genesis!("o"),
                "), COALESCE(a.created_daa, o.genesis_daa), COALESCE(a.value, o.genesis_value, u.value), \
                 o.id IN (SELECT order_id FROM order_state WHERE status IN ('open', 'partial')) AS live FROM orders o \
                 LEFT JOIN order_utxos u ON u.txid = o.genesis_txid AND u.idx = o.genesis_out \
                 LEFT JOIN order_utxos a ON a.order_id = o.id AND a.txid = (SELECT e.txid FROM order_events e \
                 WHERE e.order_id = o.id AND e.kind = 'amend' ORDER BY e.id DESC LIMIT 1)",
                sql_order_ids!("o"),
                " WHERE o.token_id = (SELECT id FROM ids WHERE h = ?1) AND o.quote_id IS NULL AND o.listed = 0 \
                 AND o.unlisted_reason = 'non_standard_scale' AND o.scale = ?2 AND COALESCE(o.genesis_value, u.value) IS NOT NULL \
                 AND (live OR EXISTS (SELECT 1 FROM orders x JOIN order_state s ON s.order_id = x.id WHERE x.parent = o.covenant_id \
                 AND x.unlisted_reason = 'parent_unlisted' AND s.status IN ('open', 'partial'))) \
                 ORDER BY o.genesis_block, o.covenant_id"
            ))?
            .query_map(params![&token.0[..], scale], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut came = 0;
        for (cov, contract, span, daa, value, live) in rows {
            let Some(cov) = Hash32::from_slice(&cov) else { continue };
            let Some((listed, reason)) = self.listing_of_stored(conn, &cov, &contract, &span, daa, value)? else { continue };
            conn.execute(
                "UPDATE orders SET listed = ?2, unlisted_reason = ?3 WHERE covenant_id = ?1",
                params![&cov.0[..], listed as i64, reason],
            )?;
            if listed {
                came += usize::from(live);
                came += conn
                    .prepare_cached(
                        "UPDATE orders SET listed = 1, unlisted_reason = NULL WHERE parent = ?1 AND unlisted_reason = 'parent_unlisted' \
                         AND EXISTS (SELECT 1 FROM order_state s WHERE s.order_id = orders.id AND s.status IN ('open', 'partial'))",
                    )?
                    .execute([&cov.0[..]])?;
            }
        }
        Ok((came, left))
    }

    /// Unlists the orders of `token` that pin a program its holdings do not prove.
    ///
    /// These orders were listed while nothing proved a program. A new order is refused as
    /// `token_program_conflict`, see [`Processor::listing`]. The rows they had are kept in
    /// `order_amends`, stamped with the block, so a reorg gives them back exactly
    /// ([`revert_block`]).
    fn unlist_conflicting(&self, conn: &Connection, token: &Hash32, seq: i64) -> DbResult<()> {
        let proven = proven_hashes(conn, Some(*token))?;
        if proven.is_empty() {
            return Ok(());
        }
        // The distinct programs that the listed orders of the token pin, with one index seek each.
        // See `orders_listed_tokens`.
        let mut next = conn.prepare_cached(
            "SELECT MIN(token_tpl_id) FROM orders INDEXED BY orders_listed_tokens              WHERE listed = 1 AND token_id = (SELECT id FROM ids WHERE h = ?1) AND token_tpl_id IS NOT NULL AND token_tpl_id > ?2",
        )?;
        // The programs are rows of `ids` in the order they were first seen. They are handled in the
        // order of their hashes, so the amend rows of one block get their ids in that order.
        let mut tpls: Vec<(Vec<u8>, i64)> = Vec::new();
        let mut after = 0i64;
        while let Some(tpl_id) = next.query_row(params![&token.0[..], after], |r| r.get::<_, Option<i64>>(0))? {
            after = tpl_id;
            tpls.push((super::ids::hash_of(conn, tpl_id)?, tpl_id));
        }
        tpls.sort();
        for (tpl, tpl_id) in tpls {
            if proven.iter().any(|p| p.0[..] == tpl[..]) {
                continue;
            }
            conn.prepare_cached(
                "INSERT INTO order_amends (order_id, block_seq, price, tip, tif, expiry_daa, active_from, deadline, listed, unlisted_reason, budget_rate, reserve, min_fill)                  SELECT id, ?3, price, tip, tif, expiry_daa, active_from, deadline, listed, unlisted_reason, budget_rate, reserve, min_fill                  FROM orders WHERE token_id = (SELECT id FROM ids WHERE h = ?1) AND token_tpl_id = ?2 AND listed = 1",
            )?
            .execute(params![&token.0[..], tpl_id, seq])?;
            conn.prepare_cached(
                "UPDATE orders SET listed = 0, unlisted_reason = 'token_program_conflict'                  WHERE token_id = (SELECT id FROM ids WHERE h = ?1) AND token_tpl_id = ?2 AND listed = 1",
            )?
            .execute(params![&token.0[..], tpl_id])?;
        }
        Ok(())
    }

    /// Unlists the KCC-20 orders of `token` that name an extension commitment other than `ext`,
    /// the one its first holding just proved.
    ///
    /// They were listed while nothing proved one. A new order is refused as
    /// `extension_not_proven`, see [`Processor::listing`] (finding C2-H1). The rows they had are kept in
    /// `order_amends`, stamped with the block, so a reorg gives them back exactly
    /// ([`revert_block`]). An order that names no commitment is left alone, and so is a pair
    /// order, whose `ext_id` may be its other token's: its legs are checked at placement.
    fn unlist_other_extensions(&self, conn: &Connection, token: &Hash32, ext: &[u8; 32], seq: i64) -> DbResult<()> {
        const OTHER: &str = "WHERE token_id = (SELECT id FROM ids WHERE h = ?1) AND listed = 1 AND family = 1 AND quote_id IS NULL \
             AND ext_id IS NOT NULL AND ext_id IS NOT (SELECT id FROM ids WHERE h = ?2)";
        conn.prepare_cached(&format!(
            "INSERT INTO order_amends (order_id, block_seq, price, tip, tif, expiry_daa, active_from, deadline, listed, unlisted_reason, budget_rate, reserve, min_fill) \
             SELECT id, ?3, price, tip, tif, expiry_daa, active_from, deadline, listed, unlisted_reason, budget_rate, reserve, min_fill FROM orders {OTHER}"
        ))?
        .execute(params![&token.0[..], &ext[..], seq])?;
        conn.prepare_cached(&format!("UPDATE orders SET listed = 0, unlisted_reason = 'extension_not_proven' {OTHER}"))?
            .execute(params![&token.0[..], &ext[..]])?;
        Ok(())
    }

    fn record_reject(&self, conn: &Connection, seq: i64, txid: &Hash32, reason: &str, delta: &mut Delta) -> DbResult<()> {
        conn.prepare_cached("INSERT INTO rejects (block_seq, txid, reason) VALUES (?1, ?2, ?3)")?.execute(params![
            seq,
            &txid.0[..],
            reason
        ])?;
        delta.rejects += 1;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Placement records.

    fn genesis_orders(
        &self,
        conn: &Connection,
        ctx: &BlockCtx<'_>,
        rec: &TxRecord,
        source: Source<'_>,
        delta: &mut Delta,
        created: &mut HashSet<Hash32>,
    ) -> DbResult<()> {
        let seq = ctx.seq;
        let p = match payload::decode(&rec.payload) {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(()),
            Err(_) if rec.payload == super::record::UNDECODABLE_PAYLOAD => {
                return self.record_reject(conn, seq, &rec.txid, "payload:undecodable", delta);
            }
            Err(_) if rec.payload == super::record::BAD_STATE_PAYLOAD => {
                return self.record_reject(conn, seq, &rec.txid, "payload:state_span", delta);
            }
            // a record of a store written before the stand-in, or a payload checked at apply time
            Err(kob_protocol::Error::State(e)) => {
                return self.record_reject(conn, seq, &rec.txid, &format!("payload:state_span: {e}"), delta);
            }
            Err(e) => return self.record_reject(conn, seq, &rec.txid, &format!("payload:{e}"), delta),
        };
        // The release that the placement announces, when it is newer than this build. It drives the
        // update notice, see `super::release`.
        let newer_release = payload::release_of(&p).filter(|r| r.is_newer_than_build());
        for r in &p.records {
            match r {
                Record::Order { .. } => {}
                _ => continue,
            }
            // Each record is validated on its own (`recover_orders` is all-or-nothing per payload).
            let single = match payload::encode(std::slice::from_ref(r)) {
                Ok(b) => b,
                Err(e) => {
                    self.record_reject(conn, seq, &rec.txid, &format!("payload:{e}"), delta)?;
                    continue;
                }
            };
            let cached = match source {
                Source::Live(Some(p)) => p.placements.get(&single),
                _ => None,
            };
            let checked = cached.cloned().unwrap_or_else(|| payload::recover_orders(&tx_json(rec, single)).map_err(|e| e.to_string()));
            let (recovered, historical) = match checked {
                Ok(v) => (v, None),
                Err(e) => {
                    let old = matches!(source, Source::Replay(_)).then(|| super::historical_bid::recover(rec, r)).flatten();
                    let Some(bid) = old else {
                        self.record_reject(conn, seq, &rec.txid, &format!("placement:{e}"), delta)?;
                        continue;
                    };
                    (vec![bid], Some(super::historical_bid::template().hash))
                }
            };
            for ro in recovered {
                if !model::is_order(ro.order.template_id()) {
                    self.record_reject(conn, seq, &rec.txid, "not_an_order_template", delta)?;
                    continue;
                }
                let Some(out) = rec.outputs.get(ro.output as usize) else { continue };
                let cov = Hash32(ro.covenant_id);
                // The custody parts and their tokens. A pair order has them in the order of
                // `custodies()`, each in its own token. An unbound curve's is its custody output's.
                let part_tokens = match (&ro.order, &ro.custody) {
                    (s, Some(c)) if model::is_unbound(s) => match rec.outputs.get(c.output as usize).and_then(|o| o.cov) {
                        Some((_, t)) => vec![(t, s.token_tpl_hash())],
                        None => continue,
                    },
                    (s, _) => custody_part_tokens(s),
                };
                // An unbound curve takes any custody of its genesis at its first fill: listed only
                // when that genesis holds exactly one candidate.
                let inherit = (model::is_unbound(&ro.order) && curve_custody_candidates(rec, &p, &cov) != 1)
                    .then(|| (false, Some("curve_custody_ambiguous".to_string())));
                let parts: Vec<(&payload::RecoveredCustody, Hash32, Option<[u8; 32]>)> =
                    ro.custody.iter().chain(ro.prefund.iter()).zip(part_tokens.iter()).map(|(c, (t, h))| (c, *t, *h)).collect();
                let new_custody = |c: &payload::RecoveredCustody, t: Hash32| NewCustody {
                    txid: rec.txid,
                    index: c.output,
                    value: c.value,
                    amount: c.state.amount(),
                    token: Some(t),
                };
                let custody = parts.first().map(|(c, t, _)| new_custody(c, *t));
                let prefund = parts.get(1).map(|(c, t, _)| new_custody(c, *t));
                let ext = ro.custody.as_ref().map(|c| c.state.extension());
                let maker = Hash32(ro.order.maker());
                let outcome = self.insert_order(
                    conn,
                    delta,
                    historical,
                    NewOrder {
                        state: ro.order,
                        covenant_id: cov,
                        txid: rec.txid,
                        out_index: ro.output,
                        out_value: out.value,
                        out_spk: out.spk.clone(),
                        block_seq: seq,
                        daa: ctx.header.daa_score,
                        ts: ctx.header.timestamp,
                        tx_pos: rec.pos as i64,
                        parent: None,
                        deadline: ro.deadline,
                        custody,
                        prefund,
                        ext_commit: ext,
                        origin: "chain",
                        inherit_listed: inherit,
                    },
                )?;
                match outcome {
                    CreateOutcome::Created => {
                        created.insert(cov);
                        if let Some(v) = newer_release {
                            delta.release_noticed |= super::release::note(conn, v, maker, rec.txid, ctx.header.daa_score)?;
                        }
                        // The placement record reveals the custody states. Prove each against its
                        // output before storing it.
                        for (c, token, tpl_hash) in &parts {
                            let token = *token;
                            let tpl = tpl_hash.and_then(|h| kob_protocol::artifacts::token_template_by_hash(&h));
                            let out = rec.outputs.get(c.output as usize);
                            if let (Some(tpl), Some(out)) = (tpl, out) {
                                if crate::script::parse_spk(&out.spk).as_ref() == Some(&c.state.spk_with(tpl)) {
                                    self.insert_holding(
                                        conn,
                                        &rec.txid,
                                        c.output,
                                        &token,
                                        tpl.id,
                                        &c.state,
                                        c.value,
                                        "custody",
                                        seq,
                                        ctx.header.daa_score,
                                    )?;
                                }
                            }
                        }
                    }
                    CreateOutcome::Rejected(reason) => self.record_reject(conn, seq, &rec.txid, &reason, delta)?,
                }
            }
        }
        Ok(())
    }

    /// Inserts an order lineage.
    ///
    /// Chain processing, if-done exits and recovery imports share it.
    pub fn create_order(&self, conn: &Connection, delta: &mut Delta, n: NewOrder) -> DbResult<CreateOutcome> {
        self.insert_order(conn, delta, None, n)
    }

    fn insert_order(
        &self,
        conn: &Connection,
        delta: &mut Delta,
        historical: Option<[u8; 32]>,
        n: NewOrder,
    ) -> DbResult<CreateOutcome> {
        let id = n.state.template_id();
        if !model::is_order(id) {
            return Ok(CreateOutcome::Rejected("not_an_order_template".into()));
        }
        if order_exists(conn, &n.covenant_id)? {
            return Ok(CreateOutcome::Rejected("duplicate_covenant".into()));
        }
        let state_bytes = n.state.encode();
        let terms = model::terms_of(&n.state);
        let side = model::side_of(&n.state);
        let in_book = model::in_book(id);
        // an unbound curve trades its custody's token
        let token = match (model::is_unbound(&n.state), n.custody.as_ref().and_then(|c| c.token)) {
            (true, Some(t)) => t,
            _ => Hash32(n.state.token_cov_id()),
        };
        let named = model::bound(&n.state, token.0);
        let tpl_hash = n.state.token_tpl_hash().map(Hash32);
        let ext = model::extension_of(&n.state).or(n.ext_commit);
        let (budget_rate, reserve) = match &n.state {
            AnyState::KobBid(b) | AnyState::KobBidKron(b) => (b.budget_rate(), Some(b.reserve)),
            AnyState::KobIfdBid(b) | AnyState::KobIfdBidKron(b) => (b.budget_rate(), None),
            _ => (None, None),
        };
        let price = if in_book { terms.price } else { None };
        let initial_amount = n.state.amount_left();
        // An order whose numbers the covenant would refuse or the matcher cannot survive is never
        // listed. Exits are included: they take the decision of the parent only if their own
        // numbers pass.
        let sane = crate::sanity::check(&n.state);
        let pair = n.state.pair_tokens();
        let quote = pair.map(|t| Hash32(t.b.cov_id));
        let (listed, reason) = match n.inherit_listed {
            _ if sane.is_err() => (false, sane.err()),
            Some((l, r)) => (l, r),
            None => self.listing(conn, &named, ext, n.daa, n.out_value)?,
        };
        // The maker, token, program, extension, template and quote token are rows of `ids`. The few
        // that the orders name come first, because the migration assigns them the first ids. A new
        // one is added here.
        let hash = historical.unwrap_or_else(|| template(id).hash);
        for h in [&hash[..], &n.state.maker()[..], &token.0[..]] {
            intern(conn, h)?;
        }
        for h in [tpl_hash.map(|t| t.0.to_vec()), ext.map(|e| e.to_vec()), quote.map(|q| q.0.to_vec())].into_iter().flatten() {
            intern(conn, &h)?;
        }
        conn.prepare_cached(
            "INSERT INTO orders (covenant_id, contract, template_id, family, side, maker_id, token_id, token_tpl_id, ext_id, scale, min_fill, price, tip, tif, expiry_daa, active_from, in_book, budget_rate, reserve, initial_amount, deadline, genesis_state, genesis_txid, genesis_out, genesis_block, genesis_daa, parent, listed, unlisted_reason, origin, quote_id, genesis_value)
             VALUES (?1,?2,(SELECT id FROM ids WHERE h = ?3),?4,?5,(SELECT id FROM ids WHERE h = ?6),(SELECT id FROM ids WHERE h = ?7),(SELECT id FROM ids WHERE h = ?8),(SELECT id FROM ids WHERE h = ?9),?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,kob_gpack(?22,?2,?6,?7,?8,?31),?23,?24,?25,?26,?27,?28,?29,?30,(SELECT id FROM ids WHERE h = ?31),?32)",
        )?
        .execute(params![
            &n.covenant_id.0[..],
            id.name(),
            &hash[..],
            n.state.family().code() as i64,
            side as i64,
            &n.state.maker()[..],
            &token.0[..],
            tpl_hash.map(|t| t.0.to_vec()),
            ext.map(|e| e.to_vec()),
            terms.scale,
            terms.min_fill,
            price,
            terms.tip,
            terms.tif,
            terms.expiry_daa,
            terms.active_from,
            in_book as i64,
            budget_rate,
            reserve,
            initial_amount,
            n.deadline.map(|d| d as i64),
            &state_bytes[..],
            &n.txid.0[..],
            n.out_index,
            n.block_seq,
            sql_int(n.daa),
            n.parent.map(|p| p.0.to_vec()),
            listed as i64,
            reason,
            n.origin,
            quote.map(|q| q.0.to_vec()),
            n.out_value as i64,
        ])?;
        self.insert_utxo(conn, &n.covenant_id, &n.txid, n.out_index, n.out_value, &n.out_spk, Some(&state_bytes), n.block_seq, n.daa)?;
        for c in n.custody.iter().chain(n.prefund.iter()) {
            let ctok = c.token.unwrap_or(token);
            conn.prepare_cached(concat!(
                "INSERT OR IGNORE INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa) VALUES (?1,?2,?3,",
                order_of!("?4"),
                ",?5,?6,'custody',?7,?8)"
            ))?
            .execute(params![&c.txid.0[..], c.index, intern(conn, &ctok.0)?, &n.covenant_id.0[..], c.amount, c.value as i64, n.block_seq, sql_int(n.daa)])?;
            // A chain placement proves the state of the custody from its transfer leader, in step
            // 5b. An import verified the custody script that the state below produces, so it is
            // proven the same way.
            if n.origin == "import" {
                self.custody_holding(conn, &n.covenant_id, &n.state, c, ext, n.block_seq, n.daa)?;
            }
        }
        conn.prepare_cached(concat!(
            "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, closes, detail) VALUES (",
            order_of!("?1"),
            ",?2,?3,?4,?5,?6,'create',?7,?8,?9,?10,0,kob_dpack(?11,'create'))"
        ))?
        .execute(params![
            &n.covenant_id.0[..],
            n.block_seq,
            sql_int(n.daa),
            n.ts as i64,
            &n.txid.0[..],
            n.tx_pos,
            intern(conn, &token.0)?,
            side as i64,
            initial_amount,
            price,
            json!({
                "contract": id.name(),
                "parent": n.parent.map(|p| p.to_hex()),
                "origin": n.origin,
                "deadline": n.deadline,
                "booked": model::parent_of(&n.state).is_some(),
            })
            .to_string()
        ])?;
        // Token registry event: the first sighting of this (token, program, extension) identity.
        for (tok, tpl, e) in placement_identities(&named, token, tpl_hash, ext) {
            let seen = conn
                .prepare_cached("SELECT 1 FROM token_events WHERE token_cov_id = ?1 AND tpl_hash IS ?2 AND ext_commit IS ?3")?
                .exists(params![&tok.0[..], tpl.map(|t| t.0.to_vec()), e.map(|e| e.to_vec())])?;
            if !seen {
                conn.prepare_cached(
                    "INSERT INTO token_events (token_cov_id, tpl_hash, ext_commit, kind, txid, block_seq, daa) VALUES (?1,?2,?3,'seen',?4,?5,?6)",
                )?
                .execute(params![&tok.0[..], tpl.map(|t| t.0.to_vec()), e.map(|e| e.to_vec()), &n.txid.0[..], n.block_seq, sql_int(n.daa)])?;
            }
        }
        refresh_order_state(conn, &n.covenant_id)?;
        delta.orders.insert(n.covenant_id);
        delta.tokens.insert(token);
        // A pair order is in the pair book of both its tokens, so `book:<B>` subscribers refetch
        // too.
        delta.tokens.extend(quote);
        delta.new_orders += 1;
        Ok(CreateOutcome::Created)
    }

    /// Applies the listing rules (`tokens::ListingRules`) to the state of an order.
    ///
    /// `daa` is the DAA score of its genesis, or of the block of an in-place amend. `carrier` is
    /// the KAS on its output.
    fn listing(
        &self,
        conn: &Connection,
        state: &AnyState,
        ext: Option<[u8; 32]>,
        daa: u64,
        carrier: u64,
    ) -> DbResult<(bool, Option<String>)> {
        // A pair order needs both tokens acceptable: A as the token of the order, and B as any
        // traded token, with reasons `quote_...`. Neither is measured in KAS, because a pair order
        // has no KAS quote.
        if let Some((mut ia, mut ib)) = pair_listing(state, daa, carrier) {
            ia.proven_tpls = proven_hashes(conn, ia.token_cov_id)?;
            ib.proven_tpls = proven_hashes(conn, ib.token_cov_id)?;
            // Only a KCC-20 token has an extension commitment to prove (finding R2C-M4).
            if ia.family == Some(kob_protocol::family::Family::Kcc20) {
                ia.proven_ext = proven_ext(conn, ia.token_cov_id)?;
            }
            if ib.family == Some(kob_protocol::family::Family::Kcc20) {
                ib.proven_ext = proven_ext(conn, ib.token_cov_id)?;
            }
            let r = self
                .rules
                .evaluate(&self.tokens, &ia)
                .and_then(|()| self.rules.evaluate(&self.tokens, &ib).map_err(|r| format!("quote_{r}")));
            return Ok(match r {
                Ok(()) => (true, None),
                Err(r) => (false, Some(r)),
            });
        }
        let terms = model::terms_of(state);
        // A conditional order is measured at its take-profit leg, or at its stop when it has none.
        // It has none when `tpPrice` is 0, as for a stop-market, stop-limit or trailing stop. Such
        // a stop would be worth 0 at the absent take-profit and would never list.
        let listing_price = match state {
            AnyState::KobCondAsk(c) | AnyState::KobCondAskKron(c) => Some(if c.tp_price > 0 { c.tp_price } else { c.stop_price }),
            AnyState::KobCondBid(c) | AnyState::KobCondBidKron(c) => Some(if c.tp_price > 0 { c.tp_price } else { c.stop_price }),
            _ => terms.price,
        };
        // The scale that the decimals of an open-list token fix. It comes from its KCC-23
        // declaration, else from the convention of its program. See `ListingInput`.
        let standard_scale = if self.tokens.get(&Hash32(state.token_cov_id())).is_none() {
            super::reads::open_standard_scale(conn, &Hash32(state.token_cov_id()), state.token_tpl_hash().map(Hash32).as_ref())?
        } else {
            None
        };
        let r = self.rules.evaluate(
            &self.tokens,
            &ListingInput {
                standard_scale,
                token_cov_id: Some(Hash32(state.token_cov_id())),
                token_tpl_hash: state.token_tpl_hash().map(Hash32),
                extension_commitment: ext.map(Hash32),
                family: Some(state.family()),
                scale: Some(terms.scale).filter(|s| *s > 0),
                min_fill: Some(terms.min_fill),
                // A bid has no amount. Its quantity and value are its escrow, the carrier. An if-done
                // entry is measured on what one fill can take from the KAS it holds, not on the
                // amount it states (finding R5A-1).
                amount: match (state.amount_left(), terms.price) {
                    (Some(a), Some(p)) => {
                        let t = guarded(|| super::takeable::kas_takeable(state, carrier.min(i64::MAX as u64) as i64, p))
                            .unwrap_or(Some(0));
                        Some(t.map_or(a, |t| a.min(t)))
                    }
                    (a, _) => a,
                },
                price: listing_price,
                tip: Some(terms.tip),
                // a curve has no expiry (it rests until sold out or cancelled)
                expiry_daa: state.expiry().map(|_| terms.expiry_daa),
                genesis_daa: daa,
                carrier,
                keeper_tip: listing_keeper_tip(state, carrier),
                proven_tpls: proven_hashes(conn, Some(Hash32(state.token_cov_id())))?,
                // Only a KCC-20 token has an extension commitment to prove (finding R2C-M4).
                proven_ext: if state.family() == kob_protocol::family::Family::Kcc20 {
                    proven_ext(conn, Some(Hash32(state.token_cov_id())))?
                } else {
                    None
                },
            },
        );
        Ok(match r {
            Ok(()) => (true, None),
            Err(r) => (false, Some(r)),
        })
    }

    /// The state that an in-place amend continues a maker-cancelled order with at output `j`.
    ///
    /// The result also carries the deadline of the amend.
    ///
    /// An AMEND record must name exactly this continuation, and it must verify:
    /// - [`payload::verify_amend`] accepts it against the revealed previous state. That covers the
    ///   template, the maker's `cancel`, terms that keep the custody exact, the output being the
    ///   P2SH of the new state, and its being the only output that carries the id.
    /// - The numeric gate accepts the state.
    /// - The custody of the order is still live after the transaction. An amend never moves it.
    ///
    /// A record that fails is a reject, and the continuation stays unproven: its state is unknown
    /// and it is listed nowhere.
    #[allow(clippy::too_many_arguments)]
    fn amend_of(
        &self,
        conn: &Connection,
        rec: &TxRecord,
        s: &Spent,
        j: usize,
        amends: &[Record],
        seq: i64,
        delta: &mut Delta,
    ) -> DbResult<Option<(AnyState, Option<u64>)>> {
        let named =
            |r: &&Record| matches!(r, Record::Amend { output, input, .. } if *output as usize == j && *input as usize == s.input_idx);
        let Some(r) = amends.iter().find(named) else { return Ok(None) };
        let Some(before) = &s.before else {
            self.record_reject(conn, seq, &rec.txid, "amend:previous_state_unknown", delta)?;
            return Ok(None);
        };
        // The spent script is proven, because its redeem script hashed to the spent output at
        // extraction. The input is its P2SH.
        let mut tx = tx_json(rec, rec.payload.clone());
        if let Some(i) = tx.inputs.get_mut(s.input_idx) {
            i.utxo.script_public_key = kob_protocol::tx::spk_to_string(&before.spk());
        }
        let a = match payload::verify_amend(&tx, r, before, s.entry.unwrap_or("")) {
            Ok(a) => a,
            Err(e) => {
                self.record_reject(conn, seq, &rec.txid, &format!("amend:{e}"), delta)?;
                return Ok(None);
            }
        };
        if let Err(why) = crate::sanity::check(&a.order) {
            self.record_reject(conn, seq, &rec.txid, &format!("amend:{why}"), delta)?;
            return Ok(None);
        }
        // An unbound curve's amend binds it to its order's token (the custody's).
        if model::is_unbound(before) && s.order.token.is_none_or(|t| t.0 != a.order.token_cov_id()) {
            self.record_reject(conn, seq, &rec.txid, "amend:curve_not_bound_to_its_token", delta)?;
            return Ok(None);
        }
        // The custody of an ask stays where it is. A bid owns none: its quantity is the escrow of
        // the continuation.
        let holds_custody = matches!(a.order, AnyState::KobAsk(_) | AnyState::KobAskKron(_) | AnyState::KobCurveAsk(_));
        if holds_custody && !has_live_custody(conn, &s.cov)? {
            self.record_reject(conn, seq, &rec.txid, "amend:custody_not_live", delta)?;
            return Ok(None);
        }
        Ok(Some((a.order, a.deadline)))
    }

    /// The state that a sweep in place continues a maker-cancelled order with at output `j`.
    ///
    /// It is the SAME state. A SWEEP record must name exactly this continuation, and
    /// [`payload::verify_sweep`] must accept it against the revealed previous state. The custody of
    /// the order, for token-holding kinds with an amount left, must still be live after the
    /// transaction. A sweep never moves it. A record that fails is a reject, and the continuation
    /// stays unproven.
    #[allow(clippy::too_many_arguments)]
    fn sweep_of(
        &self,
        conn: &Connection,
        rec: &TxRecord,
        s: &Spent,
        j: usize,
        records: &[Record],
        seq: i64,
        delta: &mut Delta,
    ) -> DbResult<Option<AnyState>> {
        let named =
            |r: &&Record| matches!(r, Record::Sweep { output, input } if *output as usize == j && *input as usize == s.input_idx);
        let Some(r) = records.iter().find(named) else { return Ok(None) };
        let Some(before) = &s.before else {
            self.record_reject(conn, seq, &rec.txid, "sweep:previous_state_unknown", delta)?;
            return Ok(None);
        };
        let mut tx = tx_json(rec, rec.payload.clone());
        if let Some(i) = tx.inputs.get_mut(s.input_idx) {
            i.utxo.script_public_key = kob_protocol::tx::spk_to_string(&before.spk());
        }
        if let Err(e) = payload::verify_sweep(&tx, r, before, s.entry.unwrap_or("")) {
            self.record_reject(conn, seq, &rec.txid, &format!("sweep:{e}"), delta)?;
            return Ok(None);
        }
        if before.custody_amount().unwrap_or(0) > 0 && !has_live_custody(conn, &s.cov)? {
            self.record_reject(conn, seq, &rec.txid, "sweep:custody_not_live", delta)?;
            return Ok(None);
        }
        // The bought-custody stays where it is too: the same state names the same `bought`.
        if before.bought_custody().is_some() && !has_live_role(conn, &s.cov, ROLE_BOUGHT)? {
            self.record_reject(conn, seq, &rec.txid, "sweep:bought_custody_not_live", delta)?;
            return Ok(None);
        }
        Ok(Some(before.clone()))
    }

    /// The state that a claim continues a maker-cancelled mode-1 order with at output `j`, and
    /// the base units it released (bid-delivery-spec §7, shapes CL1 to CL3).
    ///
    /// A claim is the maker's `cancel` that spends the order's live bought-custody (`bought` > 0)
    /// and continues the order at `j`, its only output of the covenant id, as the P2SH of the same
    /// state with `bought = 0`. The P2SH proves the state, so no record names it. A pair order's
    /// sell custody stays live. Anything else is no claim, and the continuation stays unproven as
    /// for any other cancel that continues the id.
    fn claim_of(&self, conn: &Connection, rec: &TxRecord, s: &Spent, j: usize) -> DbResult<Option<(AnyState, i64)>> {
        let Some(before) = &s.before else { return Ok(None) };
        let (Some(bought), Some(_)) = (before.bought_custody(), s.bought_in) else { return Ok(None) };
        let Some(after) = before.with_bought(0) else { return Ok(None) };
        let Some(out) = rec.outputs.get(j) else { return Ok(None) };
        let bound = rec.outputs.iter().filter(|o| o.cov.is_some_and(|(_, c)| c == s.cov)).count();
        if bound != 1 || spk_bytes(&after.spk()) != out.spk {
            return Ok(None);
        }
        if before.custodies().iter().any(|(_, a)| *a > 0) && !has_live_custody(conn, &s.cov)? {
            return Ok(None);
        }
        Ok(Some((after, bought)))
    }

    /// Takes the terms of an in-place amend into the order row and re-lists it.
    ///
    /// The terms are the price, tip, minimum fill, time in force, expiry, activation and deadline.
    /// The listing rules run as of the block of the amend, with the carrier of the continuation.
    /// The replaced values are kept in `order_amends`, stamped with the block, so a reorg restores
    /// them exactly ([`revert_block`]).
    fn apply_amend(
        &self,
        conn: &Connection,
        ctx: &BlockCtx<'_>,
        cov: &Hash32,
        state: &AnyState,
        deadline: Option<u64>,
        carrier: u64,
    ) -> DbResult<()> {
        conn.prepare_cached(
            "INSERT INTO order_amends (order_id, block_seq, price, tip, tif, expiry_daa, active_from, deadline, listed, unlisted_reason, budget_rate, reserve, min_fill) \
             SELECT id, ?2, price, tip, tif, expiry_daa, active_from, deadline, listed, unlisted_reason, budget_rate, reserve, min_fill FROM orders WHERE covenant_id = ?1",
        )?
        .execute(params![&cov.0[..], ctx.seq])?;
        // The budget rate and reserve of a bid follow its new terms. Its remaining amount is the
        // buying power of its escrow.
        if let AnyState::KobBid(b) | AnyState::KobBidKron(b) = state {
            conn.prepare_cached("UPDATE orders SET budget_rate = ?2, reserve = ?3 WHERE covenant_id = ?1")?.execute(params![
                &cov.0[..],
                b.budget_rate(),
                b.reserve
            ])?;
        }
        let t = model::terms_of(state);
        let (listed, reason) = match crate::sanity::check(state) {
            Err(why) => (false, Some(why)),
            Ok(()) => self.listing(conn, state, order_ext_commit(conn, cov)?, ctx.header.daa_score, carrier)?,
        };
        conn.prepare_cached(
            "UPDATE orders SET price = ?2, tip = ?3, tif = ?4, expiry_daa = ?5, active_from = ?6, deadline = ?7, listed = ?8, \
             unlisted_reason = ?9, min_fill = ?10 WHERE covenant_id = ?1",
        )?
        .execute(params![
            &cov.0[..],
            t.price,
            t.tip,
            t.tif,
            t.expiry_daa,
            t.active_from,
            deadline.map(|d| d as i64),
            listed as i64,
            reason,
            t.min_fill
        ])?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_utxo(
        &self,
        conn: &Connection,
        cov: &Hash32,
        txid: &Hash32,
        idx: u32,
        value: u64,
        spk: &[u8],
        state: Option<&[u8]>,
        seq: i64,
        daa: u64,
    ) -> DbResult<()> {
        conn.prepare_cached(
            // The state is stored as its difference from the genesis state of the order, see
            // [`super::packed`]. The order row is written before its first UTXO. An output of a
            // covenant with no order row is not stored, because no read could see it.
            //
            // A stored row of the same outpoint is replaced while it is unspent. A spent one stays
            // spent: an output of a block is written again only when its transaction is applied
            // twice (a reorg deeper than the window, or a lying node), and a reset row would bring
            // the spent order back to the book. The recovery operations (block 0) write outputs the
            // node verified as unspent, and replace either.
            concat!(
                "INSERT INTO order_utxos (txid, idx, order_id, value, spk, state, created_block, created_daa) \
                 SELECT ?1, ?2, g.id, ?4, ?5, kob_pack(?6, ",
                sql_genesis!("g"),
                "), ?7, ?8 FROM orders g",
                sql_order_ids!("g"),
                " WHERE g.covenant_id = ?3 \
                 ON CONFLICT (txid, idx) DO UPDATE SET order_id = excluded.order_id, value = excluded.value, spk = excluded.spk, \
                   state = excluded.state, created_block = excluded.created_block, created_daa = excluded.created_daa, spent_block = NULL, \
                   spent_txid = NULL, spent_entry = NULL, spent_amount = NULL \
                 WHERE order_utxos.spent_block IS NULL OR excluded.created_block = 0"
            ),
        )?
        .execute(params![&txid.0[..], idx, &cov.0[..], value as i64, spk, state, seq, sql_int(daa)])?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Spends.

    fn spend_order(&self, conn: &Connection, seq: i64, rec: &TxRecord, input_idx: usize, u: UtxoRow) -> DbResult<Option<Spent>> {
        let Some(s) = Self::spent_view(conn, rec, input_idx, u)? else { return Ok(None) };
        let inp = &rec.inputs[input_idx];
        let filled = if let Act::Fill(n) = s.act { Some(n) } else { None };
        conn.prepare_cached(
            "UPDATE order_utxos SET spent_block = ?1, spent_txid = ?2, spent_entry = ?3, spent_amount = ?4 WHERE txid = ?5 AND idx = ?6",
        )?
        .execute(params![seq, &rec.txid.0[..], s.entry, filled, &inp.txid.0[..], inp.index])?;
        Ok(Some(s))
    }

    /// What spending the order UTXO `u` as input `input_idx` of `rec` does, from its reveal, written nowhere.
    fn spent_view(conn: &Connection, rec: &TxRecord, input_idx: usize, u: UtxoRow) -> DbResult<Option<Spent>> {
        let value = u.value;
        let Some(order) = load_order(conn, &u.covenant_id)? else { return Ok(None) };
        let inp = &rec.inputs[input_idx];
        let reveal = inp.reveal.clone().filter(|r| r.template == order.template);
        let entry = reveal.as_ref().and_then(|r| r.entry());
        let act = match (&reveal, entry) {
            (Some(r), Some(e)) => match classify(e, r.nb()) {
                // The update of a pair conditional or a pair stop entry is `settle` or `fill`, with
                // nb = 0 and upd = 1.
                Act::Refund if pair_upd(r) => Act::Update,
                a => a,
            },
            _ => Act::Unknown,
        };
        let mut before = reveal.as_ref().and_then(|r| AnyState::decode(r.template, &r.state).ok());
        // The covenant keeps an order's terms in every entry but `cancel`. So a reveal proves the state of the order, also
        // where the store could not derive it, unless a cancel of the maker put another state behind the id.
        let act = if !u.proven && left_unproven(conn, &u.covenant_id)? {
            before = None;
            match act {
                Act::Cancel | Act::Refund => act,
                _ => Act::Unknown,
            }
        } else {
            act
        };
        Ok(Some(Spent {
            cov: u.covenant_id,
            order,
            input_idx,
            entry,
            act,
            reveal,
            before,
            utxo_daa: sql_int(inp.daa),
            value,
            after: None,
            amend: None,
            sweep: false,
            bought_in: None,
            claim: None,
        }))
    }

    // -----------------------------------------------------------------------------------------
    // Derivations. Each result is proven against the script public key of the output.

    /// The state of the continuation output, if it can be proven.
    ///
    /// It is the spent script with its mutable windows (`amountLeft`, `armed`, `stopPrice`,
    /// `rptAmount`) replaced by values that the entry call could have written. Merges, fills, arms
    /// and trailing steps all fall in the candidate sets. The P2SH of the spliced script decides.
    fn derive_after(&self, s: &Spent, out_spk: &[u8], evidence_prices: &[i64], rec: &TxRecord) -> Option<AnyState> {
        let before = s.before.as_ref()?;
        // a curve fill leaves amountLeft - n, an unbound curve bound to its order's token
        if let (AnyState::KobCurveAsk(c), Act::Fill(n)) = (before, s.act) {
            let left =
                AnyState::KobCurveAsk(kob_protocol::state::CurveAskState { amount_left: c.amount_left.checked_sub(n)?, ..c.clone() });
            let after = model::bound(&left, s.order.token?.0);
            return (p2sh_spk(&after.redeem()) == out_spk).then_some(after);
        }
        let id = before.template_id();
        let t = template(id);
        let redeem = before.redeem();
        // Unchanged script, as for bid fills and updates that changed nothing.
        if p2sh_spk(&redeem) == out_spk {
            return Some(before.clone());
        }
        let windows = kob_protocol::state::mutable_windows(id);
        if windows.is_empty() {
            return None;
        }
        let cur = model::mutable_of(before);
        let is_update = s.act == Act::Update;
        // The fill or merge amount comes from the chain. A spend the covenant accepted keeps it in
        // range, and the arithmetic is checked anyway.
        let mut amounts: Vec<Option<i64>> = vec![cur.amount];
        let mut rpt: Vec<Option<i64>> = vec![cur.rpt];
        match s.act {
            Act::Fill(n) => {
                amounts.extend(cur.amount.map(|l| l.checked_sub(n)));
                rpt.extend(cur.rpt.map(|r| r.checked_sub(n)));
            }
            Act::Merge { m, .. } => amounts.extend(cur.amount.map(|l| l.checked_add(m))),
            _ => {}
        }
        let mut armed: Vec<Option<i64>> = vec![cur.armed];
        if cur.armed.is_some() {
            armed.extend([Some(1), Some(s.utxo_daa), Some(0)]);
        }
        let mut stops: Vec<Option<i64>> = vec![cur.stop];
        if let (true, Some(stop)) = (is_update, cur.stop) {
            let (step, ks) = match (before, s.reveal.as_ref()) {
                // A pair conditional trails by the k that its pair evidence justifies, see
                // `CondPairState::trail_k`.
                (AnyState::KobCondPair(c), Some(r)) => {
                    let mut ks: Vec<i64> =
                        pair_evidence_of(rec, r, PAIR_EV_COND).and_then(|(ev, _)| c.trail_k(ev)).into_iter().collect();
                    ks.extend(1..=64);
                    (c.trail_step, ks)
                }
                _ => trail_candidates(before, evidence_prices),
            };
            for k in ks {
                if let Some(d) = k.checked_mul(step) {
                    stops.extend([stop.checked_add(d).map(Some), stop.checked_sub(d).map(Some)].into_iter().flatten());
                }
            }
        }
        // The exact custody of a pair order, `custody`: what each entry call can leave in it. The
        // P2SH decides.
        let mut custs: Vec<Option<i64>> = vec![cur.custody];
        if let Some(c) = cur.custody {
            let arg = |i: usize| s.reveal.as_ref().and_then(|r| r.int(i));
            match (before, s.act) {
                (AnyState::KobPair(_) | AnyState::KobCondPair(_), Act::Fill(n)) => {
                    // `sOut` (argument 4) is released. An ask releases n.
                    custs.extend([arg(4), Some(n)].into_iter().flatten().map(|d| c.checked_sub(d)));
                    if let AnyState::KobCondPair(x) = before {
                        // A re-arming BID exit keeps custody - proceeds - back while it continues.
                        let keep = guarded(|| c.checked_sub(x.rpt_proceeds(n)?)?.checked_sub(x.rpt_back(n)?)).flatten();
                        custs.push(keep);
                    }
                    custs.push(Some(0));
                }
                (AnyState::KobIfdPair(e), Act::Fill(n)) => {
                    // Buy-first leaves the escrow minus the spend (argument `amt`, 6). Sell-first
                    // leaves the prefund minus pre(n).
                    custs.extend(arg(6).map(|a| c.checked_sub(a)));
                    custs.push(guarded(|| c.checked_sub(e.pre_of(n)?)).flatten());
                    custs.push(Some(0));
                }
                (AnyState::KobIfdPair(e), Act::Merge { m, .. }) => {
                    // Buy-first grows the escrow by budget(m). Sell-first grows the prefund by
                    // pre(m).
                    custs.push(guarded(|| c.checked_add(e.merge_budget(m)?)).flatten());
                    custs.push(guarded(|| c.checked_add(e.pre_of(m)?)).flatten());
                }
                _ => {}
            }
        }
        // `bought` of a delivering order: a mode-1 fill that continues adds what it delivered to its
        // bought-custody (bid-delivery-spec §4): n for a bid, and for a pair order the T it
        // received, `tOut` (settle argument 5), which on an ask is not n (finding R2A-1). Every other spend
        // leaves it.
        let mut boughts: Vec<Option<i64>> = vec![before.delivery().map(|d| d.bought)];
        if let (Act::Fill(n), Some(d)) = (s.act, before.delivery()) {
            if d.mode == kob_protocol::state::MODE_ACCUMULATE {
                boughts.push(d.bought.checked_add(n));
                if matches!(before, AnyState::KobPair(_) | AnyState::KobCondPair(_)) {
                    let t_out = s.reveal.as_ref().and_then(|r| r.int(5));
                    boughts.extend(t_out.map(|t| d.bought.checked_add(t)));
                }
            }
        }
        let mut tried: HashSet<(Mutable, Option<i64>)> = HashSet::new();
        for l in &amounts {
            for a in &armed {
                for st in &stops {
                    for r in &rpt {
                        for (cu, bo) in custs.iter().flat_map(|c| boughts.iter().map(move |b| (c, b))) {
                            let m = Mutable { amount: *l, armed: *a, stop: *st, rpt: *r, custody: *cu };
                            if !tried.insert((m, *bo)) {
                                continue;
                            }
                            let mut rs = redeem.clone();
                            for (name, a, b) in windows {
                                let v = match *name {
                                    "amountLeft" => m.amount,
                                    "armed" => m.armed,
                                    "stopPrice" => m.stop,
                                    "rptAmount" => m.rpt,
                                    "custody" => m.custody,
                                    "bought" => *bo,
                                    _ => None,
                                };
                                if let Some(v) = v {
                                    rs[*a..*b].copy_from_slice(&v.to_le_bytes());
                                }
                            }
                            if p2sh_spk(&rs) == out_spk {
                                let span = &rs[t.prefix.len()..t.prefix.len() + t.state_len];
                                return AnyState::decode(id, span).ok();
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// The exit that an if-done entry fill created.
    ///
    /// It is the committed exit with `amountLeft = n` and the repeat fields the entry wrote, booked
    /// while re-arms remain. It returns the exit state, its covenant id and its output index.
    fn derive_exit(
        &self,
        s: &Spent,
        rec: &TxRecord,
        spent_covs: &HashSet<Hash32>,
        conn: &Connection,
    ) -> DbResult<Option<(AnyState, Hash32, usize)>> {
        let (Some(before), Act::Fill(n), Some(reveal)) = (&s.before, s.act, &s.reveal) else { return Ok(None) };
        let exit_arg = match before {
            AnyState::KobIfdBid(_) | AnyState::KobIfdBidKron(_) => reveal.int(2),
            AnyState::KobIfdAsk(_) | AnyState::KobIfdAskKron(_) => reveal.int(3),
            AnyState::KobIfdPair(_) => reveal.int(5),
            _ => None,
        };
        let entry_cov = s.cov.0;
        let candidates: Vec<AnyState> = match before {
            AnyState::KobIfdBid(b) | AnyState::KobIfdBidKron(b) => exit_candidates_bid(b, n, entry_cov, s.utxo_daa, before.family()),
            AnyState::KobIfdAsk(a) | AnyState::KobIfdAskKron(a) => exit_candidates_ask(a, n, entry_cov, s.utxo_daa, before.family()),
            AnyState::KobIfdPair(e) => exit_candidates_pair(e, n, entry_cov, s.utxo_daa, reveal.int(6)),
            _ => vec![],
        };
        let mut order: Vec<usize> = exit_arg.and_then(|j| usize::try_from(j).ok()).into_iter().collect();
        order.extend(0..rec.outputs.len());
        for j in order {
            let Some(out) = rec.outputs.get(j) else { continue };
            let Some((_, cov)) = out.cov else { continue };
            if cov == s.cov || spent_covs.contains(&cov) || order_exists(conn, &cov)? {
                continue;
            }
            for c in &candidates {
                if spk_bytes(&c.spk()) == out.spk {
                    return Ok(Some((c.clone(), cov, j)));
                }
            }
        }
        Ok(None)
    }

    // -----------------------------------------------------------------------------------------
    // Events.

    #[allow(clippy::too_many_arguments)]
    fn record_spend_events(
        &self,
        conn: &Connection,
        ctx: &BlockCtx<'_>,
        rec: &TxRecord,
        s: &Spent,
        closes: bool,
        exits: &HashMap<Hash32, Hash32>,
        all: &[Spent],
        delta: &mut Delta,
    ) -> DbResult<()> {
        let txid = rec.txid;
        let seq = ctx.seq;
        let daa = sql_int(ctx.header.daa_score);
        let ts = sql_int(ctx.header.timestamp);
        let ioc = matches!(s.order.tif, Some(1) | Some(2));
        let amount_before = s.before.as_ref().and_then(|b| b.amount_left());
        let pair = s.before.as_ref().filter(|b| b.is_pair());
        let is_pair = model::is_pair(s.order.template);
        // A pair order is paid in token B or A. Its positional output is a token delivery, and its
        // KAS is the delivery carrier.
        let payout = if matches!(s.act, Act::Fill(_)) && s.order.side == 1 && !is_pair {
            rec.outputs.get(s.input_idx).map(|o| o.value as i64)
        } else {
            None
        };
        let mut detail = json!({"input": s.input_idx, "entry": s.entry, "verified": s.before.is_some()});
        // Which plain resting fill of this transaction armed, ratcheted or triggered the order. For
        // a pair order this is its pair evidence: two KAS-book fills of A and B, or a resting
        // `KobPair` of the pair.
        if let Some((b, r)) = s.before.as_ref().zip(s.reveal.as_ref()) {
            if b.is_pair() {
                if let Some(v) = pair_evidence_detail(rec, b, r, s.act) {
                    detail["evidence"] = v;
                }
            } else if let Some(k) = evidence_input(b, r, s.act) {
                detail["evidence"] = evidence_detail(rec, k);
            }
        }
        let mut pair_fill: Option<PairFillRow> = None;
        let mut events: Vec<(&str, Option<i64>, Option<i64>, bool)> = Vec::new(); // (kind, amount, price, closes)
        match s.act {
            Act::Fill(n) => {
                let quote = s.before.as_ref().and_then(|b| self.fill_quote(b, s, n));
                // The time argument of the call is the last one. The pair kinds differ: `settle`
                // has it at argument 3 and `fill` at argument 13.
                let t_arg = s.reveal.as_ref().and_then(|r| match s.order.template {
                    TemplateId::KobPair | TemplateId::KobCondPair => r.int(3),
                    TemplateId::KobIfdPair => r.int(13),
                    // a curve's settle has no time argument
                    TemplateId::KobCurveAsk => None,
                    t => match delivery::time_arg(t) {
                        Some(k) => r.int(k),
                        None => r.args.last().and_then(|a| crate::script::script_int(a)),
                    },
                });
                if let Some(t) = t_arg {
                    detail["t"] = json!(t);
                }
                if let Some(x) = exits.get(&s.cov) {
                    detail["exit"] = json!(x.to_hex());
                }
                // A pair fill has no KAS price, see the price rule in docs/spec/matcher.md. The
                // `price` of the event is null, and it is never a KAS trade, candle or last price.
                // `detail.pair` carries the pair fields and `pair_fills` its volume.
                if let (Some(b), Some(r)) = (pair, s.reveal.as_ref()) {
                    let row = pair_fill_of(rec, s.input_idx, b, r, n, quote);
                    detail["pair"] = row.detail();
                    pair_fill = Some(row);
                }
                // Bid side. Record what the fill drew from the escrow, since the continuation keeps
                // the rest, and the delivery output at the position of the input.
                //
                // The delivery output is the token output of the maker. Its KAS is the delivery
                // carrier plus used(n) - allIn(t). That is the difference between the budget the
                // fill consumed at pMax + tip, rounded up, and what it paid at its quote, rounded
                // down.
                //
                // A reader can then check that a buy never cost more than its all-in limit, with
                // escrow_after = 0 when the bid sold out:
                //   escrow_before - escrow_after - delivery_value - refund_value
                //     <= floor(n * (q + tip) / scale)
                // `refund_value` is the plain refund output of the maker for a terminal fill. It is
                // present from 1 KAS up.
                //
                // A delivery built from a token input carries that input's KAS too
                // (bid-delivery-spec §4): a mode-1 fill into an existing bought-custody, and a
                // top-up of the maker's receive UTXO. `delivery_kas_in` is that KAS, so the escrow
                // put `delivery_value - delivery_kas_in` on the delivery, and the check reads
                //   escrow_before - escrow_after - (delivery_value - delivery_kas_in) - refund_value
                //     <= floor(n * (q + tip) / scale)
                let fd = s.delivery();
                if let Some(fd) = fd {
                    self.delivery_detail(conn, rec, s, n, &fd, &mut detail)?;
                }
                if s.order.side == 2 && !is_pair {
                    if let Some(o) = rec.outputs.get(s.input_idx) {
                        detail["delivery_value"] = json!(o.value.to_string());
                    }
                    if let Some(input) = rec.inputs.get(s.input_idx) {
                        let before: Option<i64> = conn
                            .prepare_cached("SELECT value FROM order_utxos WHERE txid = ?1 AND idx = ?2")?
                            .query_row(params![&input.txid.0[..], input.index as i64], |r| r.get(0))
                            .optional()?;
                        if let Some(v) = before {
                            detail["escrow_before"] = json!(v.to_string());
                            // A terminal fill of a plain bid, one with no continuation, sends the
                            // KAS beyond the delivery carrier back to the maker as an output of its
                            // own. It does so once that remainder is REFUND_MIN or more. This is
                            // the `refundTo` of the covenant: the output the fill names in its last
                            // argument. A smaller remainder stays on the delivery, and the argument
                            // then means nothing. The covenant fixes which case applies from the
                            // state alone.
                            let continues = rec.outputs.iter().any(|o| o.cov.is_some_and(|(_, c)| c == s.cov));
                            if let (false, Some(AnyState::KobBid(b) | AnyState::KobBidKron(b)), Some(q)) =
                                (continues, s.before.as_ref(), quote)
                            {
                                // What leaves the escrow beyond the price: a carrier, none for a
                                // fill into an existing bought-custody, `topupTip` for a top-up.
                                let released = fd.map_or(b.delivery_carrier, |d| d.released());
                                let rem = b.spend_at(n, q).and_then(|all_in| v.checked_sub(all_in)?.checked_sub(released));
                                let slot = s
                                    .reveal
                                    .as_ref()
                                    .and_then(|r| usize::try_from(r.int(kob_protocol::tx::refund_out_arg(r.template)?)?).ok());
                                if let (Some(rem), Some(slot)) = (rem, slot) {
                                    if rem >= kob_protocol::tx::REFUND_MIN as i64 {
                                        if let Some(o) = rec.outputs.get(slot).filter(|o| o.cov.is_none()) {
                                            detail["refund_value"] = json!(o.value.to_string());
                                        }
                                    }
                                }
                            }
                            // A bid an older covenant let a fill below its minimum end early (see
                            // [`bid_ended_short`]): it reads `closed`, not `filled`.
                            if let (false, Some(AnyState::KobBid(b) | AnyState::KobBidKron(b))) = (continues, s.before.as_ref()) {
                                if bid_ended_short(b, v, n) {
                                    detail["ended_short"] = json!(true);
                                }
                            }
                        }
                    }
                    if let Some(next) = rec.outputs.iter().find(|o| o.cov.is_some_and(|(_, c)| c == s.cov)) {
                        detail["escrow_after"] = json!(next.value.to_string());
                    }
                }
                if let Some(parent) = s.before.as_ref().and_then(model::parent_of) {
                    let ph = Hash32(parent);
                    if all.iter().any(|o| o.cov == ph && matches!(o.act, Act::Merge { .. })) {
                        detail["merged_into"] = json!(ph.to_hex());
                    }
                }
                let returned = if closes { amount_before.and_then(|l| l.checked_sub(n)).filter(|r| *r > 0) } else { None };
                // The price of the event is the KAS quote of a KAS kind. It is null for a pair
                // fill, whose quote in B is in `detail.pair`.
                let event_price = if is_pair { None } else { quote.or(s.order.price) };
                events.push(("fill", Some(n), event_price, closes && returned.is_none()));
                if let Some(r) = returned {
                    events.push(("kill", Some(r), None, true));
                }
            }
            Act::Merge { k, m } => {
                if let Some(x) = rec.inputs.get(k).and_then(|i| i.cov) {
                    detail["exit"] = json!(x.to_hex());
                }
                events.push(("rearm", Some(m), None, false));
            }
            Act::Refund => {
                // A mode-1 order's refund releases its whole bought-custody to the maker as one
                // plain UTXO (bid-delivery-spec §5): at the custody's own input index of a bid kind's
                // `refund()` and of a pair order.
                if let (Some(b), Some(k)) = (s.before.as_ref().and_then(|b| b.bought_custody()), s.bought_in) {
                    detail["released"] = json!(b.to_string());
                    detail["release_output"] = json!(k);
                }
                let kind = if ioc { "kill" } else { "refund" };
                events.push((kind, amount_before, None, closes));
            }
            Act::Cancel if s.amend.is_some() => {
                // In-place amend: the same order, with the same covenant id and custody, and new
                // terms. `detail.previous` holds the replaced ones.
                if let Some(b) = &s.before {
                    let t = model::terms_of(b);
                    detail["previous"] =
                        json!({"price": t.price, "tip": t.tip, "tif": t.tif, "expiryDaa": t.expiry_daa, "activeFrom": t.active_from});
                }
                let after = s.after.as_ref();
                events.push(("amend", after.and_then(|a| a.amount_left()), after.and_then(|a| model::terms_of(a).price), false));
            }
            Act::Cancel if s.sweep => {
                // Sweep in place: the same order at a new output, with its strays returned to the
                // maker.
                let after = s.after.as_ref();
                events.push(("sweep", after.and_then(|a| a.amount_left()), None, false));
            }
            Act::Cancel if s.claim.is_some() => {
                // A claim: the maker took the bought-custody and the order goes on with
                // `bought = 0` (bid-delivery-spec §7). `amount` is what it released.
                detail["released"] = json!(s.claim.unwrap_or(0).to_string());
                events.push(("claim", s.claim, None, false));
            }
            Act::Cancel => {
                // The maker's cancel spent the bought-custody with the order (CL4, or a claim
                // whose continuation this indexer cannot prove).
                if let (Some(b), Some(_)) = (s.before.as_ref().and_then(|b| b.bought_custody()), s.bought_in) {
                    detail["released"] = json!(b.to_string());
                }
                events.push(("cancel", None, None, closes))
            }
            Act::Update => {
                let kind = match (&s.before, &s.after) {
                    (Some(b), Some(a)) => {
                        let (mb, ma) = (model::mutable_of(b), model::mutable_of(a));
                        if mb.stop != ma.stop {
                            "trail"
                        } else if mb.armed != ma.armed {
                            "arm"
                        } else {
                            "update"
                        }
                    }
                    _ => "update",
                };
                events.push((kind, None, None, closes));
            }
            Act::Unknown => events.push(("unknown", None, None, closes)),
        }
        // For a fill: its priority tip, and the script that funded the transaction. The tip is the
        // one the terms in force name (an amend of an earlier transaction has already taken its new
        // tip into the row), at most the KAS the fill moved for the order. An unproven state, or one
        // that fails the sanity check, records none. See `activity::fill_tip` and `GET /v1/stats`.
        let (fee, executor) = match events.iter().find(|e| e.0 == "fill") {
            Some(&(_, amount, _, _)) => {
                let terms: Option<(Option<i64>, Option<i64>)> = conn
                    .prepare_cached("SELECT tip, scale FROM orders WHERE covenant_id = ?1")?
                    .query_row([&s.cov.0[..]], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                let sane = s.before.as_ref().is_some_and(|b| crate::sanity::check(b).is_ok());
                let moved = fill_moved(rec, s, payout);
                let fee = terms
                    .filter(|_| sane)
                    .and_then(|(tip, scale)| super::activity::fill_tip(super::activity::fill_fee(amount, tip, scale), moved));
                (fee, rec.payer.as_deref().map(|spk| super::activity::intern_script(conn, spk)).transpose()?)
            }
            None => (None, None),
        };
        for (i, (kind, amount, price, closing)) in events.iter().enumerate() {
            let d = if i == 0 {
                detail.to_string()
            } else {
                json!({"input": s.input_idx, "entry": s.entry, "remainder": true}).to_string()
            };
            conn.prepare_cached(concat!(
                "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, payout, closes, detail, fee, executor_id) VALUES (",
                order_of!("?1"),
                ",?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,kob_dpack(?14,?7),?15,?16)"
            ))?
            .execute(params![
                &s.cov.0[..],
                seq,
                daa,
                ts,
                &txid.0[..],
                rec.pos as i64,
                kind,
                s.order.token.map(|t| intern(conn, &t.0)).transpose()?,
                s.order.side as i64,
                amount,
                price,
                if i == 0 { payout } else { None },
                *closing as i64,
                d,
                if *kind == "fill" { fee } else { None },
                if *kind == "fill" { executor } else { None }
            ])?;
            // A fill moves the candle bucket of its token. It is recomputed before the transaction
            // commits, in `candles::refresh`.
            if *kind == "fill" {
                if let Some(t) = s.order.token {
                    super::candles::mark(conn, &t.0, ts)?;
                }
            }
        }
        if let Some(p) = &pair_fill {
            p.insert(conn, seq, daa, ts, &txid, rec.pos as i64, &s.cov, s.order.template)?;
        }
        let added = events.iter().filter(|e| e.0 == "fill").fold(0i64, |a, e| a.saturating_add(e.1.unwrap_or(0).max(0)));
        refresh_order_state_adding(conn, &s.cov, added)?;
        delta.orders.insert(s.cov);
        if let Some(t) = s.order.token {
            delta.tokens.insert(t);
        }
        delta.tokens.extend(s.order.quote);
        if let Act::Fill(l) = s.act {
            // a curve's row price is its first level's: the notice takes the fill's
            let curve_price = (s.order.template == TemplateId::KobCurveAsk)
                .then(|| events.iter().find(|e| e.0 == "fill").and_then(|e| e.2))
                .flatten();
            delta.fills.push(FillNotice {
                order: s.cov,
                token: s.order.token,
                side: s.order.side,
                price: curve_price.or(s.order.price),
                amount: l,
                payout,
                txid,
                block: ctx.header.hash,
                daa: ctx.header.daa_score,
            });
        }
        Ok(())
    }

    /// The delivery fields of a delivering order's fill event (bid-delivery-spec §4).
    ///
    /// - `delivery`: `new` (a new plain UTXO for the maker), `custody` (into the order's
    ///   bought-custody; mode 1), `receive` (a new receive UTXO; mode 2 form 1) or `topup` (the
    ///   maker's receive UTXO topped up; mode 2 form 2). `delivery_mode` is the order's mode.
    /// - Mode 1: `bought`, what the bought-custody holds after a fill the order survives, or
    ///   `released`, the `bought + n` its ending fill delivers to the maker as one plain UTXO.
    /// - A top-up: `topup_tip`, the KAS the fill keeps, and `receive_before`, what the receive UTXO
    ///   held before.
    /// - `delivery_kas_in`: the KAS of the token input the delivery is built from (the
    ///   bought-custody, or the receive UTXO), which rides on the delivery.
    fn delivery_detail(
        &self,
        conn: &Connection,
        rec: &TxRecord,
        s: &Spent,
        n: i64,
        fd: &delivery::FillDelivery,
        detail: &mut serde_json::Value,
    ) -> DbResult<()> {
        detail["delivery"] = json!(fd.form.name());
        detail["delivery_mode"] = json!(fd.block.mode);
        let continues = rec.outputs.iter().any(|o| o.cov.is_some_and(|(_, c)| c == s.cov));
        if fd.block.mode == kob_protocol::state::MODE_ACCUMULATE {
            let total = fd.block.bought.saturating_add(n).to_string();
            detail[if continues { "bought" } else { "released" }] = json!(total);
        }
        if fd.form == delivery::Form::Topup {
            detail["topup_tip"] = json!(fd.block.topup_tip.to_string());
        }
        let Some(inp) = fd.tok_in.and_then(|k| rec.inputs.get(k)) else { return Ok(()) };
        // The input was spent in step 1: its row is read whatever its spent mark.
        let mut found: Option<(i64, i64)> = None;
        for sql in [
            "SELECT value, amount FROM token_utxos WHERE txid = ?1 AND idx = ?2",
            concat!("SELECT value, amount FROM token_holdings WHERE tx_id = ", tx_of!("?1"), " AND idx = ?2"),
        ] {
            found =
                conn.prepare_cached(sql)?.query_row(params![&inp.txid.0[..], inp.index], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            if found.is_some() {
                break;
            }
        }
        if let Some((value, amount)) = found {
            detail["delivery_kas_in"] = json!(value.to_string());
            if fd.form == delivery::Form::Topup {
                detail["receive_before"] = json!(amount.to_string());
            }
        }
        Ok(())
    }

    /// The quote bound of a fill at the time argument of the call.
    ///
    /// For auctions it is the price that the covenant bounds the fill by.
    fn fill_quote(&self, before: &AnyState, s: &Spent, n: i64) -> Option<i64> {
        let r = s.reveal.as_ref()?;
        let daa = s.utxo_daa;
        // The time argument of the call is the last one. The pair kinds differ: `settle` of
        // `KobPair` and `KobCondPair` has it at argument 3, and `fill` of `KobIfdPair` at argument
        // 13.
        // `KobBid` and `KobCondBid` end with `form` (bid-delivery-spec §3).
        let t = match before {
            AnyState::KobPair(_) | AnyState::KobCondPair(_) => r.int(3),
            AnyState::KobIfdPair(_) => r.int(13),
            _ => match delivery::time_arg(r.template) {
                Some(k) => r.int(k),
                None => r.args.last().and_then(|a| crate::script::script_int(a)),
            },
        }?;
        guarded(|| match before {
            AnyState::KobCurveAsk(c) => model::curve_fill_price(c, n),
            AnyState::KobAsk(a) | AnyState::KobAskKron(a) => a.price_at(t, daa),
            AnyState::KobBid(b) | AnyState::KobBidKron(b) => b.price_at(t, daa),
            AnyState::KobCondAsk(c) | AnyState::KobCondAskKron(c) => {
                let leg = r.int(3)?;
                c.leg_price(leg, c.armed == 0 && leg == 1, t, daa)
            }
            AnyState::KobCondBid(c) | AnyState::KobCondBidKron(c) => {
                let leg = r.int(2)?;
                c.leg_price(leg, c.armed == 0 && leg == 1, t, daa)
            }
            AnyState::KobIfdBid(b) | AnyState::KobIfdBidKron(b) => b.price_at(b.entry_stop > 0 && b.armed == 0, t, daa),
            AnyState::KobIfdAsk(a) | AnyState::KobIfdAskKron(a) => a.price_at(a.entry_stop > 0 && a.armed == 0, t, daa),
            // The pair kinds: the quote in token B per whole A, never a KAS price.
            AnyState::KobPair(p) => p.price_at(t, daa),
            AnyState::KobCondPair(c) => {
                let leg = r.int(6)?;
                c.leg_price(leg, c.armed == 0 && leg == 1, t, daa)
            }
            AnyState::KobIfdPair(e) => e.price_at(e.entry_stop > 0 && e.armed == 0, t, daa),
        })
        .flatten()
    }

    /// Step 8 of a transaction that spent tracked orders: records the `executor_txs` row.
    ///
    /// A transaction that is not only the makers' own, as cancels, in-place amends and sweeps are,
    /// is an executor's and gets a row with:
    /// - Its income, see [`super::income`]. It is `kob_in`, what the KOB inputs held, minus the
    ///   outputs the orders own or pay.
    /// - Its network fee, the input value of the record minus its outputs.
    /// - Whether it is an own trade, `own_trade`. The sender trades for itself, and its income is
    ///   not counted, see [`super::income`].
    ///
    /// The income and the fee are each `None` when the chain data does not settle them.
    ///
    /// `orphan` means an order UTXO was spent whose order is not stored, so its outputs cannot be
    /// told. `foreign_cov_in` means a covenant input is no order's and no custody or stray of one.
    #[allow(clippy::too_many_arguments)]
    fn executor_tx(
        &self,
        conn: &Connection,
        ctx: &BlockCtx<'_>,
        rec: &TxRecord,
        spent: &[Spent],
        kob_in: i128,
        (orphan, foreign_cov_in): (bool, bool),
        continued: &HashSet<Hash32>,
        created: &HashSet<Hash32>,
        resolved_in: Option<i128>,
    ) -> DbResult<()> {
        use super::income::{self, Leg, Spend};
        if spent.iter().all(|s| s.act == Act::Cancel) {
            return Ok(());
        }
        let spent_covs: HashSet<Hash32> = spent.iter().map(|s| s.cov).collect();
        let n_out = rec.outputs.len();
        let income = (|| {
            if orphan {
                return None;
            }
            // Every output that carries the covenant id of an order, as continuations, exits and
            // placements do, and every token output owned by one.
            let mut kob_out: BTreeSet<usize> = rec
                .outputs
                .iter()
                .enumerate()
                .filter(|(_, o)| o.cov.is_some_and(|(_, c)| spent_covs.contains(&c) || created.contains(&c)))
                .map(|(j, _)| j)
                .collect();
            kob_out.extend(rec.tok_outs.iter().map(|t| t.out as usize));
            // And what the covenant of each spent order pins by position.
            for s in spent {
                let spend = match s.act {
                    Act::Fill(n) => Spend::Fill(n),
                    Act::Merge { .. } => Spend::Merge,
                    Act::Refund => Spend::Refund,
                    Act::Update => Spend::Update,
                    // A maker's cancel next to the legs of an executor routes outputs that no
                    // covenant pins. An unclassified spend does the same.
                    Act::Cancel | Act::Unknown => return None,
                };
                let (state, reveal) = (s.before.as_ref()?, s.reveal.as_ref()?);
                let quote = match s.act {
                    Act::Fill(n) => self.fill_quote(state, s, n),
                    _ => None,
                };
                let leg = Leg {
                    state,
                    spend,
                    input: s.input_idx,
                    reveal,
                    continues: continued.contains(&s.cov),
                    parent_spent: model::parent_of(state).is_some_and(|p| spent_covs.contains(&Hash32(p))),
                    quote,
                    value: s.value,
                    bought_in: s.bought_in,
                };
                kob_out.extend(guarded(|| income::pinned(&leg, n_out)).flatten()?);
            }
            // The sender trades for itself in two cases. Its own tokens go in, as a covenant input
            // that is no order's and no custody or stray of one. Or tokens come out that no order
            // owns and no covenant pins, as the inventory of the sender or the rest of a route.
            let own = foreign_cov_in || rec.outputs.iter().enumerate().any(|(j, o)| o.cov.is_some() && !kob_out.contains(&j));
            Some((income::income(kob_in, &rec.outputs, &kob_out)?, own))
        })();
        let (income, own_trade) = match income {
            Some((v, own)) => (Some(v), own),
            None => (None, false),
        };
        // What the inputs held according to the outputs this store recorded (`super::outputs`),
        // known only when every input resolves, else the input values of the node from the record.
        // No hash covers the node's (finding C-M2): the chain proofs check only those of signed P2PK
        // inputs.
        let resolved = resolved_in.and_then(|v| u64::try_from(v).ok());
        if let (Some(node), Some(ours)) = (rec.in_value, resolved) {
            if node != ours {
                // A warning only: a node can lie here, and an assert would end the follower.
                tracing::warn!(txid = %rec.txid.to_hex(), node, ours, "the inputs' values the node reported differ from the recorded outputs'");
            }
        }
        let fee = income::miner_fee(resolved.or(rec.in_value), &rec.outputs);
        conn.prepare_cached(
            "INSERT INTO executor_txs (block_seq, daa, ts, txid, income, miner_fee, own_trade) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .execute(params![
            ctx.seq,
            sql_int(ctx.header.daa_score),
            sql_int(ctx.header.timestamp),
            &rec.txid.0[..],
            income,
            fee,
            own_trade
        ])?;
        Ok(())
    }
}

/// The token identities that an order placement names, as recorded in `token_events`.
///
/// Each identity is a token covenant id, a program and an extension commitment. A plain order names
/// its token with `ext`. A pair order names both its tokens. Each has the commitment that the state
/// carries for a KCC-20 token, and none (NULL) when the family code of the state is not KCC-20. An
/// unknown commitment is never recorded as the all-zero one, which is a real commitment, the
/// standard fixed-supply class, that the token list reports.
pub fn placement_identities(
    state: &AnyState,
    token: Hash32,
    tpl_hash: Option<Hash32>,
    ext: Option<[u8; 32]>,
) -> Vec<(Hash32, Option<Hash32>, Option<[u8; 32]>)> {
    match pair_listing(state, 0, 0) {
        Some((ia, ib)) => [ia, ib]
            .into_iter()
            .filter_map(|i| Some((i.token_cov_id?, i.token_tpl_hash, i.extension_commitment.map(|e| e.0))))
            .collect(),
        None => vec![(token, tpl_hash, ext)],
    }
}

/// The listing inputs of the two tokens of a pair order, or `None` for the KAS kinds.
///
/// A comes with the scale, minimum fill, amount and expiry of the order, and B with its own scale.
/// Neither carries a KAS price, because a pair order is not measured in KAS. The extension
/// commitment of each KCC-20 token is the one the state names: `sExt` of the custody of S, `tExt`
/// of the deliveries of T, and `aExt` and `bExt` of an entry.
fn pair_listing(state: &AnyState, genesis_daa: u64, carrier: u64) -> Option<(ListingInput, ListingInput)> {
    let t = state.pair_tokens()?;
    let terms = model::terms_of(state);
    let (ea, eb) = match state {
        AnyState::KobPair(p) if p.is_ask() => (Some(p.s_ext), Some(p.t_ext)),
        AnyState::KobPair(p) => (Some(p.t_ext), Some(p.s_ext)),
        AnyState::KobCondPair(p) if p.is_ask() => (Some(p.s_ext), Some(p.t_ext)),
        AnyState::KobCondPair(p) => (Some(p.t_ext), Some(p.s_ext)),
        AnyState::KobIfdPair(p) => (Some(p.a_ext), Some(p.b_ext)),
        _ => return None,
    };
    let input = |k: &kob_protocol::state::PairToken, e: Option<[u8; 32]>, base: bool| {
        let fam = k.family_of();
        ListingInput {
            token_cov_id: Some(Hash32(k.cov_id)),
            token_tpl_hash: Some(Hash32(k.tpl_hash)),
            extension_commitment: if fam == Some(Family::Kcc20) { e.map(Hash32) } else { None },
            family: fam,
            scale: Some(k.scale).filter(|s| *s > 0),
            standard_scale: None,
            min_fill: base.then_some(terms.min_fill),
            amount: if base { state.amount_left() } else { None },
            price: None,
            tip: None,
            expiry_daa: base.then_some(terms.expiry_daa),
            genesis_daa,
            carrier,
            keeper_tip: if base { listing_keeper_tip(state, carrier) } else { None },
            proven_tpls: vec![],
            proven_ext: None,
        }
    };
    Some((input(&t.a, ea, true), input(&t.b, eb, false)))
}

/// The programs the chain proves for a token, as hashes ([`super::reads::proven_programs`]).
fn proven_hashes(conn: &Connection, token: Option<Hash32>) -> DbResult<Vec<Hash32>> {
    let Some(t) = token else { return Ok(vec![]) };
    Ok(super::reads::proven_programs(conn, &t.0)?.into_iter().filter_map(|h| <[u8; 32]>::try_from(h).ok().map(Hash32)).collect())
}

fn proven_ext(conn: &Connection, token: Option<Hash32>) -> DbResult<Option<Hash32>> {
    let Some(t) = token else { return Ok(None) };
    Ok(super::reads::proven_extension(conn, &t.0)?.map(Hash32))
}

/// What a keeper's update may take from the order's output of `carrier` sompi.
///
/// This applies to an order that a keeper can still arm: an unarmed stop or a stop entry, see
/// `matcher::candidate::updatable`. It is `None` for every other order, which is never updated. A
/// buy stop pays its keeper only from what its buy does not need, see [`CondBid::keeper_take`],
/// measured at its current stop. Every other order pays its `keeperTip`.
fn listing_keeper_tip(state: &AnyState, carrier: u64) -> Option<i64> {
    match state {
        AnyState::KobCondAsk(s) | AnyState::KobCondAskKron(s) if s.armed == 0 && s.stop_price > 0 => Some(s.keeper_tip),
        AnyState::KobCondBid(s) | AnyState::KobCondBidKron(s) if s.armed == 0 && s.stop_price > 0 => {
            Some(s.keeper_take(carrier.min(i64::MAX as u64) as i64, s.stop_price).unwrap_or(i64::MAX))
        }
        AnyState::KobIfdBid(s) | AnyState::KobIfdBidKron(s) if s.armed == 0 && s.entry_stop > 0 => Some(s.keeper_tip),
        AnyState::KobIfdAsk(s) | AnyState::KobIfdAskKron(s) if s.armed == 0 && s.entry_stop > 0 => Some(s.keeper_tip),
        AnyState::KobCondPair(s) if s.armed == 0 && s.stop_price > 0 => Some(s.keeper_tip),
        AnyState::KobIfdPair(s) if s.armed == 0 && s.entry_stop > 0 => Some(s.keeper_tip),
        _ => None,
    }
}

/// The step and the candidate multiples of a trailing update.
///
/// The multiples are the ones that the trigger evidence in the transaction justifies, which are
/// the quotes of the plain resting orders it fills. A small range is added as a safety net.
fn trail_candidates(before: &AnyState, evidence_prices: &[i64]) -> (i64, Vec<i64>) {
    let (step, steps): (i64, Box<dyn Fn(i64) -> i64>) = match before {
        AnyState::KobCondAsk(c) | AnyState::KobCondAskKron(c) => {
            let c = c.clone();
            (c.trail_step, Box::new(move |rp| guarded(|| c.trail_steps(rp)).unwrap_or(0)))
        }
        AnyState::KobCondBid(c) | AnyState::KobCondBidKron(c) => {
            let c = c.clone();
            (c.trail_step, Box::new(move |rp| guarded(|| c.trail_steps(rp)).unwrap_or(0)))
        }
        _ => return (0, vec![]),
    };
    if step <= 0 {
        return (0, vec![]);
    }
    let mut ks: Vec<i64> = evidence_prices.iter().map(|p| steps(*p)).filter(|k| *k > 0).collect();
    ks.extend(1..=64);
    (step, ks)
}

fn exit_candidates_bid(b: &IfdBidState, n: i64, entry: [u8; 32], utxo_daa: i64, fam: Family) -> Vec<AnyState> {
    let mut v = vec![];
    if let Some(Ok(x)) = guarded(|| b.exit_for(n, None)) {
        v.push(AnyState::KobCondAsk(x).into_family(fam));
    }
    if b.rpt_amount > n {
        let Some(until) = rpt_until(b.expiry_daa, utxo_daa) else { return v };
        let booking = Booking { parent: entry, until };
        if let Some(Ok(x)) = guarded(|| b.exit_for(n, Some(booking))) {
            v.push(AnyState::KobCondAsk(x).into_family(fam));
        }
    }
    v
}

fn exit_candidates_ask(a: &IfdAskState, n: i64, entry: [u8; 32], utxo_daa: i64, fam: Family) -> Vec<AnyState> {
    let mut v = vec![];
    if let Some(Ok(x)) = guarded(|| a.exit_for(n, None)) {
        v.push(AnyState::KobCondBid(x).into_family(fam));
    }
    if a.rpt_amount > n {
        let Some(until) = rpt_until(a.expiry_daa, utxo_daa) else { return v };
        let booking = Booking { parent: entry, until };
        if let Some(Ok(x)) = guarded(|| a.exit_for(n, Some(booking))) {
            v.push(AnyState::KobCondBid(x).into_family(fam));
        }
    }
    v
}

/// The exits that a `KobIfdPair` fill of n can create, see `IfdPairState::exit_for`.
///
/// The custody of an exit is n of A when buy-first. When sell-first it is the proceeds `amt`
/// (argument 6) plus the prefund of the fill, which is `pre(n)` or the whole prefund left when the
/// entry ends. The exit is booked with `rptUntil = rpt_until(expiryDaa, UTXO DAA)` when the entry
/// repeats and `rptAmount > n`.
fn exit_candidates_pair(e: &IfdPairState, n: i64, entry: [u8; 32], utxo_daa: i64, amt: Option<i64>) -> Vec<AnyState> {
    let custodies: Vec<i64> = if e.is_buy_first() {
        vec![n]
    } else {
        let Some(amt) = amt else { return vec![] };
        [guarded(|| e.pre_of(n)).flatten(), Some(e.custody)].into_iter().flatten().filter_map(|p| amt.checked_add(p)).collect()
    };
    let mut bookings = vec![None];
    if e.rpt_amount > n {
        if let Some(until) = rpt_until(e.expiry_daa, utxo_daa) {
            bookings.push(Some(Booking { parent: entry, until }));
        }
    }
    let mut v = vec![];
    for c in custodies {
        for b in &bookings {
            if let Some(Ok(x)) = guarded(|| e.exit_for(n, c, *b)) {
                v.push(AnyState::KobCondPair(x));
            }
        }
    }
    v
}

/// A `TxJson` view of a record, enough for `recover_orders`.
///
/// It holds the outpoints, the covenant ids and the outputs.
pub fn tx_json(rec: &TxRecord, payload: Vec<u8>) -> TxJson {
    TxJson {
        id: rec.txid.0,
        version: 1,
        inputs: rec
            .inputs
            .iter()
            .map(|i| TxInputJson {
                transaction_id: i.txid.0,
                index: i.index,
                sequence: 0,
                sig_op_count: 0,
                compute_budget: 0,
                signature_script: vec![],
                utxo: UtxoJson {
                    address: None,
                    amount: 0,
                    script_public_key: String::new(),
                    block_daa_score: i.daa,
                    is_coinbase: false,
                    covenant_id: i.cov.map(|c| c.0),
                },
            })
            .collect(),
        outputs: rec
            .outputs
            .iter()
            .map(|o| TxOutputJson {
                value: o.value,
                script_public_key: if o.cov.is_some() { crate::hex::encode(&o.spk) } else { String::new() },
                covenant: o.cov.map(|(a, c)| CovenantJson { authorizing_input: a as u16, covenant_id: c.0 }),
            })
            .collect(),
        subnetwork_id: vec![],
        lock_time: 0,
        gas: 0,
        storage_mass: 0,
        payload,
    }
}

/// The KAS a fill moved for its order: the bound of the tip it records ([`super::activity::fill_tip`]).
///
/// It is the larger of what the order UTXO released, its value less its continuation's, and what
/// the fill paid the maker of a sell order, `payout`, the output at the order's input index. A buy
/// order and a pair order pay the tip out of their own KAS. A sell order's tip is a discount on
/// what it is paid.
fn fill_moved(rec: &TxRecord, s: &Spent, payout: Option<i64>) -> i64 {
    let cont = rec.outputs.iter().find(|o| o.cov.is_some_and(|(_, c)| c == s.cov)).map_or(0, |o| i128::from(o.value));
    let released = (i128::from(s.value) - cont).max(0);
    released.max(i128::from(payout.unwrap_or(0))).min(i64::MAX as i128) as i64
}

/// The `(txid, idx, value, state)` of the current UTXO of an order.
type TipRow = (Vec<u8>, i64, i64, Option<Vec<u8>>);

/// The unspent UTXO of an order covenant (`?1`) that is its tip.
///
/// Its state is decoded against the genesis state of the order, see [`super::packed`].
const TIP_UTXO_SQL: &str = concat!(
    "SELECT txid, idx, value, kob_ustate(state, (SELECT ",
    sql_genesis!("g"),
    " FROM orders g",
    sql_order_ids!("g"),
    " WHERE g.id = order_utxos.order_id)) \
     FROM order_utxos WHERE order_id = ",
    order_of!("?1"),
    " AND spent_block IS NULL ORDER BY created_block DESC, idx DESC LIMIT 1"
);

/// The fill amounts of one order.
///
/// They are summed in Rust, saturating. The base-unit amounts of hostile orders can sum past an
/// `i64`, where the SQLite `SUM` fails, and a failed refresh would stall the follower.
///
/// `+kind` keeps the query on the events of the order itself, through `order_events_cov`. On
/// `kind = 'fill'` alone the planner picks the market index, `order_events_fill_ts`, and reads
/// every fill of every token.
pub(crate) const FILLED_AMOUNT_SQL: &str =
    concat!("SELECT amount FROM order_events WHERE order_id = ", order_of!("?1"), " AND +kind = 'fill'");

/// The filled amount the `order_state` row of an order holds.
const STORED_FILLED_SQL: &str = concat!("SELECT filled_amount FROM order_state WHERE order_id = ", order_of!("?1"));

/// The newest event of an order, one seek of `order_events_cov`.
const LAST_EVENT_SQL: &str =
    concat!("SELECT block_seq, daa FROM order_events WHERE order_id = ", order_of!("?1"), " ORDER BY id DESC LIMIT 1");

/// A cancel that left the order unproven, one seek of `order_events_unproven`.
const LEFT_UNPROVEN_SQL: &str =
    concat!("SELECT 1 FROM order_events WHERE order_id = ", order_of!("?1"), " AND kind = 'cancel' AND closes = 0");

/// The newest closing event of an order, one seek of `order_events_closes`.
const CLOSING_EVENT_SQL: &str = concat!(
    "SELECT kind, amount, json_extract(kob_dtext(detail), '$.ended_short') FROM order_events WHERE order_id = ",
    order_of!("?1"),
    " AND closes = 1 ORDER BY id DESC LIMIT 1"
);

/// A terminal fill of `n` from a bid escrow of `value` sompi that took less than `minFill` while the
/// bid could still fund one more base unit at its budget rate: `left - carrier - reserve >=
/// ceil((pMax + tip) / scale)`, `left = value - used(n)`. The current covenants refuse it (a fill
/// below `minFill` must take all the buying power left); older ones allowed it whenever less than one
/// minimum fill was left after it, so a tiny fill could end a bid funded for under two minimum fills
/// and return the rest. Such a bid ended partly filled.
pub(crate) fn bid_ended_short(b: &BidState, value: i64, n: i64) -> bool {
    if n <= 0 || n >= b.min_fill {
        return false;
    }
    let (Some(used), Some(unit)) = (b.used(n), b.used(1)) else { return false };
    value.checked_sub(used).and_then(|l| l.checked_sub(b.carrier_reserve())?.checked_sub(b.reserve)).is_some_and(|spare| spare >= unit)
}

/// Base units filled from one order: the sum of its fill events, saturating at `i64::MAX`.
fn filled_amount(conn: &Connection, cov: &Hash32) -> DbResult<i64> {
    let mut st = conn.prepare_cached(FILLED_AMOUNT_SQL)?;
    let mut rows = st.query([&cov.0[..]])?;
    let mut sum: i128 = 0;
    while let Some(r) = rows.next()? {
        sum += r.get::<_, Option<i64>>(0)?.unwrap_or(0).max(0) as i128;
    }
    Ok(sum.min(i64::MAX as i128) as i64)
}

/// How a refresh gets the filled amount of the order.
#[derive(Debug, Clone, Copy)]
enum Filled {
    /// The sum of the order's fill events. It costs one read per fill of the order.
    Recount,
    /// The stored amount plus `n` base units: the fill events a spend has just added.
    Add(i64),
}

/// Re-derives the `order_state` row of one order from the base tables.
///
/// It is called after every revert and every gap operation, so it is the single definition of
/// "status". The filled amount is summed from the fill events of the order, once. A spend adds its
/// fill to the stored amount instead, see [`refresh_order_state_adding`].
pub fn refresh_order_state(conn: &Connection, cov: &Hash32) -> DbResult<()> {
    refresh_with(conn, cov, Filled::Recount)
}

/// [`refresh_order_state`] after a spend whose events added `n` filled base units (0 for none).
///
/// The filled amount is a running total: the stored one plus `n`, saturating at `i64::MAX`. That
/// is the saturating sum of the fill events, as a recount gives, because every write of the events
/// refreshes the row in the same transaction: a spend adds, and a revert recounts. The pruning
/// deletes the events of an order only with its `order_state` row. Without a stored row it recounts.
///
/// A fill thus costs the same however many fills the order had. A recount on every fill cost one
/// read per earlier fill, so a maker filling its own big ask one unit at a time made the follower's
/// work quadratic in the fills.
pub fn refresh_order_state_adding(conn: &Connection, cov: &Hash32, n: i64) -> DbResult<()> {
    refresh_with(conn, cov, Filled::Add(n))
}

fn refresh_with(conn: &Connection, cov: &Hash32, how: Filled) -> DbResult<()> {
    let Some(order) = load_order_full(conn, cov)? else {
        conn.execute(concat!("DELETE FROM order_state WHERE order_id = ", order_of!("?1")), [&cov.0[..]])?;
        return Ok(());
    };
    let stored = match how {
        Filled::Recount => None,
        Filled::Add(n) => conn
            .prepare_cached(STORED_FILLED_SQL)?
            .query_row([&cov.0[..]], |r| r.get::<_, i64>(0))
            .optional()?
            .map(|f| f.saturating_add(n.max(0))),
    };
    let filled = match stored {
        Some(f) => f,
        None => filled_amount(conn, cov)?,
    };
    let tip: Option<TipRow> =
        conn.prepare_cached(TIP_UTXO_SQL)?.query_row([&cov.0[..]], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
    let last: Option<(i64, i64)> =
        conn.prepare_cached(LAST_EVENT_SQL)?.query_row([&cov.0[..]], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    // Only a closed order reads its closing event: an open one has none to find.
    let closing: Option<(String, Option<i64>, Option<i64>)> = match tip {
        Some(_) => None,
        None => {
            conn.prepare_cached(CLOSING_EVENT_SQL)?.query_row([&cov.0[..]], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?
        }
    };
    let status = match (&tip, closing.as_ref().map(|c| c.0.as_str())) {
        (Some(_), _) if filled > 0 => "partial",
        (Some(_), _) => "open",
        // A bid that a fill below its minimum ended early is closed, partly filled.
        (None, Some("fill")) if closing.as_ref().is_some_and(|c| c.2 == Some(1)) => "closed",
        (None, Some("fill")) => "filled",
        (None, Some("cancel")) => "cancelled",
        (None, Some("refund")) => "refunded",
        (None, Some("kill")) => "killed",
        (None, _) => "closed",
    };
    // The remaining amount is exact from the tip state where the kind has `amountLeft`. For a bid
    // it is its buying power.
    let (remaining, exact): (Option<i64>, bool) = match &tip {
        None => (Some(closing.as_ref().filter(|c| c.0 == "kill").and_then(|c| c.1).unwrap_or(0)), true),
        Some((_, _, value, state)) => {
            let known = state.as_ref().and_then(|s| AnyState::decode(order.template, s).ok());
            match (known.as_ref().and_then(|s| s.amount_left()), &known, order.template.base()) {
                (Some(l), _, _) => (Some(l), true),
                // The quantity of a bid is its escrow: the most one fill can buy. That is the
                // largest n whose budget ceil(n * (pMax + tip) / scale) leaves the delivery carrier
                // and the reserve. It is an upper bound, because every further fill moves one more
                // carrier.
                //
                // A mode-1 bid whose bought-custody exists keeps no carrier for its next fill
                // (bid-delivery-spec §4): `buying_power` already leaves it out. Adding the carrier
                // to the escrow here counted one carrier as buying power the escrow does not have.
                (None, Some(AnyState::KobBid(b) | AnyState::KobBidKron(b)), _) => (Some(b.buying_power(*value)), false),
                // An unproven bid state gets the same bound from the order row. No delivery carrier
                // is known.
                (None, _, TemplateId::KobBid) => match (order.budget_rate, order.reserve, order.scale) {
                    (Some(rate), Some(rs), Some(scale)) if rate > 0 && scale > 0 => {
                        let budget = (*value as i128 - rs as i128).max(0);
                        (Some((budget * scale as i128 / rate as i128).min(i64::MAX as i128) as i64), false)
                    }
                    _ => (None, false),
                },
                _ => (order.initial_amount.map(|i| i.saturating_sub(filled).max(0)), false),
            }
        }
    };
    let (last_block, last_daa) = last.unwrap_or((0, 0));
    conn.prepare_cached(concat!(
        "INSERT OR REPLACE INTO order_state (order_id, status, filled_amount, remaining_amount, amount_exact, cur_txid, cur_idx, cur_value, state_known, last_block, last_daa) VALUES (",
        order_of!("?1"),
        ",?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)"
    ))?
    .execute(params![
        &cov.0[..],
        status,
        filled,
        remaining,
        exact as i64,
        tip.as_ref().map(|t| t.0.clone()),
        tip.as_ref().map(|t| t.1),
        tip.as_ref().map(|t| t.2),
        tip.as_ref().map(|t| t.3.is_some()).unwrap_or(false) as i64,
        last_block,
        last_daa
    ])?;
    // An if-done entry with a stop is a stop order until it is armed. Nothing fills it at its limit
    // before trigger evidence in the same transaction, see `docs/spec/matcher.md` §4. So it is in
    // no KAS book, depth or count, where its limit would read as resting liquidity. The limit of a
    // sell-stop entry sits below the market and would look like a crossed ask. Once armed, it
    // auctions in its book. The flag follows the tip state both ways, reorgs included.
    if matches!(order.template.base(), TemplateId::KobIfdAsk | TemplateId::KobIfdBid) {
        if let Some(known) = tip.as_ref().and_then(|t| t.3.as_ref()).and_then(|s| AnyState::decode(order.template, s).ok()) {
            let unarmed_stop = match &known {
                AnyState::KobIfdAsk(a) | AnyState::KobIfdAskKron(a) => a.entry_stop > 0 && a.armed == 0,
                AnyState::KobIfdBid(b) | AnyState::KobIfdBidKron(b) => b.entry_stop > 0 && b.armed == 0,
                _ => false,
            };
            conn.prepare_cached("UPDATE orders SET in_book = ?1 WHERE covenant_id = ?2 AND in_book != ?1")?
                .execute(params![(!unarmed_stop) as i64, &cov.0[..]])?;
        }
    }
    Ok(())
}

struct OrderFull {
    template: TemplateId,
    initial_amount: Option<i64>,
    budget_rate: Option<i64>,
    reserve: Option<i64>,
    scale: Option<i64>,
}

fn load_order_full(conn: &Connection, cov: &Hash32) -> DbResult<Option<OrderFull>> {
    let r = conn
        .prepare_cached("SELECT contract, initial_amount, budget_rate, reserve, scale FROM orders WHERE covenant_id = ?1")?
        .query_row([&cov.0[..]], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .optional()?;
    Ok(r.and_then(|(name, initial_amount, budget_rate, reserve, scale)| {
        Some(OrderFull { template: TemplateId::from_name(&name)?, initial_amount, budget_rate, reserve, scale })
    }))
}

/// Undoes everything one chain block did. The block must be the newest stored one.
///
/// It returns whether the block had changed any KOB row. A reorg that reverts only unrelated
/// blocks is not worth a record-log frame.
pub fn revert_block(conn: &Connection, seq: i64, delta: &mut Delta) -> DbResult<bool> {
    let mut changed = 0usize;
    let mut affected: BTreeSet<Hash32> = BTreeSet::new();
    let mut collect = |sql: &str| -> DbResult<()> {
        let mut st = conn.prepare_cached(sql)?;
        let rows = st.query_map([seq], |r| hash_at(r, 0))?;
        for r in rows {
            affected.insert(r?);
        }
        Ok(())
    };
    collect("SELECT DISTINCT o.covenant_id FROM order_events e JOIN orders o ON o.id = e.order_id WHERE e.block_seq = ?1")?;
    collect(
        "SELECT o.covenant_id FROM order_utxos u JOIN orders o ON o.id = u.order_id WHERE u.created_block = ?1 OR u.spent_block = ?1",
    )?;
    collect("SELECT covenant_id FROM orders WHERE genesis_block = ?1")?;
    collect(
        "SELECT o.covenant_id FROM token_utxos t JOIN orders o ON o.id = t.order_id WHERE t.created_block = ?1 OR t.spent_block = ?1",
    )?;
    // A holding that a reverted block created or spent belongs to a token whose holders' view
    // changes. Owners are not always orders.
    let mut holding_tokens: BTreeSet<Hash32> = BTreeSet::new();
    {
        let mut st =
            conn.prepare_cached("SELECT DISTINCT i.h FROM token_holdings t JOIN ids i ON i.id = t.token_id WHERE t.created_block = ?1 OR t.spent_block = ?1")?;
        for r in st.query_map([seq], |r| hash_at(r, 0))? {
            holding_tokens.insert(r?);
        }
    }
    // The tokens whose books change.
    let mut tokens: BTreeSet<Hash32> = BTreeSet::new();
    for cov in &affected {
        if let Some(o) = load_order(conn, cov)? {
            if let Some(t) = o.token {
                tokens.insert(t);
            }
            tokens.extend(o.quote);
        }
    }
    // In-place amends of the block: the orders take back the terms they replaced. One statement
    // handles all of them, because a block can hold hundreds of thousands. They come from the
    // unlisting of the orders of a token when a program is first proved, see
    // `Processor::unlist_conflicting`. A row at a time is far too slow.
    //
    // An order amended twice in the block takes the terms of its OLDEST row, which is what it
    // applied newest first. Its min_fill is the oldest one that was recorded.
    changed += conn.execute(
        "WITH first AS (SELECT MIN(id) AS id FROM order_amends WHERE block_seq = ?1 GROUP BY order_id)          UPDATE orders SET price = a.price, tip = a.tip, tif = a.tif, expiry_daa = a.expiry_daa, active_from = a.active_from,                 deadline = a.deadline, listed = a.listed, unlisted_reason = a.unlisted_reason, budget_rate = a.budget_rate,                 reserve = a.reserve          FROM order_amends a WHERE a.id IN (SELECT id FROM first) AND orders.id = a.order_id",
        [seq],
    )?;
    changed += conn.execute(
        "WITH first AS (SELECT MIN(id) AS id FROM order_amends WHERE block_seq = ?1 AND min_fill IS NOT NULL GROUP BY order_id)          UPDATE orders SET min_fill = a.min_fill FROM order_amends a WHERE a.id IN (SELECT id FROM first) AND orders.id = a.order_id",
        [seq],
    )?;
    changed += conn.execute("DELETE FROM order_amends WHERE block_seq = ?1", [seq])?;
    // The candle buckets of the fills about to go. `candles::refresh` recomputes them before the
    // transaction commits.
    super::candles::mark_block(conn, seq)?;
    changed += conn.execute("DELETE FROM order_events WHERE block_seq = ?1", [seq])?;
    changed += conn.execute("DELETE FROM pair_fills WHERE block_seq = ?1", [seq])?;
    changed += conn.execute("DELETE FROM executor_txs WHERE block_seq = ?1", [seq])?;
    changed += super::outputs::revert(conn, seq)?;
    changed += conn.execute("DELETE FROM order_utxos WHERE created_block = ?1", [seq])?;
    changed += conn.execute(
        "UPDATE order_utxos SET spent_block = NULL, spent_txid = NULL, spent_entry = NULL, spent_amount = NULL WHERE spent_block = ?1",
        [seq],
    )?;
    changed += conn.execute("DELETE FROM token_utxos WHERE created_block = ?1", [seq])?;
    changed += conn.execute("UPDATE token_utxos SET spent_block = NULL, spent_txid = NULL WHERE spent_block = ?1", [seq])?;
    changed += conn.execute("DELETE FROM token_holdings WHERE created_block = ?1", [seq])?;
    changed += conn.execute("UPDATE token_holdings SET spent_block = NULL, spent_tx_id = NULL WHERE spent_block = ?1", [seq])?;
    changed += conn.execute("DELETE FROM token_events WHERE block_seq = ?1", [seq])?;
    changed += restore_demoted(conn, seq)?;
    changed += conn.execute("DELETE FROM rejects WHERE block_seq = ?1", [seq])?;
    // The state rows of the orders this block created go with them. A row left would name an order
    // that is gone.
    changed += conn.execute("DELETE FROM order_state WHERE order_id IN (SELECT id FROM orders WHERE genesis_block = ?1)", [seq])?;
    changed += conn.execute("DELETE FROM orders WHERE genesis_block = ?1", [seq])?;
    changed += super::kcc23::revert(conn, seq)?;
    changed += super::prev_txs::revert(conn, seq)?;
    conn.execute("DELETE FROM blocks WHERE seq = ?1", [seq])?;
    for cov in &affected {
        refresh_order_state(conn, cov)?;
        delta.orders.insert(*cov);
    }
    delta.tokens.extend(tokens);
    delta.tokens.extend(holding_tokens);
    Ok(changed > 0)
}

impl From<crate::hex::HexError> for DbError {
    fn from(e: crate::hex::HexError) -> Self {
        DbError::Invalid(e.to_string())
    }
}

/// Outcome counters of operator operations.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpReport {
    /// Orders imported, or revived at a node-verified continuation.
    pub imported: u64,
    /// Imports that named an order this store already has.
    pub already_known: u64,
    /// Orders closed by a gap reconciliation.
    pub closed: u64,
    /// Orders that continued under a new script and were adopted.
    pub adopted: u64,
    /// One message per rejected operation.
    pub rejected: Vec<String>,
}

impl Processor {
    /// Applies one operator operation: a recovery import, a gap close or a gap adoption.
    ///
    /// All of them stamp block 0, which is never reverted.
    pub fn apply_op(&self, conn: &Connection, op: &LogOp, cursor_daa: u64, delta: &mut Delta, rep: &mut OpReport) -> DbResult<()> {
        match op {
            LogOp::Import { template: tid, state, covenant_id, txid, index, value, spk, daa, custody, parent, prefund, bought } => {
                let label = covenant_id.to_hex();
                let Ok(st) = AnyState::decode(*tid, state) else {
                    rep.rejected.push(format!("{label}: state does not decode"));
                    return Ok(());
                };
                if !model::is_order(st.template_id()) {
                    rep.rejected.push(format!("{label}: not an order template"));
                    return Ok(());
                }
                if spk_bytes(&st.spk()) != *spk {
                    rep.rejected.push(format!("{label}: state does not match the script"));
                    return Ok(());
                }
                // The token of each custody. It is the token of the order for a KAS kind, or the
                // token of that part of `AnyState::custodies`.
                let part_tokens = custody_part_tokens(&st);
                let to_new = |c: &super::recordlog::ImportCustody, k: usize| NewCustody {
                    txid: c.txid,
                    index: c.index,
                    value: c.value,
                    amount: c.amount,
                    token: if st.is_pair() { part_tokens.get(k).map(|t| t.0) } else { None },
                };
                let cust = custody.as_ref().map(|c| to_new(c, 0));
                let pre = prefund.as_ref().map(|c| to_new(c, 1));
                let ext = custody.as_ref().map(|c| c.ext.0);
                if order_exists(conn, covenant_id)? {
                    // A known order with no live output was closed by a gap reconciliation. It
                    // continued under a new script that the indexer never saw, for example after a
                    // partial fill. It is revived from the node-verified continuation: the node
                    // holds an output of this covenant id at this script, which only the lineage of
                    // the order itself can produce.
                    match self.revive(conn, delta, covenant_id, &st, *txid, *index, *value, spk, *daa, cust.as_ref(), ext)? {
                        true => {
                            rep.imported += 1;
                            if let Some(b) = bought {
                                self.import_bought(conn, delta, covenant_id, &st, b, *daa)?;
                            }
                        }
                        false => rep.already_known += 1,
                    }
                    return Ok(());
                }
                // An exit names its entry. Only an entry this indexer knows counts, and otherwise
                // the exit is imported as an order of its own.
                let parent = match parent {
                    Some(p) if order_exists(conn, p)? => Some(*p),
                    _ => None,
                };
                let bought_of = bought.as_ref().map(|b| (st.clone(), b));
                match self.create_order(
                    conn,
                    delta,
                    NewOrder {
                        state: st,
                        covenant_id: *covenant_id,
                        txid: *txid,
                        out_index: *index,
                        out_value: *value,
                        out_spk: spk.clone(),
                        block_seq: 0,
                        daa: *daa,
                        ts: 0,
                        tx_pos: 0,
                        parent,
                        deadline: None,
                        custody: cust,
                        prefund: pre,
                        ext_commit: ext,
                        origin: "import",
                        inherit_listed: None,
                    },
                )? {
                    CreateOutcome::Created => {
                        rep.imported += 1;
                        if let Some((st, b)) = bought_of {
                            self.import_bought(conn, delta, covenant_id, &st, b, *daa)?;
                        }
                    }
                    CreateOutcome::Rejected(r) if r == "duplicate_covenant" => rep.already_known += 1,
                    CreateOutcome::Rejected(r) => rep.rejected.push(format!("{label}: {r}")),
                }
            }
            LogOp::HistoryFrom { daa } => {
                let now = super::ingest::history_from_daa(conn)?.map_or(*daa, |d| d.max(*daa));
                super::db::meta_set(conn, "history_from_daa", &now.to_string())?;
            }
            LogOp::CloseGap { txid, index, covenant_id } => {
                let n = conn
                    .prepare_cached("UPDATE order_utxos SET spent_block = 0, spent_entry = 'gap' WHERE txid = ?1 AND idx = ?2 AND spent_block IS NULL")?
                    .execute(params![&txid.0[..], index])?;
                if n > 0 {
                    conn.prepare_cached(concat!(
                        "UPDATE token_utxos SET spent_block = 0 WHERE order_id = ",
                        order_of!("?1"),
                        " AND spent_block IS NULL"
                    ))?
                    .execute([&covenant_id.0[..]])?;
                    conn.prepare_cached(concat!(
                        "UPDATE token_holdings SET spent_block = 0 WHERE owner_id = ",
                        id_of!("?1"),
                        " AND role_code IN (1, 2, 3) AND spent_block IS NULL"
                    ))?
                    .execute([&covenant_id.0[..]])?;
                    self.gap_event(conn, covenant_id, txid, cursor_daa, "unknown", true, json!({"reason": "gap_close"}))?;
                    refresh_order_state(conn, covenant_id)?;
                    delta.orders.insert(*covenant_id);
                    if let Some(t) = load_order(conn, covenant_id)?.and_then(|o| o.token) {
                        delta.tokens.insert(t);
                    }
                    rep.closed += 1;
                }
            }
            LogOp::Adopt { covenant_id, old_txid, old_index, txid, index, value, spk, daa, custody, keep } => {
                let state: Option<Vec<u8>> = conn
                    .prepare_cached(concat!(
                        "SELECT kob_ustate(u.state, (SELECT ",
                        sql_genesis!("g"),
                        " FROM orders g",
                        sql_order_ids!("g"),
                        " WHERE g.id = u.order_id)) \
                             FROM order_utxos u WHERE u.txid = ?1 AND u.idx = ?2 AND u.spent_block IS NULL"
                    ))?
                    .query_row(params![&old_txid.0[..], old_index], |r| r.get(0))
                    .optional()?
                    .flatten();
                let n = conn
                    .prepare_cached("UPDATE order_utxos SET spent_block = 0, spent_entry = 'gap' WHERE txid = ?1 AND idx = ?2 AND spent_block IS NULL")?
                    .execute(params![&old_txid.0[..], old_index])?;
                if n > 0 {
                    // The token UTXOs owned by the order that the node no longer has are closed.
                    // The ones it still holds stay, because the reconciliation checked each at the
                    // script its proven state produces.
                    let kept: HashSet<(Hash32, u32)> = keep.iter().copied().collect();
                    let owned: Vec<(Hash32, u32)> = {
                        let mut st = conn.prepare_cached(concat!(
                            "SELECT txid, idx FROM token_utxos WHERE order_id = ",
                            order_of!("?1"),
                            " AND spent_block IS NULL"
                        ))?;
                        let rows = st.query_map([&covenant_id.0[..]], |r| Ok((hash_at(r, 0)?, r.get::<_, u32>(1)?)))?;
                        rows.collect::<rusqlite::Result<_>>()?
                    };
                    for (t, i) in owned.into_iter().filter(|o| !kept.contains(o)) {
                        conn.prepare_cached(
                            "UPDATE token_utxos SET spent_block = 0 WHERE txid = ?1 AND idx = ?2 AND spent_block IS NULL",
                        )?
                        .execute(params![&t.0[..], i])?;
                        conn.prepare_cached(concat!(
                            "UPDATE token_holdings SET spent_block = 0 WHERE tx_id = ",
                            tx_of!("?1"),
                            " AND idx = ?2 AND role_code IN (1, 2, 3) AND spent_block IS NULL"
                        ))?
                        .execute(params![&t.0[..], i])?;
                    }
                    // The DAA of the output itself, which the refund and kill times count from. An
                    // operation without it falls back to the cursor's.
                    let udaa = daa.unwrap_or(cursor_daa);
                    self.insert_utxo(conn, covenant_id, txid, *index, *value, spk, state.as_deref(), 0, udaa)?;
                    let tid = load_order(conn, covenant_id)?.map(|o| o.template);
                    let st = match (tid, state.as_deref()) {
                        (Some(t), Some(s)) => AnyState::decode(t, s).ok(),
                        _ => None,
                    };
                    if let (Some(c), Some(st)) = (custody, st) {
                        // The token of the first custody. For a pair order it is the first of
                        // `AnyState::custodies`, in either token.
                        let token = custody_part_tokens(&st).first().map(|t| t.0).unwrap_or(Hash32(st.token_cov_id()));
                        let live = conn
                            .prepare_cached("SELECT 1 FROM token_utxos WHERE txid = ?1 AND idx = ?2 AND spent_block IS NULL")?
                            .exists(params![&c.txid.0[..], c.index])?;
                        if !live {
                            conn.prepare_cached(concat!(
                                "INSERT INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa) VALUES (?1,?2,?3,",
                                order_of!("?4"),
                                ",?5,?6,'custody',0,?7) \
                                 ON CONFLICT(txid, idx) DO UPDATE SET spent_block = NULL, spent_txid = NULL, role = 'custody'"
                            ))?
                            .execute(params![&c.txid.0[..], c.index, intern(conn, &token.0)?, &covenant_id.0[..], c.amount, c.value as i64, sql_int(udaa)])?;
                            let nc = NewCustody { txid: c.txid, index: c.index, value: c.value, amount: c.amount, token: Some(token) };
                            self.custody_holding(conn, covenant_id, &st, &nc, Some(c.ext.0), 0, udaa)?;
                        }
                    }
                    self.gap_event(conn, covenant_id, txid, cursor_daa, "update", false, json!({"reason": "gap_adopt"}))?;
                    refresh_order_state(conn, covenant_id)?;
                    delta.orders.insert(*covenant_id);
                    if let Some(t) = load_order(conn, covenant_id)?.and_then(|o| o.token) {
                        delta.tokens.insert(t);
                    }
                    rep.adopted += 1;
                }
            }
        }
        Ok(())
    }

    /// Stores the node-verified bought-custody of an imported mode-1 order as a chain fill stores it:
    /// a `token_utxos` row of role [`ROLE_BOUGHT`] and its proven holding. Only the exact one the
    /// state requires is kept ([`delivery::is_bought_custody`]), at block 0 like every import.
    fn import_bought(
        &self,
        conn: &Connection,
        delta: &mut Delta,
        cov: &Hash32,
        st: &AnyState,
        c: &super::recordlog::ImportCustody,
        daa: u64,
    ) -> DbResult<()> {
        let Some(want) = delivery::bought_token(st) else { return Ok(()) };
        let Some(tt) = kob_protocol::artifacts::token_template_by_hash(&want.tpl_hash).filter(|t| Some(t.family) == want.family)
        else {
            return Ok(());
        };
        let token = Hash32(want.token);
        let held = super::record::HeldOut {
            out: c.index,
            program: tt.id,
            state: kob_protocol::state::TokenState::custody(tt.family, c.amount, cov.0, c.ext.0),
        };
        if !delivery::is_bought_custody(st, cov, &token, c.amount, Some(&held)) || has_live_role(conn, cov, ROLE_BOUGHT)? {
            return Ok(());
        }
        let n = conn
            .prepare_cached(concat!(
                "INSERT INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa) VALUES (?1,?2,?3,",
                order_of!("?4"),
                ",?5,?6,?7,0,?8) ON CONFLICT(txid, idx) DO UPDATE SET spent_block = NULL, spent_txid = NULL, role = excluded.role \
                 WHERE token_utxos.order_id = excluded.order_id"
            ))?
            .execute(params![&c.txid.0[..], c.index, intern(conn, &token.0)?, &cov.0[..], c.amount, c.value as i64, ROLE_BOUGHT, sql_int(daa)])?;
        if n == 0 {
            return Ok(());
        }
        delete_holding(conn, &c.txid, c.index)?;
        self.insert_holding(conn, &c.txid, c.index, &token, tt.id, &held.state, c.value, ROLE_BOUGHT, 0, daa)?;
        delta.tokens.insert(token);
        delta.orders.insert(*cov);
        Ok(())
    }

    /// Revives a known order without a live output at a node-verified continuation.
    ///
    /// Every output of such an order is closed, for example by `CloseGap`. The output and its
    /// custody become live again, and an `update` event marks the import. It returns `false`, with
    /// nothing changed, when the order still has a live output or the template differs.
    ///
    /// A state of other terms than the stored ones comes from a cancel of the maker. Its AMEND record, if there was one, is
    /// in the gap, so it is unproven as on the chain: the output is live again, and its state stays unknown.
    #[allow(clippy::too_many_arguments)]
    fn revive(
        &self,
        conn: &Connection,
        delta: &mut Delta,
        cov: &Hash32,
        st: &AnyState,
        txid: Hash32,
        index: u32,
        value: u64,
        spk: &[u8],
        daa: u64,
        custody: Option<&NewCustody>,
        ext: Option<[u8; 32]>,
    ) -> DbResult<bool> {
        let Some(order) = load_order_full(conn, cov)? else { return Ok(false) };
        if order.template != st.template_id() {
            return Ok(false);
        }
        let live = conn
            .prepare_cached(concat!("SELECT 1 FROM order_utxos WHERE order_id = ", order_of!("?1"), " AND spent_block IS NULL"))?
            .exists([&cov.0[..]])?;
        if live {
            return Ok(false);
        }
        let state = st.encode();
        conn.prepare_cached("DELETE FROM order_utxos WHERE txid = ?1 AND idx = ?2")?.execute(params![&txid.0[..], index])?;
        let proven = has_stored_terms(conn, cov, st)?;
        self.insert_utxo(conn, cov, &txid, index, value, spk, proven.then_some(&state[..]), 0, daa)?;
        let token = Hash32(st.token_cov_id());
        if let Some(c) = custody {
            conn.prepare_cached(concat!(
                "INSERT INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa) VALUES (?1,?2,?3,",
                order_of!("?4"),
                ",?5,?6,'custody',0,?7) \
                 ON CONFLICT(txid, idx) DO UPDATE SET spent_block = NULL, spent_txid = NULL"
            ))?
            .execute(params![&c.txid.0[..], c.index, intern(conn, &c.token.unwrap_or(token).0)?, &cov.0[..], c.amount, c.value as i64, sql_int(daa)])?;
            let ext = match ext {
                Some(e) => Some(e),
                None => order_ext_commit(conn, cov)?,
            };
            self.custody_holding(conn, cov, st, c, ext, 0, daa)?;
        }
        let kind = if proven { "update" } else { "cancel" };
        self.gap_event(conn, cov, &txid, daa, kind, false, json!({"reason": "import_revive"}))?;
        refresh_order_state(conn, cov)?;
        delta.orders.insert(*cov);
        delta.tokens.insert(token);
        Ok(true)
    }

    /// Applies a user-lane transaction (`record::user_lane`, R9-K, `docs/spec/indexer-lanes.md`): every tracked output it
    /// spends is closed, and nothing it creates is tracked.
    ///
    /// An order is closed by a closing `unknown` event whose detail is `{"reason": "spent_on_other_lane", "lane",
    /// "remainder": [..]}`: its status reads `closed`, and the order view shows the lane end
    /// (`reads::OrderView::lane_end`). The remainder lists every output of the transaction that carries the order's
    /// covenant id, with the state the spend left there when the processor can prove it from the output's script (as
    /// for a native continuation, [`Processor::derive_after`]). That is what the maker hands to `kobd db import-orders`
    /// or `kob recover` to take it back. The order's live custody and holdings are closed with it, as at a gap. A token
    /// UTXO or holding spent on its own is marked spent by the transaction.
    ///
    /// A transaction that cannot exist on chain ([`cannot_exist_on_other_lane`]) changes nothing and is logged. Its lane
    /// is not proven, so only the node vouches for it.
    fn apply_other_lane(
        &self,
        conn: &Connection,
        ctx: &BlockCtx<'_>,
        rec: &TxRecord,
        lane: [u8; 4],
        delta: &mut Delta,
    ) -> DbResult<()> {
        let txid = rec.txid;
        if let Some(why) = cannot_exist_on_other_lane(conn, rec)? {
            note_impossible_other_lane(&txid, why);
            return Ok(());
        }
        let seq = ctx.seq;
        let daa = ctx.header.daa_score;
        for (i, inp) in rec.inputs.iter().enumerate() {
            let Some(u) = load_order_utxo(conn, &inp.txid, inp.index)? else {
                conn.prepare_cached(
                    "UPDATE token_utxos SET spent_block = ?1, spent_txid = ?2 WHERE txid = ?3 AND idx = ?4 AND spent_block IS NULL",
                )?
                .execute(params![seq, &txid.0[..], &inp.txid.0[..], inp.index])?;
                spend_holding(conn, seq, &txid, &inp.txid, inp.index)?;
                continue;
            };
            let cov = u.covenant_id;
            let spent = Self::spent_view(conn, rec, i, u)?;
            let remainder: Vec<serde_json::Value> = rec
                .outputs
                .iter()
                .enumerate()
                .filter(|(_, o)| o.cov.is_some_and(|(_, c)| c == cov))
                .map(|(k, o)| {
                    let after = spent.as_ref().and_then(|s| self.derive_after(s, &o.spk, &[], rec));
                    json!({
                        "txid": txid.to_hex(),
                        "index": k,
                        "value": o.value.to_string(),
                        "amount_left": after.as_ref().and_then(|a| a.amount_left()).map(|a| a.to_string()),
                        "state": after.as_ref().map(|a| crate::hex::encode(&a.encode())),
                    })
                })
                .collect();
            conn.prepare_cached(
                "UPDATE order_utxos SET spent_block = ?1, spent_txid = ?2, spent_entry = 'other_lane' WHERE txid = ?3 AND idx = ?4 AND spent_block IS NULL",
            )?
            .execute(params![seq, &txid.0[..], &inp.txid.0[..], inp.index])?;
            // Its live custody, bought-custody and strays end with it, as at a gap: the remainder, if any, is the
            // maker's to import.
            conn.prepare_cached(concat!(
                "UPDATE token_utxos SET spent_block = ?1, spent_txid = ?2 WHERE order_id = ",
                order_of!("?3"),
                " AND spent_block IS NULL"
            ))?
            .execute(params![seq, &txid.0[..], &cov.0[..]])?;
            conn.prepare_cached(concat!(
                "UPDATE token_holdings SET spent_block = ?1, spent_tx_id = ?2 WHERE owner_id = ",
                id_of!("?3"),
                " AND role_code IN (1, 2, 3) AND spent_block IS NULL"
            ))?
            .execute(params![seq, intern_tx(conn, &txid.0)?, &cov.0[..]])?;
            let (token, side) = load_order(conn, &cov)?.map(|o| (o.token, o.side)).unwrap_or((None, 0));
            conn.prepare_cached(concat!(
                "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, closes, detail) VALUES (",
                order_of!("?1"),
                ", ?2, ?3, ?4, ?5, ?6, 'unknown', ?7, ?8, 1, kob_dpack(?9, 'unknown'))"
            ))?
            .execute(params![
                &cov.0[..],
                seq,
                sql_int(daa),
                sql_int(ctx.header.timestamp),
                &txid.0[..],
                rec.pos,
                token.map(|t| intern(conn, &t.0)).transpose()?,
                side as i64,
                json!({
                    "reason": LANE_END_REASON,
                    "lane": crate::hex::encode(&lane),
                    "note": "spent by a transaction on another lane: a remainder may exist on chain",
                    "remainder": remainder,
                })
                .to_string()
            ])?;
            refresh_order_state(conn, &cov)?;
            delta.orders.insert(cov);
            if let Some(t) = token {
                delta.tokens.insert(t);
            }
        }
        Ok(())
    }

    fn gap_event(
        &self,
        conn: &Connection,
        cov: &Hash32,
        txid: &Hash32,
        daa: u64,
        kind: &str,
        closes: bool,
        detail: serde_json::Value,
    ) -> DbResult<()> {
        let (token, side) = load_order(conn, cov)?.map(|o| (o.token, o.side)).unwrap_or((None, 0));
        conn.prepare_cached(concat!(
            "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, closes, detail) VALUES (",
            order_of!("?1"),
            ", 0, ?2, 0, ?3, 0, ?4, ?5, ?6, ?7, kob_dpack(?8, ?4))"
        ))?
        .execute(params![
            &cov.0[..],
            sql_int(daa),
            &txid.0[..],
            kind,
            token.map(|t| intern(conn, &t.0)).transpose()?,
            side as i64,
            closes as i64,
            detail.to_string()
        ])?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Trigger evidence.

/// The side and quote of a plain resting `KobAsk` or `KobBid` whose revealed spend is a fill.
///
/// Both families count, and the fill has `n > 0`. That input offers the side and quote as trigger
/// evidence to the conditional orders and stop entries of the same transaction. The side is
/// [`kob_protocol::state::SIDE_ASK`] when a resting ask was filled, and
/// [`kob_protocol::state::SIDE_BID`] for a resting bid. The other rules of the covenants, which
/// are exposure, `minTouch` base units of an order of the same scale, and no decay, are theirs to
/// enforce. The indexer only reads which input the order named.
fn evidence_touch(r: &Reveal) -> Option<(i64, i64)> {
    if !matches!(r.nb(), Some(Nb::Fill(n)) if n > 0) {
        return None;
    }
    match AnyState::decode(r.template, &r.state).ok()? {
        AnyState::KobAsk(s) | AnyState::KobAskKron(s) => Some((kob_protocol::state::SIDE_ASK, s.price)),
        AnyState::KobBid(s) | AnyState::KobBidKron(s) => Some((kob_protocol::state::SIDE_BID, s.price)),
        _ => None,
    }
}

/// The input index of the trigger evidence that the spend of an order names.
///
/// It is the `ev` argument of an `update`, which is an arm or a trailing ratchet. It is also the
/// `ev` argument of a fill that triggers an unarmed stop leg or an unarmed stop entry:
/// - `KobCondAsk.settle(n, tk, _, 1, ev, tk, t)`
/// - `KobCondBid.settle(n, tok, 1, ev, t)`
/// - `KobIfdBid.fill(.., ev, t)`
/// - `KobIfdAsk.settle(.., ev, tk, t)`
///
/// It is `None` for every other spend: an armed stop, a take-profit leg or a limit entry.
fn evidence_input(before: &AnyState, r: &Reveal, act: Act) -> Option<usize> {
    let ev = match act {
        Act::Update => r.int(0),
        Act::Fill(_) => match before {
            AnyState::KobCondAsk(c) | AnyState::KobCondAskKron(c) if c.armed == 0 && r.int(3) == Some(1) => r.int(4),
            AnyState::KobCondBid(c) | AnyState::KobCondBidKron(c) if c.armed == 0 && r.int(2) == Some(1) => r.int(3),
            AnyState::KobIfdBid(b) | AnyState::KobIfdBidKron(b) if b.entry_stop > 0 && b.armed == 0 => r.int(5),
            AnyState::KobIfdAsk(a) | AnyState::KobIfdAskKron(a) if a.entry_stop > 0 && a.armed == 0 => r.int(6),
            _ => None,
        },
        _ => None,
    }?;
    usize::try_from(ev).ok()
}

/// The `detail.evidence` of an event.
///
/// It holds the evidence input, the covenant id of its order and, when its spend is revealed, its
/// side and quote.
fn evidence_detail(rec: &TxRecord, k: usize) -> serde_json::Value {
    let Some(inp) = rec.inputs.get(k) else { return json!({ "input": k }) };
    let mut v = json!({ "input": k, "order": inp.cov.map(|c| c.to_hex()) });
    if let Some((side, price)) = inp.reveal.as_ref().and_then(evidence_touch) {
        v["side"] = json!(side);
        v["price"] = json!(price.to_string());
    }
    v
}

// ---------------------------------------------------------------------------------------------
// Pair orders: trigger evidence, fill rows and counterparty. Pair fills have no KAS price.

/// Argument indices `(evA, evB, evMode)` of a pair conditional's `settle` (fill and update alike).
const PAIR_EV_COND: (usize, usize, usize) = (7, 8, 10);
/// Argument indices `(evA, evB, evMode)` of a pair entry's `fill` (fill and update alike).
const PAIR_EV_IFD: (usize, usize, usize) = (9, 10, 12);

/// The pair trigger evidence that a pair spend names, and its input indices.
///
/// There are two modes:
/// - Mode 0: a plain resting KAS-book order of A (`evA`) and one of B (`evB`) filled in the
///   transaction, with the quotes `a` and `b`.
/// - Mode 1: a resting `KobPair` of the pair (`evA`) filled in the transaction, with its `price`.
///
/// The covenant checks the rest: tokens, sides, scales, exposure and minTouch. The indexer reads
/// what the spend named. It returns `None` when the named inputs reveal no such fill.
fn pair_evidence_of(rec: &TxRecord, r: &Reveal, (ia, ib, im): (usize, usize, usize)) -> Option<(PairEvidence, Vec<usize>)> {
    let ka = usize::try_from(r.int(ia)?).ok()?;
    let ra = rec.inputs.get(ka)?.reveal.as_ref()?;
    match r.int(im)? {
        0 => {
            let kb = usize::try_from(r.int(ib)?).ok()?;
            let rb = rec.inputs.get(kb)?.reveal.as_ref()?;
            let (_, a) = evidence_touch(ra)?;
            let (_, b) = evidence_touch(rb)?;
            Some((PairEvidence::KasBooks { a, b }, vec![ka, kb]))
        }
        1 => {
            if !matches!(ra.nb(), Some(Nb::Fill(n)) if n > 0) {
                return None;
            }
            match AnyState::decode(ra.template, &ra.state).ok()? {
                AnyState::KobPair(p) => Some((PairEvidence::Pair { price: p.price }, vec![ka])),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The `detail.evidence` of a pair order's spend that used trigger evidence.
///
/// That is an update, a fill of an unarmed stop leg or a fill of an unarmed stop entry. The value
/// is `{"mode": 0 | 1, "inputs": [..], "orders": [..], ...}`. Mode 0 adds `"a"` and `"b"`, the two
/// KAS quotes. Mode 1 adds `"price"`, the quote in B per whole A of the resting pair order.
fn pair_evidence_detail(rec: &TxRecord, before: &AnyState, r: &Reveal, act: Act) -> Option<serde_json::Value> {
    let idx = match (before, act) {
        (AnyState::KobCondPair(_), Act::Update) => PAIR_EV_COND,
        (AnyState::KobCondPair(c), Act::Fill(_)) if c.armed == 0 && r.int(6) == Some(1) => PAIR_EV_COND,
        (AnyState::KobIfdPair(_), Act::Update) => PAIR_EV_IFD,
        (AnyState::KobIfdPair(e), Act::Fill(_)) if e.entry_stop > 0 && e.armed == 0 => PAIR_EV_IFD,
        _ => return None,
    };
    let Some((ev, inputs)) = pair_evidence_of(rec, r, idx) else {
        return Some(json!({ "mode": r.int(idx.2), "input": r.int(idx.0), "input_b": r.int(idx.1) }));
    };
    let orders: Vec<Option<String>> = inputs.iter().map(|k| rec.inputs.get(*k).and_then(|i| i.cov).map(|c| c.to_hex())).collect();
    let mut v = json!({ "mode": ev.mode(), "inputs": inputs, "orders": orders });
    match ev {
        PairEvidence::KasBooks { a, b } => {
            v["a"] = json!(a.to_string());
            v["b"] = json!(b.to_string());
        }
        PairEvidence::Pair { price } => v["price"] = json!(price.to_string()),
    }
    Some(v)
}

/// The counterparty of a pair fill: `route`, `netting` or `inventory`.
///
/// It is `route` when the transaction also fills KAS-book orders of A or B. Any KAS-quoted kind
/// counts, and those fills record their own KAS trades. Otherwise it is `netting` when an opposite
/// pair order of the same pair (A, B) fills in the transaction. Otherwise it is `inventory`, the
/// own tokens of the filler.
pub fn pair_counterparty(rec: &TxRecord, self_input: usize, a: [u8; 32], b: [u8; 32], side: u8) -> &'static str {
    let mut netting = false;
    for (i, inp) in rec.inputs.iter().enumerate() {
        if i == self_input {
            continue;
        }
        let Some(r) = inp.reveal.as_ref() else { continue };
        if !matches!(r.nb(), Some(Nb::Fill(n)) if n > 0) {
            continue;
        }
        let Ok(st) = AnyState::decode(r.template, &r.state) else { continue };
        match st.pair_tokens() {
            None => {
                let t = st.token_cov_id();
                if t == a || t == b {
                    return "route";
                }
            }
            Some(p) => {
                if p.a.cov_id == a && p.b.cov_id == b && model::side_of(&st) != side {
                    netting = true;
                }
            }
        }
    }
    if netting {
        "netting"
    } else {
        "inventory"
    }
}

/// One pair fill, as the `pair_fills` row and the `detail.pair` of its event.
#[derive(Debug, Clone)]
struct PairFillRow {
    a: [u8; 32],
    b: [u8; 32],
    a_scale: i64,
    side: u8,
    amount_a: i64,
    /// B the maker received (ASK) or paid (BID).
    ///
    /// It is the `tOut` or `sOut` of the call for `KobPair` and `KobCondPair`, or `amt` for
    /// `KobIfdPair`.
    amount_b: Option<i64>,
    /// The order's quote at the fill, B base units per whole A.
    price: Option<i64>,
    tip_kas: Option<i64>,
    counterparty: &'static str,
}

impl PairFillRow {
    fn detail(&self) -> serde_json::Value {
        let (num, den) = self
            .price
            .and_then(|p| super::reads::reduce(p as i128, self.a_scale as i128))
            .map(|(n, d)| (Some(n.to_string()), Some(d.to_string())))
            .unwrap_or((None, None));
        json!({
            "side": if self.side == 1 { "ask" } else { "bid" },
            "base": crate::hex::encode(&self.a),
            "quote": crate::hex::encode(&self.b),
            "a_scale": self.a_scale,
            "amount_a": self.amount_a.to_string(),
            "amount_b": self.amount_b.map(|v| v.to_string()),
            "price": self.price.map(|v| v.to_string()),
            "price_num": num,
            "price_den": den,
            "tip_kas": self.tip_kas.map(|v| v.to_string()),
            "counterparty": self.counterparty,
            "price_source": "none",
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(
        &self,
        conn: &Connection,
        seq: i64,
        daa: i64,
        ts: i64,
        txid: &Hash32,
        tx_pos: i64,
        cov: &Hash32,
        template: TemplateId,
    ) -> DbResult<()> {
        conn.prepare_cached(concat!(
            "INSERT INTO pair_fills (block_seq, daa, ts, txid, tx_pos, order_id, contract, base_id, quote_id, side, \
             amount_a, amount_b, price, a_scale, tip_kas, counterparty, price_source) \
             VALUES (?1,?2,?3,?4,?5,",
            order_of!("?6"),
            ",?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,'none')"
        ))?
        .execute(params![
            seq,
            daa,
            ts,
            &txid.0[..],
            tx_pos,
            &cov.0[..],
            template.name(),
            intern(conn, &self.a[..])?,
            intern(conn, &self.b[..])?,
            self.side as i64,
            self.amount_a,
            self.amount_b,
            self.price,
            self.a_scale,
            self.tip_kas,
            self.counterparty
        ])?;
        Ok(())
    }
}

/// The pair fields of a fill of n base units of A by the pair order `before` at input `input`.
fn pair_fill_of(rec: &TxRecord, input: usize, before: &AnyState, r: &Reveal, n: i64, quote: Option<i64>) -> PairFillRow {
    let t = before.pair_tokens().expect("a pair order");
    let side = model::side_of(before);
    let (amount_b, tip_kas) = match before {
        AnyState::KobPair(p) => (if p.is_ask() { r.int(5) } else { r.int(4) }, guarded(|| p.tip_kas(n)).flatten()),
        AnyState::KobCondPair(c) => (if c.is_ask() { r.int(5) } else { r.int(4) }, guarded(|| c.tip_kas(n)).flatten()),
        AnyState::KobIfdPair(e) => (r.int(6), guarded(|| e.tip_kas(n)).flatten()),
        _ => (None, None),
    };
    PairFillRow {
        a: t.a.cov_id,
        b: t.b.cov_id,
        a_scale: t.a.scale,
        side,
        amount_a: n,
        amount_b,
        price: quote,
        tip_kas,
        counterparty: pair_counterparty(rec, input, t.a.cov_id, t.b.cov_id, side),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-order lookups of the write path go through the rows of the order itself.
    ///
    /// A plan that starts from a column that every order shares, such as `kind` or `spent_block`,
    /// reads the whole table on every fill and placement.
    #[test]
    fn per_order_queries_use_the_covenant_indexes() {
        let conn = crate::indexer::db::open_memory("testnet-10").unwrap();
        let plan = |sql: &str| -> String {
            let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let rows: Vec<String> = st.query_map([vec![0u8; 32]], |r| r.get::<_, String>(3)).unwrap().map(|r| r.unwrap()).collect();
            rows.join("; ")
        };
        let p = plan(FILLED_AMOUNT_SQL);
        assert!(p.contains("order_events_cov"), "{p}");
        let p = plan(LAST_EVENT_SQL);
        assert!(p.contains("order_events_cov (order_id=?"), "{p}");
        // The reads of every refresh are one seek each, whatever the order's history: the live UTXO
        // through the partial index of the unspent ones, and the closing event through the one of
        // the closing events. On `order_utxos_cov` and `order_events_cov` they read every UTXO and
        // every event the order ever had.
        let p = plan(TIP_UTXO_SQL);
        assert!(p.contains("order_utxos_live (order_id=?") && !p.contains("TEMP B-TREE"), "{p}");
        let p = plan(CLOSING_EVENT_SQL);
        assert!(p.contains("order_events_closes (order_id=?"), "{p}");
        let p = plan(LEFT_UNPROVEN_SQL);
        assert!(p.contains("order_events_unproven (order_id=?"), "{p}");
        let p = plan(STORED_FILLED_SQL);
        assert!(p.contains("order_state USING INTEGER PRIMARY KEY"), "{p}");
    }

    /// An order UTXO written again, as by its transaction applied twice (a reorg deeper than the
    /// window, or a lying node), stays spent. `INSERT OR REPLACE` reset it to unspent and brought
    /// the spent order back to the book. An unspent row is still replaced, and so is a spent one by
    /// a recovery operation, whose output the node verified as unspent.
    #[test]
    fn an_order_utxo_written_again_stays_spent() {
        let conn = crate::indexer::db::open_memory("testnet-10").unwrap();
        conn.execute_batch("INSERT INTO ids (id, h) VALUES (1, zeroblob(32)), (2, randomblob(32));").unwrap();
        let cov = Hash32([7; 32]);
        conn.execute(
            "INSERT INTO orders (id, covenant_id, contract, template_id, family, side, token_id, in_book, genesis_state, genesis_block, \
             genesis_daa, listed) VALUES (1, ?1, 'KobAsk', 1, 1, 1, 2, 1, zeroblob(8), 1, 1, 1)",
            [&cov.0[..]],
        )
        .unwrap();
        let p = crate::testkit::processor();
        let row = |txid: &Hash32| -> (Option<i64>, i64, i64) {
            conn.query_row(
                "SELECT spent_block, value, created_block FROM order_utxos WHERE txid = ?1 AND idx = 0",
                [&txid.0[..]],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        let (spent, live) = (Hash32([1; 32]), Hash32([2; 32]));
        for t in [&spent, &live] {
            p.insert_utxo(&conn, &cov, t, 0, 1_000, &[0, 0], None, 5, 50).unwrap();
        }
        conn.execute("UPDATE order_utxos SET spent_block = 6, spent_txid = x'09' WHERE txid = ?1", [&spent.0[..]]).unwrap();
        // The same outputs, applied again in a later block.
        for t in [&spent, &live] {
            p.insert_utxo(&conn, &cov, t, 0, 2_000, &[0, 0], None, 9, 90).unwrap();
        }
        assert_eq!(row(&spent), (Some(6), 1_000, 5), "a spent row stays spent");
        assert_eq!(row(&live), (None, 2_000, 9), "an unspent row is replaced");
        // A recovery operation (block 0) writes an output the node verified as unspent.
        p.insert_utxo(&conn, &cov, &spent, 0, 3_000, &[0, 0], None, 0, 95).unwrap();
        assert_eq!(row(&spent), (None, 3_000, 0));
    }

    /// A fill below `minFill` that left buying power for one more base unit ended a bid early (an
    /// older covenant's exemption); one that took all the buying power did not.
    #[test]
    fn a_bid_ended_by_a_short_fill_is_flagged() {
        // built by hand: the testkit's bid() reads the embedded artifacts' pinned hashes
        let b = BidState {
            maker: [2; 32],
            token_cov_id: [0x70; 32],
            token_tpl_hash: [0; 32],
            tpl_prefix_len: 0,
            tpl_suffix_len: 0,
            extension_commitment: [0xee; 32],
            scale: 1_000,
            min_fill: 1_000,
            price: 250_000_000,
            tip: 100_000,
            tif: 0,
            active_from: 0,
            expiry_daa: 400_000_000,
            refund_tip: 0,
            reserve: 0,
            delivery_carrier: 1_000_000_000,
            interval: 0,
            max_fill: 0,
            slope: 0,
            price_end: 0,
            decay_step: 1_000,
            mode: 0,
            recv_threshold: 0,
            topup_tip: 0,
            bought: 0,
        };
        let (n, unit) = (10, b.used(1).unwrap());
        let all = b.used(n).unwrap() + b.carrier_reserve() + b.reserve;
        assert!(bid_ended_short(&b, all + unit, n), "one more base unit was fundable");
        assert!(!bid_ended_short(&b, all + unit - 1, n), "the fill took all the buying power");
        assert!(!bid_ended_short(&b, all + 100 * unit, b.min_fill), "a fill of minFill is never short");
    }

    /// A bid whose closing fill was flagged short reads `closed` (partly filled), not `filled`.
    #[test]
    fn a_bid_ended_short_reads_closed() {
        let conn = crate::indexer::db::open_memory("testnet-10").unwrap();
        conn.execute_batch("INSERT INTO ids (id, h) VALUES (1, zeroblob(32)), (2, randomblob(32));").unwrap();
        for (k, detail, want) in [(1u8, r#"{"input":0,"ended_short":true}"#, "closed"), (2, r#"{"input":0}"#, "filled")] {
            let cov = Hash32([k; 32]);
            conn.execute(
                "INSERT INTO orders (id, covenant_id, contract, template_id, family, side, token_id, in_book, genesis_state, genesis_block, \
                 genesis_daa, listed) VALUES (?2, ?1, 'KobBid', 1, 1, 2, 2, 1, zeroblob(8), 1, 1, 1)",
                params![&cov.0[..], k as i64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, amount, closes, detail) \
                 VALUES (?1, 2, 2, 2, x'01', 0, 'fill', 22, 1, ?2)",
                params![k as i64, detail],
            )
            .unwrap();
            refresh_order_state(&conn, &cov).unwrap();
            let (status, filled): (String, i64) = conn
                .query_row("SELECT status, filled_amount FROM order_state WHERE order_id = ?1", [k as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!((status.as_str(), filled), (want, 22));
        }
    }

    /// A node's DAA score or time stamp above `i64::MAX` is stored as `i64::MAX`, not wrapped to a
    /// negative value that reads as long past.
    #[test]
    fn a_node_daa_past_i64_saturates() {
        assert_eq!(sql_int(u64::MAX), i64::MAX);
        assert_eq!(sql_int(1 << 63), i64::MAX);
        assert_eq!(sql_int(i64::MAX as u64), i64::MAX);
        assert_eq!(sql_int(42), 42);
        let conn = crate::indexer::db::open_memory("testnet-10").unwrap();
        let header =
            ChainBlockHeader { hash: Hash32([3; 32]), daa_score: u64::MAX, timestamp: u64::MAX, ..ChainBlockHeader::default() };
        crate::testkit::processor().extract_and_apply_block(&conn, &header, &[], &mut Delta::default()).unwrap();
        let daa: i64 = conn.query_row("SELECT daa FROM blocks WHERE hash = ?1", [&header.hash.0[..]], |r| r.get(0)).unwrap();
        assert_eq!(daa, i64::MAX);
    }
}
