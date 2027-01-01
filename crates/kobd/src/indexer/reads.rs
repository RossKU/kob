//! Read-side queries over the indexer database, used by the REST and WebSocket API.
//!
//! The conventions are a stable API contract:
//! - Ids, hashes and keys are lowercase hex.
//! - Every sompi amount (`value`, `payout`, `price`, `tip`, `budget_rate`, `reserve`, `cur_value`)
//!   and every token base-unit quantity (`amount`, `amount_left`, `filled_amount`,
//!   `initial_amount`, `min_fill`) is a decimal string, so that JavaScript clients cannot lose
//!   precision.
//! - Prices and tips are sompi per whole token, that is per `scale` base units of the order's
//!   token. `scale` is `10^decimals` of the token, at most `10^9`. The price of a pair order is
//!   token B base units per whole A.
//! - Scales, counts, DAA scores, block sequence numbers and indices are JSON numbers.
//! - Every view derived from a chain position carries `confirmations` (node DAA minus the DAA of
//!   the chain block) and `settled` (confirmations >= the configured settle depth). Both are
//!   `null` or `false` while the node's DAA is unknown.

use crate::hex::{self, Hash32};
use crate::indexer::db::{DbError, DbResult};
use crate::indexer::ids::{id_of, order_of, program_name, role_name, tx_hash, tx_of};
use crate::indexer::packed::{sql_genesis, sql_order_ids, sql_order_ids_more, sql_ustate, GENESIS_O, ORDER_IDS_O};
use crate::tokens::TokenAllowlist;
use kob_protocol::artifacts::TemplateId;
use kob_protocol::state::{armed_origin, AnyState};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// Most seconds the present of a public read ([`present_daa`]) runs ahead of the store's cursor: the lag tolerance a
/// following store keeps (90 s), at the network's DAA rate (900 DAA at 10 per second).
pub const PRESENT_AHEAD_MAX_SECS: u64 = 90;

/// The DAA score public reads take as the present: the store's own cursor (verified), advanced by
/// the wall-clock time since the cursor block's header time at the network's rate, never more than
/// [`PRESENT_AHEAD_MAX_SECS`] of it ahead of the cursor, and never behind it. A node's `virtual_daa_score` is a claim
/// nothing verifies, so no public answer depends on it: an auction's quote now, the rows a read takes as fillable or
/// expired, `confirmations` and `settled`. `None` while the store has no cursor (the reads then take the store's).
pub fn present_daa(cursor_daa: u64, cursor_time_ms: Option<u64>, daa_per_second: u64, now_ms: u64) -> Option<u64> {
    if cursor_daa == 0 {
        return None;
    }
    let ahead = cursor_time_ms.map_or(0, |t| now_ms.saturating_sub(t).saturating_mul(daa_per_second) / 1_000);
    Some(cursor_daa.saturating_add(ahead.min(PRESENT_AHEAD_MAX_SECS.saturating_mul(daa_per_second))))
}

/// Context for deriving `confirmations`, `settled` and `expired`.
#[derive(Debug, Clone, Copy)]
pub struct ReadCtx {
    /// The present DAA score of the read. Public reads take [`present_daa`] (`api::App::ctx`), never the node's claim;
    /// the field keeps its name for the internal readers that pass the node's position.
    pub node_daa: Option<u64>,
    /// Confirmations a view needs to count as settled.
    pub settle_depth_daa: u64,
    /// Wall clock in UTC unix seconds, for day-order deadlines.
    pub now_unix: Option<u64>,
}

impl ReadCtx {
    /// Node DAA minus `daa`, at least 0. `None` while the node's DAA is unknown.
    pub fn confirmations(&self, daa: i64) -> Option<i64> {
        self.node_daa.map(|n| (n as i64).saturating_sub(daa).max(0))
    }

    /// Whether `daa` has at least the settle depth of confirmations.
    pub fn settled(&self, daa: i64) -> bool {
        self.confirmations(daa).is_some_and(|c| c >= self.settle_depth_daa as i64)
    }

    /// The end of a rolling 24 h window, in ms.
    ///
    /// It is the newer of the newest chain block time the store holds an event for
    /// (`newest_event`) and the wall clock, so that the figures of a quiet market age out instead
    /// of standing still at its last event. `None` when neither is known.
    pub fn window_end(&self, newest_event: Option<i64>) -> Option<i64> {
        let clock = self.now_unix.map(|s| (s.min(i64::MAX as u64 / 1_000) as i64) * 1_000);
        newest_event.max(clock)
    }
}

fn hx(b: Vec<u8>) -> String {
    hex::encode(&b)
}

fn hxo(b: Option<Vec<u8>>) -> Option<String> {
    b.map(|b| hex::encode(&b))
}

/// A 64-bit amount (sompi or token base units) as a decimal string.
fn sompi(v: Option<i64>) -> Option<String> {
    v.map(|v| v.to_string())
}

/// A page of results with an opaque continuation cursor.
#[derive(Debug, Clone, Serialize)]
pub struct Page<T> {
    /// The rows of this page.
    pub items: Vec<T>,
    /// Cursor of the next page. `None` on the last page.
    pub next_cursor: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// Tokens

/// A token as `GET /v1/tokens` lists it.
#[derive(Debug, Clone, Serialize)]
pub struct TokenView {
    /// Ticker from the registry. Empty for a token of the open list.
    pub ticker: String,
    /// Covenant id of the token, hex.
    pub covenant_id: String,
    /// Template hash of the token's program, hex.
    pub template_hash: Option<String>,
    /// KCC-20 extension commitment, hex.
    pub extension_commitment: Option<String>,
    /// `kcc20` or `kron`, when the allowlist names the token's family.
    pub family: Option<&'static str>,
    /// Decimals of the token, when known.
    pub decimals: Option<u32>,
    /// Where `decimals` come from. Absent without `decimals`.
    ///
    /// The values are `declaration` (the verified KCC-23 declaration of the token), `registry` (the
    /// registry entry) and `program` (the default of the token's program, a launchpad's
    /// convention).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimals_source: Option<&'static str>,
    /// The standard scale of the token's orders (`10^decimals`, at most `10^9`).
    ///
    /// An order is listed only at this scale, so the listed orders of a token quote the same
    /// whole token. `null` without `decimals`.
    pub scale: Option<i64>,
    /// The scale of the earliest order of a token without `decimals`, open or ended
    /// ([`market_scale`]).
    ///
    /// A token without `decimals` has no registry entry. Its first order sets the price scale of
    /// its market, and the scale stays the market's after every order of it has ended. A client
    /// prices new orders at it and refuses decimals that give another scale. `null` for a token
    /// with `decimals`, because a declared or program-default scale is the market's and the
    /// executor lists only orders at it, and for a token no order of which was ever seen.
    pub market_scale: Option<i64>,
    /// `true` when order placements name more than one program of the strict list for this
    /// covenant id. Absent otherwise.
    ///
    /// The indexer holds no token output, so it cannot tell which program is the token's, and it
    /// names none: `template_hash`, `template_id`, `family` and `extension_commitment` are
    /// `null`, and `candidate_templates` lists the claimed programs. A client proves the program
    /// from a token output of the covenant id that the node confirms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program_ambiguous: Option<bool>,
    /// The programs claimed for an ambiguous token (template hashes, hex).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidate_templates: Vec<String>,
    /// The registry document the token's facts come from.
    ///
    /// The facts are `decimals`, `genesis_verified` and the derived `warnings`. The document is
    /// this operator's copy, not chain data. A client verifies against `registry.sha256` or
    /// ignores it. No standing is served: KOB makes no judgement about a token. Tickers collide,
    /// so identify a token by covenant id plus template hash.
    pub registry: Option<crate::tokens::RegistryInfo>,
    /// Whether every genesis output of the token was checked against the pinned program.
    ///
    /// It is the registry's `genesis_verified`. `null`: the registry does not say.
    pub genesis_verified: Option<bool>,
    /// Warnings a client must show, derived from the registry's recorded facts.
    ///
    /// - `genesis_unverified`: a hidden genesis output could mint look-alike tokens later. It is
    ///   given unless the registry says `genesis_verified: true`.
    /// - `live_mint_authority`: the genesis record of the token lists a live mint authority, so
    ///   its supply can still grow.
    pub warnings: Vec<&'static str>,
    /// Capabilities of the token's program that reach balances or supply.
    ///
    /// Examples are `freeze`, `seize`, `blacklist` and `mint-authority`. A UI labels tokens whose
    /// program can freeze or seize.
    pub powers: Vec<String>,
    /// Registry id of the token's program, when known.
    pub template_id: Option<String>,
    /// Listed, open or partially filled asks (side 1).
    pub open_asks: i64,
    /// Listed, open or partially filled bids (side 2).
    pub open_bids: i64,
    /// `true` when the indexer holds a verified KCC-23 declaration for the covenant id. Absent
    /// otherwise.
    ///
    /// `GET /v1/tokens/{covenant_id}/declaration` serves its launch proof.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declaration: Option<bool>,
}

/// The KCC-20 extension commitment of a token and program: the one its holdings prove
/// ([`proven_extension`]), else the one that the order placements named.
///
/// The source of the latter is `token_events`. The result is `None` when the placements named none or more
/// than one (a genesis that minted a second commitment, or an order that claims another). A
/// client then takes it from the token's orders and shows where it came from. The all-zero
/// commitment (the standard fixed-supply class) is one like any other: a placement that does not
/// know a token's commitment records none (NULL), not zero.
fn sole_extension(conn: &Connection, cov: &[u8], tpl: &[u8]) -> DbResult<Option<String>> {
    // A holding proves the commitment, so a placement that names another cannot erase it (finding C2-H1).
    if let Some(e) = proven_extension(conn, cov)? {
        return Ok(Some(hex::encode(&e)));
    }
    // Two seeks of `token_events_token_tpl` (the smallest commitment, then the smallest above it),
    // however many events the token has.
    let mut st =
        conn.prepare_cached("SELECT MIN(ext_commit) FROM token_events WHERE token_cov_id = ?1 AND tpl_hash = ?2 AND ext_commit > ?3")?;
    let mut next = |after: &[u8]| st.query_row(rusqlite::params![cov, tpl, after], |r| r.get::<_, Option<Vec<u8>>>(0));
    Ok(match next(&[])? {
        Some(first) if next(&first)?.is_none() => Some(hex::encode(&first)),
        _ => None,
    })
}

/// Most distinct programs [`claimed_programs`] reads from a token's orders.
///
/// The programs of the orders are rows of `ids`, in the order they were first seen and not in the
/// order of their hashes. So they are read in full, up to this many, and then sorted.
const CLAIMED_ORDER_PROGRAMS_MAX: usize = 1_024;

/// The distinct programs the placements of a token name, at most `limit`, ascending.
///
/// The placements are its order placements and its registry events. The read is a skip-scan of
/// `orders_token_tpl` (by program id) and `token_events_token_tpl`, with one seek per program
/// however many orders and events the token has.
fn claimed_programs(conn: &Connection, token: &[u8], limit: usize) -> DbResult<Vec<Vec<u8>>> {
    let mut ev = conn.prepare_cached("SELECT MIN(tpl_hash) FROM token_events WHERE token_cov_id = ?1 AND tpl_hash > ?2")?;
    let mut or = conn.prepare_cached(concat!(
        "SELECT MIN(token_tpl_id) FROM orders WHERE token_id = ",
        id_of!("?1"),
        " AND token_tpl_id > ?2"
    ))?;
    let mut set: std::collections::BTreeSet<Vec<u8>> = std::collections::BTreeSet::new();
    let mut prev = 0i64;
    while set.len() < CLAIMED_ORDER_PROGRAMS_MAX {
        let Some(next) = or.query_row(rusqlite::params![token, prev], |r| r.get::<_, Option<i64>>(0))? else { break };
        prev = next;
        set.insert(crate::indexer::ids::hash_of(conn, next)?);
    }
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut prev: Vec<u8> = Vec::new();
    while out.len() < limit {
        let a = ev.query_row(rusqlite::params![token, prev], |r| r.get::<_, Option<Vec<u8>>>(0))?;
        let b = set.range::<Vec<u8>, _>((std::ops::Bound::Excluded(&prev), std::ops::Bound::Unbounded)).next().cloned();
        let Some(next) = [a, b].into_iter().flatten().min() else { break };
        prev.clone_from(&next);
        out.push(next);
    }
    Ok(out)
}

/// Whether the placements of a token name a program other than `tpl`.
///
/// The placements are the orders and the registry events. It takes four seeks, however many
/// orders and events the token has, because it runs for every order the indexer lists at the
/// open-list standard scale.
fn claims_another_program(conn: &Connection, token: &[u8], tpl: &[u8]) -> DbResult<bool> {
    for sql in [
        "SELECT 1 FROM token_events WHERE token_cov_id = ?1 AND tpl_hash > ?2 LIMIT 1",
        "SELECT 1 FROM token_events WHERE token_cov_id = ?1 AND tpl_hash < ?2 LIMIT 1",
    ] {
        if conn.prepare_cached(sql)?.exists(rusqlite::params![token, tpl])? {
            return Ok(true);
        }
    }
    // The orders name their program by id, so another program is another id. A program no order
    // names has no id, so every program an order names differs from it.
    Ok(match crate::indexer::ids::lookup(conn, tpl)? {
        Some(id) => {
            conn.prepare_cached(concat!("SELECT 1 FROM orders WHERE token_id = ", id_of!("?1"), " AND token_tpl_id > ?2 LIMIT 1"))?
                .exists(rusqlite::params![token, id])?
                || conn
                    .prepare_cached(concat!("SELECT 1 FROM orders WHERE token_id = ", id_of!("?1"), " AND token_tpl_id < ?2 LIMIT 1"))?
                    .exists(rusqlite::params![token, id])?
        }
        None => conn
            .prepare_cached(concat!("SELECT 1 FROM orders WHERE token_id = ", id_of!("?1"), " AND token_tpl_id IS NOT NULL LIMIT 1"))?
            .exists([token])?,
    })
}

/// Most of a token's oldest orders that [`market_scale`] reads when the token has no listed order at all. Small
/// (finding R8C2b-2): the token list reads it for each open token.
pub const MARKET_SCALE_SCAN_MAX: i64 = 16;

/// The price scale of the market of a token without `decimals`.
///
/// It is the scale of the earliest listed order, open or ended, because the first order of the
/// token set it: one seek of `orders_listed_genesis`, whatever unlisted orders came before it, so
/// no number of cheap unlisted placements moves it once a listed order exists. A token
/// with no listed order takes the earliest of its oldest [`MARKET_SCALE_SCAN_MAX`] orders (there is
/// no market yet; its first listed order then sets the scale). `None` when no order of the token
/// was ever seen. Imported history (`genesis_block` 0) counts as the oldest. Only scales an order
/// can have (powers of ten up to 10^9) count.
pub fn market_scale(conn: &Connection, cov: &[u8]) -> DbResult<Option<i64>> {
    const SCALES: &str = "(1, 10, 100, 1000, 10000, 100000, 1000000, 10000000, 100000000, 1000000000)";
    // a listed order's scale is one a listing accepted, so the earliest listed order is the answer
    let listed = conn
        .prepare_cached(&format!(
            "SELECT scale FROM orders INDEXED BY orders_listed_genesis WHERE listed = 1 \
             AND token_id = (SELECT id FROM ids WHERE h = ?1) AND scale IN {SCALES} ORDER BY genesis_block, covenant_id LIMIT 1"
        ))?
        .query_row(rusqlite::params![cov], |r| r.get(0))
        .optional()?;
    if listed.is_some() {
        return Ok(listed);
    }
    let mut st = conn.prepare_cached(&format!(
        "SELECT scale FROM (SELECT scale, genesis_block, covenant_id FROM orders WHERE token_id = (SELECT id FROM ids WHERE h = ?1) \
         ORDER BY genesis_block, covenant_id LIMIT ?2) WHERE scale IN {SCALES} ORDER BY genesis_block, covenant_id LIMIT 1"
    ))?;
    Ok(st.query_row(rusqlite::params![cov, MARKET_SCALE_SCAN_MAX], |r| r.get(0)).optional()?)
}

/// The KCC-20 extension commitment the chain proves a token has: the one of its oldest KCC-20
/// holding. `None` when the store holds none.
///
/// Every input and every next state of a KCC-20 transfer carries the leader's commitment
/// (`KCC20Ref.sil`), so the holdings of one covenant id share one. A holding is an output the
/// covenant created, so it proves it. Order placements prove nothing: a bid can name any
/// commitment, and one that no holder carries can never be delivered to (finding C2-H1). One seek of
/// `token_holdings_token_page`.
///
/// A token whose oldest holding is of another family (KRON) has none: the seek for a KCC-20 row
/// would read every holding of it (finding R2C-M4). Only the token's creator can mint both families under
/// one covenant id, so only its own token falls back to no proof.
pub fn proven_extension(conn: &Connection, token: &[u8]) -> DbResult<Option<[u8; 32]>> {
    let first: Option<i64> = conn.prepare_cached(FIRST_HOLDING_FAMILY)?.query_row([token], |r| r.get(0)).optional()?;
    if first != Some(i64::from(kob_protocol::family::Family::Kcc20.code())) {
        return Ok(None);
    }
    let row: Option<(Vec<u8>, String)> =
        conn.prepare_cached(FIRST_KCC20_HOLDING)?.query_row([token], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((span, program)) = row else { return Ok(None) };
    let tpl = TemplateId::from_name(&program).and_then(kob_protocol::artifacts::try_token_template);
    Ok(tpl.and_then(|t| kob_protocol::state::TokenState::decode_with(t, &span).ok()).map(|s| s.extension()))
}

/// The family of a token's oldest holding: one seek of `token_holdings_token_page`.
const FIRST_HOLDING_FAMILY: &str =
    concat!("SELECT family FROM token_holdings WHERE token_id = ", id_of!("?1"), " ORDER BY created_block LIMIT 1");

/// A token's oldest KCC-20 holding. It reads the token's holdings in age order up to the first
/// KCC-20 one, so it is asked only when the oldest is one ([`proven_extension`]).
const FIRST_KCC20_HOLDING: &str = concat!(
    "SELECT kob_hstate(h.state, h.family, ow.h, h.owner_kind, h.amount), p.name FROM token_holdings h \
     JOIN ids ow ON ow.id = h.owner_id JOIN programs p ON p.id = h.program_id WHERE h.token_id = ",
    id_of!("?1"),
    " AND h.family = 1 ORDER BY h.created_block LIMIT 1"
);

/// The programs the chain proves a token has, as template hashes.
///
/// The proof is the programs of its holdings (`token_holdings`). A holding is an output with the
/// covenant id whose script is the P2SH of that program and a state, so the covenant itself
/// created it under that program. This covers every family: a KCC-20 token has one program, and
/// a KRON token has programs of several slot counts under one covenant id. The result is empty
/// when nothing proves it, that is, when no holding of the token was seen. Order placements prove
/// nothing, because anyone can pin any program for any covenant id.
///
/// The read is a skip-scan over `holding_programs` (`MIN(program)`, then the next above it). The
/// triggers keep that table from the holdings (`schema.sql`). It costs one seek per distinct
/// program, however many holdings the token has, and at most one seek per program this build
/// knows. Measured costs: `docs/ops/indexer.md`, 5.5.
pub fn proven_programs(conn: &Connection, token: &[u8]) -> DbResult<Vec<Vec<u8>>> {
    let mut st = conn.prepare_cached(concat!(
        "SELECT MIN(program) FROM holding_programs WHERE token_id = ",
        id_of!("?1"),
        " AND program > ?2"
    ))?;
    let mut names: Vec<String> = Vec::new();
    let mut prev = String::new();
    while names.len() <= TemplateId::ALL.len() {
        let Some(next) = st.query_row(rusqlite::params![token, prev], |r| r.get::<_, Option<String>>(0))? else { break };
        prev.clone_from(&next);
        names.push(next);
    }
    Ok(names
        .iter()
        .filter_map(|n| kob_protocol::artifacts::TemplateId::from_name(n))
        .filter_map(kob_protocol::artifacts::try_token_template)
        .map(|t| t.hash.to_vec())
        .collect())
}

/// Most open tokens one page of `GET /v1/tokens` holds (the registry's tokens, on the first page, besides).
pub const TOKEN_PAGE_MAX: usize = 2_000;

/// The VM steps one page of the open token list may spend (finding R9C2b-1): past them the page ends where it is and carries
/// the cursor of the next one, so no page fails for the list's size. Well under the read budget (`db::READ_BUDGET_STEPS`;
/// measured in `docs/ops/api-bounds.md`).
pub const OPEN_LIST_STEPS_MAX: u64 = 2_000_000;

/// Most distinct programs one open token's view takes from its placements.
const CLAIMED_VIEW_PROGRAMS_MAX: usize = 64;

/// Where a page of the open token list goes on: after the token it names, in one of the list's four runs, which come in
/// this order.
///
/// 1. `Present`: the tokens the chain proves that have market presence, the most first: the sompi of their fillable
///    fixed-price bids (`token_presence`, kept by triggers on `book_live`: KAS anyone holding the token can take now),
///    then by token id.
/// 2. `Proven`: the tokens the chain proves with no presence, oldest first (token id).
/// 3. `Named`: the tokens only placements name (no holding), by covenant id.
/// 4. `Listed`: the tokens only listed orders name (imported history with no placement event), oldest first.
///
/// A cursor is opaque to clients: `v.<presence>.<id>`, `p.<id>`, `n.<covenant id hex>`, `l.<id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenCursor {
    Present { value: i64, id: i64 },
    Proven { id: i64 },
    Named { cov: Vec<u8> },
    Listed { id: i64 },
}

impl TokenCursor {
    /// The cursor of a `next_cursor` string, `None` for anything else.
    pub fn parse(s: &str) -> Option<TokenCursor> {
        let mut it = s.split('.');
        let c = match (it.next()?, it.next(), it.next()) {
            ("v", Some(v), Some(id)) => TokenCursor::Present { value: v.parse().ok()?, id: id.parse().ok()? },
            ("p", Some(id), None) => TokenCursor::Proven { id: id.parse().ok()? },
            ("n", Some(c), None) => TokenCursor::Named { cov: hex::decode(c).ok()? },
            ("l", Some(id), None) => TokenCursor::Listed { id: id.parse().ok()? },
            _ => return None,
        };
        it.next().is_none().then_some(c)
    }

    /// The `next_cursor` string.
    pub fn render(&self) -> String {
        match self {
            TokenCursor::Present { value, id } => format!("v.{value}.{id}"),
            TokenCursor::Proven { id } => format!("p.{id}"),
            TokenCursor::Named { cov } => format!("n.{}", hex::encode(cov)),
            TokenCursor::Listed { id } => format!("l.{id}"),
        }
    }

    /// The start of the list.
    fn start() -> TokenCursor {
        TokenCursor::Present { value: i64::MAX, id: i64::MIN }
    }
}

/// A page of `GET /v1/tokens`: its tokens, and the cursor of the next page (`None` on the last).
#[derive(Debug, Clone)]
pub struct TokenPage {
    pub tokens: Vec<TokenView>,
    pub next_cursor: Option<TokenCursor>,
}

/// The first page of `GET /v1/tokens` ([`token_page`]): the allowlist's tokens, then the open list.
pub fn token_list(conn: &Connection, tokens: &TokenAllowlist) -> DbResult<Vec<TokenView>> {
    Ok(token_page(conn, tokens, None, TOKEN_PAGE_MAX)?.tokens)
}

/// The first page of `GET /v1/tokens` and whether more follows (a next page).
pub fn token_list_page(conn: &Connection, tokens: &TokenAllowlist) -> DbResult<(Vec<TokenView>, bool)> {
    let p = token_page(conn, tokens, None, TOKEN_PAGE_MAX)?;
    Ok((p.tokens, p.next_cursor.is_some()))
}

/// Every page of the token list, followed to its end (the bound tests: a full read is always possible).
#[cfg(test)]
pub(crate) fn token_list_all(conn: &Connection, tokens: &TokenAllowlist, limit: usize) -> DbResult<(Vec<TokenView>, usize)> {
    let (mut all, mut cursor, mut pages) = (Vec::new(), None, 0usize);
    loop {
        let p = token_page(conn, tokens, cursor.as_ref(), limit)?;
        all.extend(p.tokens);
        pages += 1;
        match p.next_cursor {
            Some(c) => cursor = Some(c),
            None => return Ok((all, pages)),
        }
    }
}

/// A page of `GET /v1/tokens?cursor=&limit=`: on the first page (no cursor) the allowlist's tokens, then at most `limit`
/// open tokens in the order of [`TokenCursor`]'s runs, from `cursor` on.
///
/// The chain-proven tokens come first, by market presence: a place on the first page is held by KAS anyone can take
/// (fillable fixed-price bids of the token, the place rule's notion of value), which an honest market has more of, never
/// by age or by the number of placements (follow-up of finding R9C2b-2). The page ends at `limit` tokens or at
/// [`OPEN_LIST_STEPS_MAX`] VM steps, whichever comes first, and then carries `next_cursor`; following it reads every
/// token, so no cut is a dead end. Each view is a constant number of index seeks ([`MARKET_SCALE_SCAN_MAX`], the two
/// side counts of fillable book rows); each step of a run is one or two seeks. A token not in the list yet (a token
/// just created, which neither holds a place nor is reached yet) is answered by `GET /v1/tokens/{covenant_id}`
/// ([`token_view`]).
pub fn token_page(conn: &Connection, tokens: &TokenAllowlist, cursor: Option<&TokenCursor>, limit: usize) -> DbResult<TokenPage> {
    let mut out: Vec<TokenView> = Vec::new();
    if cursor.is_none() {
        for t in tokens.list() {
            out.push(registry_view(conn, tokens, t)?);
        }
    }
    let n_registry = out.len();
    let mut next = None;
    if tokens.is_open() {
        // The steps the page has spent, when the read runs under a budget (the API's pool, a bound test).
        let spent0 = crate::indexer::db::steps_spent();
        let over = || crate::indexer::db::steps_spent().zip(spent0).is_some_and(|(n, s)| n.saturating_sub(s) > OPEN_LIST_STEPS_MAX);
        let mut pos = cursor.cloned().unwrap_or_else(TokenCursor::start);
        loop {
            if out.len() - n_registry >= limit || over() {
                next = Some(pos);
                break;
            }
            let Some((at, claim)) = next_open_token(conn, tokens, &pos)? else { break };
            pos = at;
            if let Some((cov, programs)) = claim {
                out.push(open_view(conn, tokens, &cov, &programs)?);
            }
        }
    }
    decorate_decimals(conn, &mut out)?;
    Ok(TokenPage { tokens: out, next_cursor: next })
}

/// `GET /v1/tokens/{covenant_id}`: the view of one token as the list gives it (a registry token, or an open token the
/// chain proves or placements name), wherever its place in the list is (finding R9C2b-2). `None` for a token the list would
/// never hold. A few seeks: the token's own claims and holdings, none of any other token. It is the route for a token
/// not in the list yet, such as one just created.
pub fn token_view(conn: &Connection, tokens: &TokenAllowlist, cov: &Hash32) -> DbResult<Option<TokenView>> {
    let mut v = if let Some(t) = tokens.get(cov) {
        registry_view(conn, tokens, t)?
    } else if !tokens.is_open() {
        return Ok(None);
    } else {
        let programs = open_claims(conn, tokens, &cov.0)?;
        if programs.is_empty() {
            return Ok(None);
        }
        open_view(conn, tokens, &cov.0, &programs)?
    };
    decorate_decimals(conn, std::slice::from_mut(&mut v))?;
    Ok(Some(v))
}

/// The programs an open token is listed under: the proven strict-list programs a placement names when the chain proves
/// any ([`proven_claims`]), else the strict-list programs its placements name.
fn open_claims<'a>(
    conn: &Connection,
    tokens: &'a TokenAllowlist,
    cov: &[u8],
) -> DbResult<Vec<(Vec<u8>, &'a crate::tokens::StrictTemplate)>> {
    if !proven_programs(conn, cov)?.is_empty() {
        return proven_claims(conn, tokens, cov);
    }
    Ok(claimed_programs(conn, cov, CLAIMED_VIEW_PROGRAMS_MAX)?
        .into_iter()
        .filter_map(|p| {
            let h = <[u8; 32]>::try_from(p.as_slice()).ok()?;
            tokens.strict_template(&Hash32(h)).map(|s| (p, s))
        })
        .collect())
}

/// The next token of the open list after `pos`, in the order of [`TokenCursor`]'s runs: its position, and its claims
/// when the list shows it (`None` when it is skipped: a registry token, one another run lists, one with no strict-list
/// claim). `None` at the end of the last run. One or two seeks to find it.
#[allow(clippy::type_complexity)]
fn next_open_token<'a>(
    conn: &Connection,
    tokens: &'a TokenAllowlist,
    pos: &TokenCursor,
) -> DbResult<Option<(TokenCursor, Option<(Vec<u8>, Vec<(Vec<u8>, &'a crate::tokens::StrictTemplate)>)>)>> {
    let held = |id: i64| -> DbResult<bool> {
        Ok(conn.prepare_cached("SELECT 1 FROM holding_programs WHERE token_id = ?1 LIMIT 1")?.exists([id])?)
    };
    let registry = |cov: &[u8]| <[u8; 32]>::try_from(cov).is_ok_and(|c| tokens.get(&Hash32(c)).is_some());
    let shown =
        |cov: Vec<u8>, programs: Vec<(Vec<u8>, &'a crate::tokens::StrictTemplate)>| (!programs.is_empty()).then_some((cov, programs));
    Ok(match pos {
        TokenCursor::Present { value, id } => {
            let same = conn
                .prepare_cached(
                    "SELECT token_id, value FROM token_presence WHERE value = ?1 AND token_id > ?2 ORDER BY token_id LIMIT 1",
                )?
                .query_row(rusqlite::params![value, id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
                .optional()?;
            let row = match same {
                Some(r) => Some(r),
                None => conn
                    .prepare_cached(
                        "SELECT token_id, value FROM token_presence INDEXED BY token_presence_rank WHERE value < ?1 \
                         ORDER BY value DESC, token_id LIMIT 1",
                    )?
                    .query_row(rusqlite::params![value], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
                    .optional()?,
            };
            match row {
                None => Some((TokenCursor::Proven { id: i64::MIN }, None)),
                Some((t, v)) => {
                    let cov = crate::indexer::ids::hash_of(conn, t)?;
                    // a token with presence that the chain does not prove is the third run's
                    let claim =
                        if held(t)? && !registry(&cov) { shown(cov.clone(), proven_claims(conn, tokens, &cov)?) } else { None };
                    Some((TokenCursor::Present { value: v, id: t }, claim))
                }
            }
        }
        TokenCursor::Proven { id } => {
            let row = conn
                .prepare_cached("SELECT token_id FROM holding_programs WHERE token_id > ?1 ORDER BY token_id LIMIT 1")?
                .query_row([id], |r| r.get::<_, i64>(0))
                .optional()?;
            match row {
                None => Some((TokenCursor::Named { cov: Vec::new() }, None)),
                Some(t) => {
                    let present = conn.prepare_cached("SELECT 1 FROM token_presence WHERE token_id = ?1")?.exists([t])?;
                    let cov = crate::indexer::ids::hash_of(conn, t)?;
                    let claim = if present || registry(&cov) { None } else { shown(cov.clone(), proven_claims(conn, tokens, &cov)?) };
                    Some((TokenCursor::Proven { id: t }, claim))
                }
            }
        }
        TokenCursor::Named { cov } => {
            let row = conn
                .prepare_cached("SELECT MIN(token_cov_id) FROM token_events WHERE token_cov_id > ?1 AND tpl_hash IS NOT NULL")?
                .query_row([cov], |r| r.get::<_, Option<Vec<u8>>>(0))?;
            match row {
                None => Some((TokenCursor::Listed { id: i64::MIN }, None)),
                Some(c) => {
                    let proven = !proven_programs(conn, &c)?.is_empty();
                    let claim = if proven || registry(&c) { None } else { shown(c.clone(), open_claims(conn, tokens, &c)?) };
                    Some((TokenCursor::Named { cov: c }, claim))
                }
            }
        }
        TokenCursor::Listed { id } => {
            let row = conn
                .prepare_cached(
                    "SELECT MIN(token_id) FROM orders INDEXED BY orders_listed_tokens WHERE listed = 1 AND token_id IS NOT NULL \
                     AND token_tpl_id IS NOT NULL AND token_id > ?1",
                )?
                .query_row([id], |r| r.get::<_, Option<i64>>(0))?;
            match row {
                None => None,
                Some(t) => {
                    let cov = crate::indexer::ids::hash_of(conn, t)?;
                    // a token with a placement event is the third run's, one the chain proves the first two's
                    let named = conn
                        .prepare_cached("SELECT 1 FROM token_events WHERE token_cov_id = ?1 AND tpl_hash IS NOT NULL LIMIT 1")?
                        .exists([&cov])?;
                    let claim =
                        if named || held(t)? || registry(&cov) { None } else { shown(cov.clone(), open_claims(conn, tokens, &cov)?) };
                    Some((TokenCursor::Listed { id: t }, claim))
                }
            }
        }
    })
}

/// The count of the orders a book side of token `cov` lists: the rows of its live book that a taker can fill at the
/// store's DAA score (`book_live`, `open` 1: exact custody, not possibly frozen, an amount left, a pinned template, inside
/// its window), by the index alone. At most `BOOK_ORDERS_MAX` + 2 `BOOK_MOVING_MAX`, so a side of more says that many
/// (finding R4C2-2). A row the writer has not set yet (`ok` NULL) is checked as the books check it.
fn side_count(conn: &Connection, cov: &[u8], side: i64) -> DbResult<i64> {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let sql = SQL.get_or_init(|| {
        format!(
            "SELECT COUNT(*) FROM (SELECT bl.order_id, bl.ok FROM book_live bl INDEXED BY book_live_key \
                   WHERE bl.token_id = (SELECT id FROM ids WHERE h = ?1) AND bl.side = ?2 AND bl.open = 1 AND bl.auction != {CLASS_DUST} LIMIT {cap}) b \
             CROSS JOIN order_state s ON s.order_id = b.order_id CROSS JOIN orders o ON o.id = b.order_id \
             WHERE b.ok = 1 OR (b.ok IS NULL AND s.state_known = 1 AND {NOT_FROZEN} AND {HAS_AMOUNT} AND {CUSTODY_OK} AND {pinned})",
            cap = BOOK_ORDERS_MAX + 2 * BOOK_MOVING_MAX,
            pinned = pinned_template()
        )
    });
    Ok(conn.prepare_cached(sql)?.query_row(rusqlite::params![cov, side], |r| r.get(0))?)
}

/// The view of a registry token.
fn registry_view(conn: &Connection, tokens: &TokenAllowlist, t: &crate::tokens::TokenEntry) -> DbResult<TokenView> {
    let id = t.covenant_id.0.to_vec();
    Ok(TokenView {
        ticker: t.ticker.clone(),
        covenant_id: t.covenant_id.to_hex(),
        template_hash: t.template_hash.map(|h| h.to_hex()),
        extension_commitment: t.extension_commitment.map(|h| h.to_hex()),
        family: t.family.map(|f| f.as_str()),
        decimals: t.decimals,
        decimals_source: t.decimals.map(|_| "registry"),
        scale: t.scale(),
        market_scale: None,
        program_ambiguous: None,
        candidate_templates: Vec::new(),
        registry: tokens.info().cloned(),
        genesis_verified: tokens.genesis_verified(&t.covenant_id),
        warnings: tokens.warnings_for(&t.covenant_id),
        powers: t.powers.clone(),
        template_id: t.template_id.clone(),
        open_asks: side_count(conn, &id, 1)?,
        open_bids: side_count(conn, &id, 2)?,
        declaration: None,
    })
}

/// The view of an open token listed under `programs`.
///
/// With one program, the view names it. Placements of one covenant id that name several (and no holding proves one)
/// name none: anyone can place an order that pins any strict program for any covenant id, and a pick would let such
/// an order replace the token's real program in the list. The client proves the program from the chain.
fn open_view(
    conn: &Connection,
    tokens: &TokenAllowlist,
    cov: &[u8],
    programs: &[(Vec<u8>, &crate::tokens::StrictTemplate)],
) -> DbResult<TokenView> {
    let cid = Hash32(<[u8; 32]>::try_from(cov).map_err(|_| crate::indexer::db::DbError::Invalid("covenant id".into()))?);
    let (open_asks, open_bids) = (side_count(conn, cov, 1)?, side_count(conn, cov, 2)?);
    let one = match programs {
        [(tpl, strict)] => Some((tpl, strict)),
        _ => None,
    };
    let extension_commitment = match one {
        Some((tpl, strict)) if strict.family == kob_protocol::Family::Kcc20 => sole_extension(conn, cov, tpl)?,
        _ => None,
    };
    Ok(TokenView {
        ticker: String::new(),
        covenant_id: cid.to_hex(),
        template_hash: one.map(|(tpl, _)| hex::encode(tpl)),
        extension_commitment,
        family: one.map(|(_, s)| s.family.as_str()),
        decimals: None,
        decimals_source: None,
        scale: None,
        market_scale: market_scale(conn, cov)?,
        program_ambiguous: one.is_none().then_some(true),
        candidate_templates: if one.is_none() { programs.iter().map(|(t, _)| hex::encode(t)).collect() } else { Vec::new() },
        registry: tokens.info().cloned(),
        genesis_verified: None,
        warnings: tokens.warnings_for(&cid),
        powers: one.map(|(_, s)| s.powers.clone()).unwrap_or_default(),
        template_id: one.map(|(_, s)| s.id.clone()),
        open_asks,
        open_bids,
        declaration: None,
    })
}

/// The KCC-23 declarations the indexer holds (up to two primary-key lookups per view), and so the decimals of each token: its
/// declaration, else its registry entry, else its program's default ([`resolve_decimals`]).
fn decorate_decimals(conn: &Connection, out: &mut [TokenView]) -> DbResult<()> {
    for v in out {
        if let Ok(id) = crate::hex::Hash32::parse(&v.covenant_id) {
            let declared = super::kcc23::declaration_decimals(conn, &id)?;
            if declared.is_some() {
                v.declaration = Some(true);
            }
            let program = program_default_of(
                v.template_hash.as_deref().and_then(|h| crate::hex::Hash32::parse(h).ok()).as_ref(),
                v.template_id.as_deref(),
            );
            if let Some((d, source)) = resolve_decimals(declared.flatten(), v.decimals, program) {
                (v.decimals, v.decimals_source) = (Some(d), Some(source));
                // Decimals fix the scale, and the executor lists orders at it only. The first
                // order's scale is not a second opinion.
                v.market_scale = None;
            }
        }
    }
    Ok(())
}

/// The scale every listed order of an open-list token must quote, when its decimals are known
/// without any order.
///
/// An open-list token has no registry entry. Its decimals come from the verified KCC-23
/// declaration of the token, else from the default of the program the order names (a launchpad's
/// convention, profile `default_decimals`). The scale is `10^min(decimals, 9)`. The result is
/// `None` when nothing fixes it, so that the first order sets the market's scale, or when other
/// programs are named for the covenant id too. `order_tpl` is a claim like any other there, and
/// an order pinning the wrong program must not set the convention.
pub fn open_standard_scale(conn: &Connection, token: &Hash32, order_tpl: Option<&Hash32>) -> DbResult<Option<i64>> {
    let declared = super::kcc23::declaration_decimals(conn, token)?.flatten();
    let d = match declared {
        Some(d) => d,
        None => {
            let Some(tpl) = order_tpl else { return Ok(None) };
            // A program the chain proves is the token's, whatever the placements claim. An order
            // pinning another one has no say.
            let proven = proven_programs(conn, &token.0)?;
            if !proven.is_empty() {
                if !proven.contains(&tpl.0.to_vec()) {
                    return Ok(None);
                }
            } else if claims_another_program(conn, &token.0, &tpl.0)? {
                return Ok(None);
            }
            let Some(d) = program_default_of(Some(tpl), None) else { return Ok(None) };
            d
        }
    };
    Ok(Some(10_i64.pow(d.min(9))))
}

/// The decimals of a token and where they come from.
///
/// The order is: the verified KCC-23 declaration of the token, its registry entry, then the
/// default of its program (a launchpad's convention, profile `default_decimals`, for example 3
/// for KaspaRocket). `None`: none of them says, and the price basis is then the scale of the
/// token's first order.
pub fn resolve_decimals(declared: Option<u32>, registry: Option<u32>, program: Option<u32>) -> Option<(u32, &'static str)> {
    declared.map(|d| (d, "declaration")).or(registry.map(|d| (d, "registry"))).or(program.map(|d| (d, "program")))
}

/// The default decimals of the program with this template hash, else registry id.
///
/// `None`: the program has none, or is unknown.
fn program_default_of(hash: Option<&Hash32>, registry_id: Option<&str>) -> Option<u32> {
    let profile = hash
        .and_then(|h| kob_protocol::profile::by_hash(&h.0))
        .or_else(|| registry_id.and_then(kob_protocol::profile::by_registry_id))?;
    profile.default_decimals.as_ref().map(|d| d.decimals)
}

/// The decimals of a token ([`resolve_decimals`]) for the market views.
///
/// The views are trades, candles, stats, depth and pair candles, and their price basis is the
/// standard scale of the token. The program of a token the registry does not name is read from
/// the template hashes its order placements recorded. Two programs for one covenant id name
/// none. `None` falls back to the scale of the first order.
pub fn token_decimals(conn: &Connection, tokens: &TokenAllowlist, token: &Hash32) -> DbResult<Option<u32>> {
    let declared = super::kcc23::declaration_decimals(conn, token)?.flatten();
    let entry = tokens.get(token);
    let registry = entry.and_then(|t| t.decimals);
    if declared.is_some() || registry.is_some() {
        return Ok(resolve_decimals(declared, registry, None).map(|(d, _)| d));
    }
    let from_entry = entry.and_then(|t| program_default_of(t.template_hash.as_ref(), t.template_id.as_deref()));
    let program = match from_entry {
        Some(d) => Some(d),
        None => {
            // The programs the chain proves outrank the claims of placements. They cost two
            // seeks, however many holdings there are.
            let proven = proven_programs(conn, &token.0)?;
            let hashes = if proven.is_empty() { claimed_programs(conn, &token.0, 2)? } else { proven };
            match hashes.as_slice() {
                [one] => <[u8; 32]>::try_from(one.as_slice()).ok().and_then(|h| program_default_of(Some(&Hash32(h)), None)),
                _ => None,
            }
        }
    };
    Ok(resolve_decimals(None, None, program).map(|(d, _)| d))
}

/// The proven strict-list programs of token `cov` that a placement names (an event row or a listed order under the
/// program: two seeks each), as the open list lists a proven token.
fn proven_claims<'a>(
    conn: &Connection,
    tokens: &'a TokenAllowlist,
    cov: &[u8],
) -> DbResult<Vec<(Vec<u8>, &'a crate::tokens::StrictTemplate)>> {
    let mut by_event = conn.prepare_cached("SELECT 1 FROM token_events WHERE token_cov_id = ?1 AND tpl_hash = ?2 LIMIT 1")?;
    let mut by_order = conn.prepare_cached(concat!(
        "SELECT 1 FROM orders INDEXED BY orders_listed_tokens WHERE listed = 1 AND token_id IS NOT NULL AND token_tpl_id IS NOT NULL AND token_id = ",
        id_of!("?1"),
        " AND token_tpl_id = ",
        id_of!("?2"),
        " LIMIT 1"
    ))?;
    let mut programs = Vec::new();
    for tpl in proven_programs(conn, cov)? {
        let Ok(tpl32) = <[u8; 32]>::try_from(tpl.as_slice()) else { continue };
        let Some(strict) = tokens.strict_template(&crate::hex::Hash32(tpl32)) else { continue };
        if by_event.exists(rusqlite::params![cov, &tpl])? || by_order.exists(rusqlite::params![cov, &tpl])? {
            programs.push((tpl, strict));
        }
    }
    Ok(programs)
}

// ---------------------------------------------------------------------------------------------
// Books

/// An aggregated price level of one side of a book.
#[derive(Debug, Clone, Serialize)]
pub struct LevelView {
    /// Sompi per whole token (`scale` base units): the quote of the orders at the evaluation DAA
    /// score.
    ///
    /// The quote is the current price of an auction, else the limit ([`resting_level_of`]).
    pub price: String,
    /// Base units at this level.
    ///
    /// It is the sum of the remaining amounts of the orders. A bid's amount is its buying power. A
    /// TWAP order counts one slice, at most `maxFill`.
    pub amount: String,
    /// `true` when any order at this level has no exact remaining amount.
    ///
    /// The buying power of a bid is then an upper bound.
    pub amount_estimated: bool,
    /// Every order at this level is dust ([`CLASS_DUST`]): it is in the answer only with
    /// `include_dust`. Not sent when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dust: bool,
    /// Number of orders at this level.
    pub orders: i64,
    /// Base units per whole token of the orders at this level.
    ///
    /// Levels are per (`price`, `scale`). The listed orders of a token with `decimals` all have its
    /// standard scale. Orders of another scale (a token without `decimals`) quote another whole
    /// token, so their `price` is not comparable as such. Levels are ordered by the price per base
    /// unit (`price / scale`).
    pub scale: i64,
}

/// An order of the per-order book of one side, with its quote and its expiry state.
#[derive(Debug, Clone, Serialize)]
pub struct BookOrderView {
    pub covenant_id: String,
    pub contract: String,
    /// The order is dust ([`CLASS_DUST`]): it is in the answer only with `include_dust`. Not sent
    /// when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dust: bool,
    pub maker: Option<String>,
    /// The limit (start price of an auction).
    pub price: String,
    /// Quote at the node's current DAA score. It equals `price` unless the order is an auction.
    pub quote: Option<String>,
    pub auction: Option<AuctionView>,
    /// Priority tip, sompi per whole token.
    pub tip: Option<String>,
    /// Smallest fill in base units, unless the fill takes everything left.
    pub min_fill: Option<String>,
    /// Base units per whole token (the price denominator).
    pub scale: Option<i64>,
    /// Base units left. For a bid it is its buying power, an upper bound.
    pub amount_left: Option<String>,
    /// Base units a taker can fill now, in the unit of `amount_left`: a TWAP or DCA order's slice
    /// (`min(amount_left, maxFill)`), else `amount_left` (finding R3T-1). The book lists an order only while
    /// it can be filled, so it is never 0 here.
    pub fillable_now: Option<String>,
    pub amount_estimated: bool,
    pub status: String,
    pub cur_value: Option<String>,
    pub expiry_daa: Option<i64>,
    pub expired: bool,
    /// Deadline of a day order, in UTC unix seconds. Conforming matchers do not fill after it.
    pub deadline: Option<i64>,
    pub deadline_passed: bool,
    pub genesis_daa: i64,
    pub confirmations: Option<i64>,
    pub settled: bool,
    /// A `KobCurveAsk` level: its index in the table. Every row of one curve has its covenant id
    /// (one order); `amount_left` is the level's base units left.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub curve_level: Option<i64>,
}

/// One side of a book, as aggregated levels or as single orders.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum BookSide {
    Levels(Vec<LevelView>),
    Orders(Vec<BookOrderView>),
}

/// The listed book of one token.
#[derive(Debug, Clone, Serialize)]
pub struct BookView {
    pub token: String,
    pub aggregated: bool,
    pub node_daa: Option<u64>,
    /// Ascending by price per base unit (`price / scale`).
    pub asks: BookSide,
    /// Descending by price per base unit.
    pub bids: BookSide,
    /// A side was read only in part: it has more than `BOOK_ORDERS_MAX` fillable orders, or `BOOK_MOVING_MAX`
    /// auctions or orders opened since the last commit (finding R4C2-2). Not sent when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Dust orders of both sides that a taker can fill now and the answer leaves out (without
    /// `include_dust`), or holds (with it), at most [`BOOK_ORDERS_MAX`] + 2 [`BOOK_MOVING_MAX`] a side.
    /// Not sent when 0.
    #[serde(skip_serializing_if = "is_zero")]
    pub dust_orders: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// SQL predicate (aliases `o` = orders, `s` = order_state): the order has the custody it needs.
///
/// An ask-side order is liquidity only while exactly one live custody UTXO holds `amountLeft`
/// base units (`docs/spec/matcher.md` 1.2). Bid-side orders hold KAS and need no custody.
pub(crate) const CUSTODY_OK: &str = "(o.side = 2 OR (\
     (SELECT COUNT(*) FROM token_utxos t WHERE t.order_id = o.id AND t.role = 'custody' AND t.spent_block IS NULL) = 1 \
     AND (SELECT t.amount FROM token_utxos t WHERE t.order_id = o.id AND t.role = 'custody' AND t.spent_block IS NULL) \
         = s.remaining_amount))";

/// Orders flagged possibly frozen are not liquidity.
///
/// The flag is set when the engine pre-simulation failed at the token program
/// (`indexer::flags`). The same predicate is in every book, count and stats query (aliases
/// `o` = orders, `s` = order_state).
macro_rules! not_frozen {
    () => {
        "NOT EXISTS (SELECT 1 FROM order_flags f WHERE f.covenant_id = o.covenant_id AND f.txid = s.cur_txid AND f.idx = s.cur_idx)"
    };
}

/// [`not_frozen!`] for other read modules.
pub(crate) const NOT_FROZEN: &str = not_frozen!();

/// Something left to trade.
///
/// An order whose amount left is 0 is no liquidity. For a bid, the amount left is the amount its
/// escrow funds. An example is a sold-out repeating if-done entry that lives on for the re-arms of
/// its exits. An unknown amount is kept.
pub(crate) const HAS_AMOUNT: &str = "COALESCE(s.remaining_amount, 1) > 0";

/// The FROM of the live set first, as the book, count and stats reads had it before `book_live`
/// (finding R4C2-2); the tests compare those reads with it.
///
/// The aliases are `s` = order_state and `o` = orders. The WHERE of those reads keeps
/// `s.status IN ('open','partial')`, so the rows come from `order_state_status` (the few live
/// orders) and are joined to their orders. `CROSS JOIN` keeps that order, because SQLite does not
/// reorder it. Joined the other way, the planner reads every order of the token (`orders_book`)
/// or of the whole history to find them. Measured costs: `docs/ops/indexer.md`, 5.5.
#[cfg(test)]
pub(crate) const LIVE_FROM: &str = "FROM order_state s CROSS JOIN orders o ON o.id = s.order_id";

/// SQL predicate (alias `o`): the order's template is one this build pins.
///
/// The pinned templates are [`kob_protocol::artifacts::PINNED`]. An order under any other
/// template is unknown to this build (`docs/spec/template-retirement.md`). The indexer never
/// lists it, and never offers it to a matcher or a keeper. Indexing admits only pinned templates,
/// so the rows this leaves out are those that a database carried over a template change holds,
/// indexed by an older build. Every read that lists or counts orders carries the predicate:
/// - The books and their counts, the stats, and the pair books and routes.
/// - `/v1/orders` and `/v1/orders/{id}`.
/// - The live orders of the matcher and the keepers (`book::live_orders_sql`).
///
/// No index covers `template_id`. The predicate filters the rows the read selects anyway, and the
/// ids of the pinned templates are resolved once per statement.
pub(crate) fn pinned_template() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let hashes: Vec<String> = kob_protocol::artifacts::PINNED.iter().map(|(_, h)| format!("x'{h}'")).collect();
        format!("o.template_id IN (SELECT id FROM ids WHERE h IN ({}))", hashes.join(","))
    })
}

/// [`pinned_template`] or a retired template of the cancel-only table (`kob_protocol::retired`).
///
/// Only the single-order view ([`order`]) uses it. It serves such an order (`cancel_only`) so that
/// its maker can find and cancel it. No list, book, count or plan uses it.
pub(crate) fn pinned_or_cancel_only_template() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let hashes: Vec<String> = kob_protocol::artifacts::PINNED
            .iter()
            .map(|(_, h)| format!("x'{h}'"))
            .chain(kob_protocol::retired::retired().iter().map(|r| format!("x'{}'", r.hash_hex())))
            .collect();
        format!("o.template_id IN (SELECT id FROM ids WHERE h IN ({}))", hashes.join(","))
    })
}

/// WHERE of a book: the listed, live, in-book, priced orders of one token (`?1`) and side (`?2`).
const BOOK_WHERE: &str = concat!(
    "o.token_id = (SELECT id FROM ids WHERE h = ?1) AND o.side = ?2 AND o.listed = 1 AND o.in_book = 1 \
     AND s.status IN ('open','partial') AND s.state_known = 1 AND o.price IS NOT NULL AND COALESCE(s.remaining_amount, 1) > 0 AND ",
    not_frozen!()
);

/// The DAA score a book is evaluated at: the node's, else the store's cursor.
pub(crate) fn book_daa(conn: &Connection, ctx: &ReadCtx) -> DbResult<i64> {
    Ok(match ctx.node_daa {
        Some(n) => n,
        None => super::book::cursor_daa(conn)?,
    }
    .min(i64::MAX as u64) as i64)
}

/// SQL predicate of an order a conforming matcher may fill at DAA `now`.
///
/// See `docs/spec/matcher.md` §2.2 and §2.3. The aliases are `o` (orders), `s` (order_state) and
/// `u` (the current order UTXO, LEFT JOINed). An order qualifies when it is:
/// - Active (`activeFrom <= now`).
/// - Not due for a refund (`AnyState::refund_due`): the soft expiry, 90 days idle since the UTXO,
///   and for a plain ask or bid the IOC / FOK kill time `max(UTXO DAA, activeFrom) + 600`.
/// - With a wall clock, not past its day-order deadline.
///
/// The KAS books (`/v1/books`, the best bid and ask of the stats) list only these orders, as the
/// pair books do from the decoded state (`pairs::eligible`) and the matcher
/// (`matcher::candidate::excluded_by_expiry`). An order outside the predicate waits for a refund
/// keeper (or its activation), and `/v1/orders` shows it flagged `expired`.
pub(crate) fn fillable_now(now: i64, now_unix: Option<u64>) -> String {
    use kob_protocol::state::{IOC_LIFE, MAX_IDLE, TIF_GTC};
    // The current UTXO's DAA, or the order state's last DAA when the UTXO row is not stored.
    let udaa = "COALESCE(u.created_daa, s.last_daa)";
    let mut w = format!(
        "(o.expiry_daa IS NULL OR o.expiry_daa > {now}) AND COALESCE(o.active_from, 0) <= {now} AND ({udaa} + {MAX_IDLE} > {now} OR o.contract = 'KobCurveAsk') \
         AND (COALESCE(o.tif, {TIF_GTC}) = {TIF_GTC} OR o.contract NOT IN ('KobAsk','KobAskKron','KobBid','KobBidKron') \
              OR MAX({udaa}, COALESCE(o.active_from, 0)) + {IOC_LIFE} > {now})"
    );
    if let Some(unix) = now_unix {
        w.push_str(&format!(" AND (o.deadline IS NULL OR o.deadline > {})", unix.min(i64::MAX as u64)));
    }
    w
}

/// SQL predicate (alias `o`): not an IOC / FOK order.
///
/// `tif` 1 or 2 is a market, IOC or FOK taker in flight, filled against the book or killed. The
/// KAS books list resting orders only, as the pair books do (see the `pairs` module doc).
pub(crate) const RESTING_TIF: &str = "COALESCE(o.tif, 0) = 0";

/// What a live order of the KAS book rests with at DAA `now`: `(quote, amount)`.
///
/// The pair books read the KAS orders the same way (`pairs::kas_orders`). The quote is the
/// current price: an auction's (a decaying ask, a rising bid, an armed stop entry,
/// [`auction_of`]), else the limit `price`. The amount is `remaining`, and a TWAP order's is one
/// slice, at most `maxFill`. The result is `None` for an order that is not resting liquidity
/// now: an IOC / FOK taker, or a TWAP order whose next slice is not due, because its UTXO,
/// created at `udaa`, is not yet `interval` DAA old (the covenant's CSV). An order whose tip
/// state (`s`) is unknown rests at its limit.
///
/// An order rests with at most `offer` base units, what one fill can take as the writer decided it
/// ([`super::takeable::kas_offer`]; findings R5A-1, R6C2a-2); `None` for a row not set yet.
fn resting_level_of(
    s: Option<&AnyState>,
    udaa: i64,
    price: i64,
    remaining: Option<i64>,
    offer: Option<i64>,
    now: i64,
) -> Option<(i64, Option<i64>)> {
    use kob_protocol::state::TIF_GTC;
    let Some(s) = s else { return Some((price, remaining)) };
    let resting = |tif: i64, interval: i64| tif == TIF_GTC && (interval <= 0 || now >= udaa.saturating_add(interval));
    let slice = |max_fill: i64| if max_fill > 0 { remaining.map(|r| r.min(max_fill)) } else { remaining };
    let amount = match s {
        AnyState::KobAsk(a) | AnyState::KobAskKron(a) => resting(a.tif, a.interval).then(|| slice(a.max_fill))?,
        AnyState::KobBid(b) | AnyState::KobBidKron(b) => resting(b.tif, b.interval).then(|| slice(b.max_fill))?,
        _ => remaining,
    };
    let quote = auction_of(s, udaa, Some(now.max(0) as u64)).and_then(|a| a.current_price.parse::<i64>().ok()).unwrap_or(price);
    let amount = match offer {
        Some(t) if t <= 0 => return None,
        Some(t) if !matches!(s, AnyState::KobCurveAsk(_)) => amount.map(|a| a.min(t)),
        _ => amount,
    };
    Some((quote, amount))
}

/// [`resting_level_of`], with a `KobCurveAsk` as its remaining levels: `(level, quote, amount)`, the
/// level `None` for any other order. The amounts sum to what the order has left.
pub(crate) fn resting_levels(
    contract: &str,
    state: Option<Vec<u8>>,
    udaa: i64,
    price: i64,
    remaining: Option<i64>,
    value: Option<i64>,
    take_min: Option<i64>,
    pay_floor: Option<i64>,
    limit: usize,
    now: i64,
) -> Vec<(Option<usize>, i64, Option<i64>)> {
    resting_levels_of(tip_state(contract, state).as_ref(), udaa, price, remaining, value, take_min, pay_floor, limit, now)
}

/// The levels a book read shows of a row the writer decided (`w`), at DAA `now`: what the property test of the book rule
/// checks against the matcher (`book_rule_props`).
#[cfg(test)]
pub(crate) fn shown_levels(
    s: &AnyState,
    udaa: i64,
    price: i64,
    remaining: Option<i64>,
    w: &LiveWindow,
    now: i64,
) -> Vec<(Option<usize>, i64, Option<i64>)> {
    resting_levels_of(Some(s), udaa, price, remaining, Some(w.offer), w.take_min, w.pay_floor, usize::MAX, now)
}

/// [`resting_levels`] of a decoded tip state (`None`: unknown).
fn resting_levels_of(
    s: Option<&AnyState>,
    udaa: i64,
    price: i64,
    remaining: Option<i64>,
    value: Option<i64>,
    take_min: Option<i64>,
    pay_floor: Option<i64>,
    limit: usize,
    now: i64,
) -> Vec<(Option<usize>, i64, Option<i64>)> {
    // a curve expands only the levels the read needs (`limit`: its depth)
    if let Some(AnyState::KobCurveAsk(c)) = s {
        return curve_shown(c, take_min, pay_floor, limit);
    }
    resting_level_of(s, udaa, price, remaining, value, now).map(|(q, a)| (None, q, a)).into_iter().collect()
}

/// The levels a book shows of a curve (finding R7C2a-2): the sequence of its successive smallest valid fills. From the curve's
/// state, the smallest fill a taker can make (`take_min` for the first: the matcher's own, its minimum fill as KIP-9
/// raises it; [`curve_step_min`] for the states after it) is one level at the mean price a taker pays for it; then the
/// smallest fill of the state that fill leaves, and so on to the end of the table, a step no fill can take, or `limit`
/// distinct prices. The steps of one level at its price are one level. An ordinary curve (a minimum fill no larger than a level)
/// shows every remaining level at its own price; a minimum fill that bundles levels shows the bundle at its mean price,
/// so no depth shows at a price nobody can trade at. A shown price never falls below one before it (a later level is
/// reached through the earlier ones). A row the writer has not set (no `take_min`) shows every remaining level. `pay_floor` is the
/// least payout of a partial fill of the curve (`matcher::candidate::curve_pay_floor`: KIP-9 over the whole fill, which the
/// curve's carrier and custody bound); `None`: every fill ends the curve.
pub(crate) fn curve_shown(
    c: &kob_protocol::state::CurveAskState,
    take_min: Option<i64>,
    pay_floor: Option<i64>,
    limit: usize,
) -> Vec<(Option<usize>, i64, Option<i64>)> {
    let Some(first) = take_min else {
        return crate::model::curve_levels(c).into_iter().take(limit).map(|(l, p, a)| (Some(l), p, Some(a))).collect();
    };
    let mut out: Vec<(Option<usize>, i64, Option<i64>)> = vec![];
    let (mut st, mut floor, mut next, mut prices) = (c.clone(), 0i64, Some(first), 0usize);
    while st.amount_left > 0 && st.level_size > 0 {
        let (Some(price), level) = (st.price_now(), st.level()) else { break };
        let in_level = (level.saturating_add(1)).saturating_mul(st.level_size).saturating_sub(st.sold()).min(st.amount_left);
        // the smallest fill inside the level, in closed form (no walk): the first step's is the matcher's
        // (later steps follow the matcher's rule at that state, its 8-level window included; for a curve the numeric
        // gate admits the window never meets a missing level or one below the tip, so this is the matcher's KIP-9 rule)
        let m = match next.take() {
            Some(m) => Some(m),
            None if window_pays(&st, pay_floor) => {
                let hi = st.max_fill().min(st.amount_left - 1);
                pay_floor
                    .and_then(|f| in_level_min(&st, price, f))
                    .filter(|m| *m <= in_level && *m <= hi)
                    .or_else(|| curve_step_min(&st, pay_floor))
            }
            None => curve_step_min(&st, pay_floor),
        };
        let Some(m) = m.filter(|m| *m > 0).map(|m| m.min(st.amount_left)) else { break };
        // fills of at least `m` take the whole level at its price (the last of them takes the rest of it); a level that
        // holds less than the smallest fill is reached only by a fill that crosses into the next, at its mean price
        let (amount, mean) = if m <= in_level {
            (in_level, price)
        } else {
            match crate::model::curve_fill_price(&st, m) {
                Some(p) if st.proceeds(m).is_some() => (m, p),
                _ => break,
            }
        };
        floor = floor.max(mean);
        let l = usize::try_from(level).ok();
        match out.last_mut() {
            Some((ll, q, Some(a))) if *q == floor && *ll == l => *a += amount,
            _ => {
                // `limit` distinct prices: the levels at the last of them are all read (a book of depth n is exact)
                if out.last().is_none_or(|e| e.1 != floor) {
                    if prices >= limit {
                        break;
                    }
                    prices += 1;
                }
                out.push((l, floor, Some(amount)));
            }
        }
        st.amount_left -= amount;
    }
    out
}

/// The table levels of curve `c` that its next `units` base units span (from its current position).
fn curve_levels_covered(c: &kob_protocol::state::CurveAskState, units: i64) -> i64 {
    if units <= 0 || c.level_size <= 0 {
        return 0;
    }
    let (from, to) = (c.sold() / c.level_size, (c.sold().saturating_add(units) - 1) / c.level_size);
    to - from + 1
}

/// The smallest fill of curve `s` inside its current level (at `price`): its minimum fill, raised to a payout of at least
/// `pay_floor` at that price (`proceeds` of `n` units of one level is `ceil(n x (price - tip) / scale)`). `None` when the
/// level pays nothing (a price at the tip).
fn in_level_min(s: &kob_protocol::state::CurveAskState, price: i64, pay_floor: i64) -> Option<i64> {
    let rate = price.checked_sub(s.tip).filter(|r| *r > 0)? as i128;
    let floor = pay_floor as i128;
    let n = (floor - 1).max(0) * s.scale.max(1) as i128 / rate + 1;
    let m = i64::try_from(n).ok()?.max(s.min_fill.max(1));
    // the whole rest is a fill too (it closes the order)
    Some(m.min(s.amount_left))
}

/// The smallest fill a taker can make of curve `s` as it stands, by the matcher's rule for a curve
/// (`matcher::candidate::kip9_limits`): at least its minimum fill (or the whole rest when less is left), a walk the
/// covenant accepts (at most 8 levels, no level below the tip), and a payout to the maker of at least `pay_floor` (KIP-9 over
/// the whole fill, [`curve_shown`]; `None`: no partial fill). `None` when no
/// fill can be made.
pub(crate) fn curve_step_min(s: &kob_protocol::state::CurveAskState, pay_floor: Option<i64>) -> Option<i64> {
    let left = s.amount_left;
    if left <= 0 {
        return None;
    }
    // as `matcher::candidate::kip9_limits` for the curve arm: a partial fill exists when the window's largest partial fill
    // (`max_fill`, at most 8 levels, short of the rest) walks and pays the floor; its smallest is the first `n` that
    // pays, at least the minimum fill
    let pays = |n: i64| pay_floor.is_some_and(|f| s.proceeds(n).is_some_and(|p| p >= f));
    let hi = s.max_fill().min(left - 1);
    if hi >= 1 && pays(hi) {
        let (mut a, mut b) = (0i64, hi);
        while a + 1 < b {
            let mid = a + (b - a) / 2;
            if pays(mid) {
                b = mid;
            } else {
                a = mid;
            }
        }
        let m = s.min_fill.max(1).max(b);
        if m <= hi {
            return Some(m);
        }
    }
    // no partial fill: only the whole rest, inside the window (its payout joins the order's value)
    (left <= s.max_fill() && s.proceeds(left).is_some()).then_some(left)
}

/// Whether curve `s` has a partial fill at all by the matcher's rule: its window's largest partial fill walks and pays
/// `pay_floor` ([`curve_step_min`]).
fn window_pays(s: &kob_protocol::state::CurveAskState, pay_floor: Option<i64>) -> bool {
    let hi = s.max_fill().min(s.amount_left - 1);
    hi >= 1 && pay_floor.is_some_and(|f| s.proceeds(hi).is_some_and(|p| p >= f))
}

/// Most orders with a fixed quote one read of a book side takes: those a taker can fill now, best
/// by price per base unit (finding R4C2-2). Each costs the decoding of its tip state (a curve's up to 1,000
/// levels). A side of more is cut, and the answer says `truncated`.
pub const BOOK_ORDERS_MAX: usize = 1_000;

/// Most auction orders (their quote moves: a decaying ask, a rising bid, an armed entry), and apart
/// most orders that became fillable since the store's last commit, one read of a book side takes
/// (finding R4C2-2). Auctions are read apart because their limit, the order key, is not their quote: they
/// cannot take the places of the orders with a fixed quote.
pub const BOOK_MOVING_MAX: usize = 200;

/// The `book_live.auction` class of a row (findings R4C2-2, R5C2-1): a fixed quote, an auction, or dust.
///
/// **The rule of the book's places:** a place among the best [`BOOK_ORDERS_MAX`] of a side is taken only by an order that
/// offers a taker at least half the listing minimum (`min_order_value_sompi` / 2) of real value right now: what one fill
/// can take from it now by the matcher's own fill rules and KIP-9 ([`super::takeable::kas_offer`]), at the least favourable
/// quote of its window (an auction ask at its floor). Half: an honest bid placed at the listing minimum, which the listing
/// measures by its whole escrow, offers a little less than the minimum. An order below it is
/// dust (for example one its own maker filled down to one base unit): it stays listed and fillable, executors fill it, and
/// the reads take it from a range of its own of at most [`BOOK_MOVING_MAX`], as auctions, never from the 1,000.
pub(crate) const CLASS_FIXED: i64 = 0;
pub(crate) const CLASS_AUCTION: i64 = 1;
pub(crate) const CLASS_DUST: i64 = 2;

/// The `book_live` rows of one side (`?1` the token, `?2` the side) that a read takes, as a subquery
/// of `order_id`: the fillable rows at DAA `now` (and the wall clock `unix`), best first by key, at
/// most [`BOOK_ORDERS_MAX`] with a fixed quote, [`BOOK_MOVING_MAX`] auctions and, with `dust`,
/// [`BOOK_MOVING_MAX`] dust rows ([`CLASS_DUST`]); and at most [`BOOK_MOVING_MAX`] rows that opened
/// after the store's DAA score and by `now`.
///
/// A row that cannot be filled now (not active yet, a slice not open, expired, idle, past its
/// deadline, no exact custody, possibly frozen, a taker kind, an entry its UTXO cannot fund) has
/// `open` != 1 and is outside the index ranges read, so it costs nothing and takes no place
/// (`db::maintain_live_books`). The window terms skip only the rows whose window passed since the
/// store's last commit.
fn book_rows(now: i64, unix: Option<u64>, dust: bool) -> String {
    book_arms(now, unix, dust)
        .iter()
        .map(|(arm, cap, code)| format!("SELECT order_id, CASE WHEN ok IS NULL THEN {ARM_PENDING} ELSE {code} END AS arm, key, levels, offer, auction AS class, take_min, pay_floor FROM ({arm} LIMIT {cap})"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
}

/// The arm of a row the pending range took (opened since the last commit), and of a row the writer has not set yet
/// (`ok` NULL: its key may be an auction's limit): it is not in key order, so it is always decoded.
pub(crate) const ARM_PENDING: i64 = 3;

/// The index ranges of [`book_rows`], each without its LIMIT, its bound and its code: the class of
/// the rows it ranks by key ([`CLASS_FIXED`], [`CLASS_AUCTION`], [`CLASS_DUST`]), or [`ARM_PENDING`].
fn book_arms(now: i64, unix: Option<u64>, dust: bool) -> Vec<(String, usize, i64)> {
    let mut window = format!("(bl.closed_from IS NULL OR bl.closed_from > {now}) AND (bl.open_from IS NULL OR bl.open_from <= {now})");
    if let Some(u) = unix {
        window.push_str(&format!(" AND (bl.deadline IS NULL OR bl.deadline > {})", u.min(i64::MAX as u64)));
    }
    let side = "bl.token_id = (SELECT id FROM ids WHERE h = ?1) AND bl.side = ?2";
    let ranked = |auction: i64| {
        format!(
            "SELECT bl.order_id, bl.key, bl.ok, bl.levels, bl.offer, bl.auction, bl.take_min, bl.pay_floor FROM book_live bl INDEXED BY book_live_key WHERE {side} AND bl.open = 1 AND bl.auction = {auction} \
             AND {window} ORDER BY bl.key, bl.genesis_block, bl.covenant_id"
        )
    };
    let pending_dust = if dust { String::new() } else { format!(" AND bl.auction != {CLASS_DUST}") };
    let mut arms = vec![(ranked(CLASS_FIXED), BOOK_ORDERS_MAX, CLASS_FIXED), (ranked(CLASS_AUCTION), BOOK_MOVING_MAX, CLASS_AUCTION)];
    if dust {
        arms.push((ranked(CLASS_DUST), BOOK_MOVING_MAX, CLASS_DUST));
    }
    arms.push((
        format!(
            "SELECT bl.order_id, bl.key, bl.ok, bl.levels, bl.offer, bl.auction, bl.take_min, bl.pay_floor FROM book_live bl INDEXED BY book_live_pending WHERE {side} AND bl.open = 0 AND bl.open_from <= {now} AND {window}{pending_dust}"
        ),
        BOOK_MOVING_MAX,
        ARM_PENDING,
    ));
    arms
}

/// FROM of a read of one book side (`?1` the token, `?2` the side) at DAA `now`: the rows of
/// [`book_rows`], then their state and order rows (aliases `s` and `o`). With `dust` it takes the
/// dust rows too ([`CLASS_DUST`]).
pub(crate) fn book_from(now: i64, unix: Option<u64>, dust: bool) -> String {
    format!(
        "FROM ({}) b CROSS JOIN order_state s ON s.order_id = b.order_id CROSS JOIN orders o ON o.id = b.order_id",
        book_rows(now, unix, dust)
    )
}

/// Whether a book side at DAA `now` holds more fillable rows than one read takes.
pub(crate) fn book_beyond_scan(
    conn: &Connection,
    token: &Hash32,
    side: i64,
    now: i64,
    unix: Option<u64>,
    dust: bool,
) -> DbResult<bool> {
    for (arm, cap, _) in book_arms(now, unix, dust) {
        if conn.prepare(&format!("{arm} LIMIT 1 OFFSET {cap}"))?.exists(rusqlite::params![token.0.to_vec(), side])? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The orders of one side of the book of a token, best first, at most `depth`, and whether the
/// read was cut at [`BOOK_ORDERS_MAX`] or [`BOOK_MOVING_MAX`].
///
/// A `KobCurveAsk` is one row per remaining level (`curve_level`), each with that level's price
/// and size, all of one covenant id.
fn book_side_orders(
    conn: &Connection,
    ctx: &ReadCtx,
    token: &Hash32,
    side: i64,
    depth: usize,
    dust: bool,
) -> DbResult<(Vec<BookOrderView>, bool)> {
    let now = book_daa(conn, ctx)?;
    let live = fillable_now(now, ctx.now_unix);
    let pinned = pinned_template();
    let from = book_from(now, ctx.now_unix, dust);
    let sql = format!(
        "SELECT o.covenant_id, o.contract, o_mk.h, o.price, o.tip, o.min_fill, o.scale, o.expiry_daa, o.genesis_daa, \
                s.amount_exact, s.status, s.remaining_amount, s.cur_value, o.deadline, kob_ustate(u.state, {GENESIS_O}), u.created_daa, s.last_daa, \
                b.arm, b.offer, b.class, b.take_min, b.pay_floor \
         {from} \
         LEFT JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx{ORDER_IDS_O} \
         WHERE {BOOK_WHERE} AND {CUSTODY_OK} AND {live} AND {pinned} AND {RESTING_TIF}"
    );
    let mut st = conn.prepare(&sql)?;
    // The rows of an arm ranked by key come best first, and each has a level at its key (a curve: its
    // current level, its best). Once `depth` of them gave levels, a later one of that arm can only tie
    // the worst level kept, which the earlier row wins: it is not decoded. So a read decodes at
    // most `depth` orders of each ranked arm, whatever their number or levels.
    let mut taken = [0usize; 3];
    let rows = st.query_map(rusqlite::params![token.0.to_vec(), side], |r| {
        let arm: i64 = r.get(17)?;
        let ranked = usize::try_from(arm).ok().filter(|a| *a < taken.len() && arm != CLASS_AUCTION);
        if ranked.is_some_and(|a| taken[a] >= depth) {
            return Ok(None);
        }
        let expiry: Option<i64> = r.get(7)?;
        let genesis_daa: i64 = r.get(8)?;
        let exact: i64 = r.get(9)?;
        let status: String = r.get(10)?;
        let remaining: Option<i64> = r.get(11)?;
        let contract: String = r.get(1)?;
        let price: i64 = r.get(3)?;
        let deadline: Option<i64> = r.get(13)?;
        let raw_state: Option<Vec<u8>> = r.get(14)?;
        let utxo_daa: Option<i64> = r.get(15)?;
        let last_daa: i64 = r.get(16)?;
        // A taker in flight or a TWAP order between its slices is not in the book. The aggregated
        // levels leave it out the same way. The state is decoded once.
        let state = tip_state(&contract, raw_state);
        let mut levels = resting_levels_of(
            state.as_ref(),
            utxo_daa.unwrap_or(last_daa),
            price,
            remaining,
            r.get(18)?,
            r.get(20)?,
            r.get(21)?,
            depth,
            now,
        );
        if levels.is_empty() {
            return Ok(None);
        }
        if let Some(a) = ranked {
            taken[a] += 1;
        }
        // a curve (up to 1,000 levels): only its best `depth` can be shown
        best_levels(&mut levels, side, depth);
        let scale: Option<i64> = r.get(6)?;
        let auction = state.as_ref().zip(utxo_daa).and_then(|(s, d)| auction_of(s, d, ctx.node_daa));
        // A single level's amount is what can be filled now: a TWAP order's slice.
        let fillable = match levels.as_slice() {
            [(None, _, a)] => *a,
            _ => remaining,
        };
        let view = BookOrderView {
            covenant_id: hx(r.get(0)?),
            contract,
            dust: r.get::<_, Option<i64>>(19)? == Some(CLASS_DUST),
            maker: hxo(r.get(2)?),
            price: price.to_string(),
            quote: Some(auction.as_ref().map(|a| a.current_price.clone()).unwrap_or_else(|| price.to_string())),
            auction,
            tip: sompi(r.get(4)?),
            min_fill: sompi(r.get(5)?),
            scale,
            amount_left: sompi(remaining),
            fillable_now: sompi(fillable),
            amount_estimated: exact == 0 || remaining.is_none(),
            expired: expiry.is_some_and(|e| ctx.node_daa.is_some_and(|n| n as i64 >= e)),
            expiry_daa: expiry,
            status,
            cur_value: sompi(r.get(12)?),
            deadline_passed: deadline_passed(deadline, ctx),
            deadline,
            genesis_daa,
            confirmations: ctx.confirmations(genesis_daa),
            settled: ctx.settled(genesis_daa),
            curve_level: None,
        };
        let scale = scale.unwrap_or(1).max(1);
        // A curve's levels share its view; only the rows the answer keeps are rendered.
        let rows: Vec<(i64, i64, Option<Level>)> = match levels.as_slice() {
            [(None, quote, _)] => vec![(*quote, scale, None)],
            _ => levels.into_iter().map(|(l, p, a)| (p, scale, Some((l, p, a)))).collect(),
        };
        Ok(Some((view, rows)))
    })?;
    // Best first by the quote now per base unit (an auction moves away from its limit). The SQL
    // order (age, covenant id) breaks ties: the sort is stable, and the rows kept by a trim stay
    // ahead of the later ones. At most a few times `depth` rows are held.
    let sort = |out: &mut Vec<SortedRow>| {
        out.sort_by(|(qa, sa, _), (qb, sb, _)| {
            let o = (*qa as i128 * *sb as i128).cmp(&(*qb as i128 * *sa as i128));
            if side == 1 {
                o
            } else {
                o.reverse()
            }
        })
    };
    let trim_at = depth.saturating_mul(4).max(256);
    let mut views: Vec<BookOrderView> = vec![];
    let mut out: Vec<SortedRow> = vec![];
    for r in rows {
        if let Some((view, v)) = r? {
            let k = views.len();
            views.push(view);
            out.extend(v.into_iter().map(|(q, sc, l)| (q, sc, (k, l))));
            if out.len() > trim_at {
                sort(&mut out);
                out.truncate(depth);
            }
        }
    }
    sort(&mut out);
    // Cut is said of the ranges a taker acts on, never of the dust range alone (`dust_orders` counts it).
    let truncated = book_beyond_scan(conn, token, side, now, ctx.now_unix, false)?;
    let render = |(k, l): (usize, Option<Level>)| match l {
        None => views[k].clone(),
        Some((l, p, a)) => BookOrderView {
            price: p.to_string(),
            quote: Some(p.to_string()),
            amount_left: sompi(a),
            fillable_now: sompi(a),
            curve_level: l.map(|l| l as i64),
            ..views[k].clone()
        },
    };
    Ok((out.into_iter().take(depth).map(|(_, _, v)| render(v)).collect(), truncated))
}

/// A row of [`book_side_orders`] before it is rendered: its quote, scale, and its order view and level.
type SortedRow = (i64, i64, (usize, Option<Level>));

/// One level of an order before it is rendered: its curve level (none for a single price), price and amount.
type Level = (Option<usize>, i64, Option<i64>);

/// Keeps the levels of one order at its best `depth` prices, when it has more: the first `depth`
/// levels of the whole side are then exact.
fn best_prices(levels: &mut Vec<(Option<usize>, i64, Option<i64>)>, side: i64, depth: usize) {
    if levels.len() > depth {
        levels.sort_by(|a, b| if side == 1 { a.1.cmp(&b.1) } else { b.1.cmp(&a.1) });
        let mut distinct = 0;
        let cut = levels.iter().enumerate().position(|(i, l)| {
            distinct += usize::from(i == 0 || levels[i - 1].1 != l.1);
            distinct > depth
        });
        if let Some(k) = cut {
            levels.truncate(k);
        }
    }
}

/// Keeps the best `depth` levels of one order (best first by price, the curve's level order on a
/// tie), when it has more.
fn best_levels(levels: &mut Vec<(Option<usize>, i64, Option<i64>)>, side: i64, depth: usize) {
    if levels.len() > depth {
        levels.sort_by(|a, b| if side == 1 { a.1.cmp(&b.1) } else { b.1.cmp(&a.1) });
        levels.truncate(depth);
    }
}

/// One aggregated level before it is rendered: `((price, scale), (amount, orders, estimated))`.
pub(crate) type RawBookLevel = ((i64, i64), (i128, i64, bool, bool));

/// Aggregated levels of one side of a book, as numbers.
///
/// The levels are per (`price`, `scale`). The amounts are summed in 128 bits, because base units
/// of hostile orders can sum past an `i64`, where SQLite's `SUM` fails. The order is exact by the
/// price per base unit (`price / scale`, compared by cross-multiplication): asks ascending, bids
/// descending, and at one price per base unit by `price`, then `scale`, in the same direction.
///
/// Every live listed order of the side that a matcher may fill now ([`fillable_now`]) and that
/// rests there is read (the book of one token). It counts at its quote now for its resting
/// amount ([`resting_level_of`]): no IOC / FOK taker, a TWAP order once its slice is due and for
/// that slice, an auction at its current price. [`book_side_levels`] renders the first `depth`
/// levels. It is one scan of the live orders of the token. The 24 h statistics walk the same
/// orders with [`for_each_resting`] and keep only their sums.
pub(crate) fn book_side_sorted(
    conn: &Connection,
    ctx: &ReadCtx,
    token: &Hash32,
    side: i64,
    top: Option<usize>,
    dust: bool,
) -> DbResult<(Vec<RawBookLevel>, bool)> {
    // Maps (price, scale) to (amount, orders, estimated). A curve adds each remaining level's size
    // at its price, so its amount is counted once.
    type Levels = BTreeMap<(i64, i64), (i128, i64, bool, bool)>;
    let levels: std::cell::RefCell<Levels> = Default::default();
    // The keys of the best `top` distinct prices so far, ascending: a later row of a ranked arm whose
    // key is worse than the last cannot add to them. An equal one can: its amount counts.
    let kept: std::cell::RefCell<Vec<f64>> = Default::default();
    let sign = if side == 2 { -1.0 } else { 1.0 };
    let enough = |key: f64| top.is_some_and(|d| kept.borrow().len() >= d && worse(key, *kept.borrow().last().unwrap_or(&f64::MAX)));
    let (truncated, _) =
        for_each_resting(conn, ctx, token, side, dust, top.unwrap_or(usize::MAX), enough, |mut level, scale, exact, is_dust| {
            if let Some(d) = top {
                // a level worse than the best `top` prices so far cannot be among them: not sorted, not kept
                if let Some(last) = kept.borrow().get(d.saturating_sub(1)).copied() {
                    level.retain(|l| !worse(sign * l.1 as f64 / scale.max(1) as f64, last));
                }
                best_prices(&mut level, side, d);
            }
            let mut levels = levels.borrow_mut();
            for (_, price, remaining) in level {
                let l = levels.entry((price, scale.max(1))).or_insert((0, 0, false, true));
                l.0 += remaining.unwrap_or(0).max(0) as i128;
                l.1 += 1;
                l.2 |= remaining.is_none() || exact == 0;
                l.3 &= is_dust;
                if let Some(d) = top {
                    let k = sign * price as f64 / scale.max(1) as f64;
                    let mut kept = kept.borrow_mut();
                    if let Err(i) = kept.binary_search_by(|x| x.total_cmp(&k)) {
                        kept.insert(i, k);
                        kept.truncate(d);
                    }
                }
            }
        })?;
    let mut out: Vec<_> = levels.into_inner().into_iter().collect();
    out.sort_by(|((pa, sa), _), ((pb, sb), _)| {
        let o = (*pa as i128 * *sb as i128).cmp(&(*pb as i128 * *sa as i128)).then(pa.cmp(pb)).then(sa.cmp(sb));
        if side == 1 {
            o
        } else {
            o.reverse()
        }
    });
    Ok((out, truncated))
}

/// Whether `key` is worse (larger) than `than` by more than the rounding of the stored keys (`book_live.key`, a REAL).
///
/// The key is `price / scale` in f64. Its order is the exact order of the ratios while the prices are below 2^53 sompi
/// per whole token (9·10^7 KAS, beyond any real price; `sanity` caps a price at 2^60): only there can two ratios round
/// out of order and a row better by one unit be skipped at the depth-th place.
pub(crate) fn worse(key: f64, than: f64) -> bool {
    key > than + than.abs() * 1e-9 + f64::MIN_POSITIVE
}

/// Calls `f` with the resting levels of each live listed order of one side of the book of a
/// token, as [`book_side_sorted`] reads them: `(levels, scale, amount_exact)`, the levels as
/// [`resting_levels`] gives them, in no order. It returns whether the read stopped at
/// [`BOOK_ORDERS_MAX`] or [`BOOK_MOVING_MAX`] (finding R4C2-2): the orders it read are the best fillable ones by
/// price per base unit.
///
/// One order's levels are held at a time, so a reader that keeps what it needs as it goes holds
/// no more than that, whatever the book holds.
///
/// With `dust` it reads the dust rows too ([`CLASS_DUST`]); a read of the best price leaves them out,
/// since one base unit at any price would set it (finding R5C2-1).
///
/// `enough(key)`, asked before a row of a range ranked by key (`book_live.key`, the price per base
/// unit, a bid's negated: best first) is decoded, says that the reader needs nothing at that key or
/// worse: that row and the rest of its range are not decoded. Every level of a row is at its
/// key or worse. It also returns the levels of the side: of a row decoded, as it rests now; of a row
/// not decoded, as the writer stored them (`book_live.levels`: a curve's remaining levels, else 1).
pub(crate) fn for_each_resting(
    conn: &Connection,
    ctx: &ReadCtx,
    token: &Hash32,
    side: i64,
    dust: bool,
    limit: usize,
    enough: impl Fn(f64) -> bool,
    mut f: impl FnMut(Vec<(Option<usize>, i64, Option<i64>)>, i64, i64, bool),
) -> DbResult<(bool, i64)> {
    let now = book_daa(conn, ctx)?;
    let live = fillable_now(now, ctx.now_unix);
    let pinned = pinned_template();
    let from = book_from(now, ctx.now_unix, dust);
    let sql = format!(
        "SELECT o.price, COALESCE(o.scale, 1), s.remaining_amount, s.amount_exact, o.contract, kob_ustate(u.state, {GENESIS_O}), \
                COALESCE(u.created_daa, s.last_daa), b.offer, b.arm, b.key, b.levels, b.class, b.take_min, b.pay_floor \
                {from} \
                LEFT JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx{ORDER_IDS_O} \
                WHERE {BOOK_WHERE} AND {CUSTODY_OK} AND {live} AND {pinned} AND {RESTING_TIF}"
    );
    let mut st = conn.prepare(&sql)?;
    let mut done = [false; 3];
    let mut counted = 0i64;
    let mut rows = st.query(rusqlite::params![token.0.to_vec(), side])?;
    while let Some(r) = rows.next()? {
        let arm: i64 = r.get(8)?;
        let ranked = usize::try_from(arm).ok().filter(|a| *a < done.len() && arm != CLASS_AUCTION);
        if let Some(a) = ranked {
            if done[a] || enough(r.get::<_, f64>(9)?) {
                done[a] = true;
                counted += r.get::<_, Option<i64>>(10)?.unwrap_or(1);
                continue;
            }
        }
        let (price, remaining): (i64, Option<i64>) = (r.get(0)?, r.get(2)?);
        let contract: String = r.get(4)?;
        let level = resting_levels(&contract, r.get(5)?, r.get(6)?, price, remaining, r.get(7)?, r.get(12)?, r.get(13)?, limit, now);
        // a curve read to `limit` levels counts the levels the writer stored for it (the whole sequence)
        counted += match r.get::<_, Option<i64>>(10)? {
            Some(n) if contract == TemplateId::KobCurveAsk.name() => n.max(level.len() as i64),
            _ => level.len() as i64,
        };
        // a pending row is dust by its class, not its arm
        f(level, r.get::<_, i64>(1)?, r.get::<_, i64>(3)?, r.get::<_, Option<i64>>(11)? == Some(CLASS_DUST));
    }
    Ok((book_beyond_scan(conn, token, side, now, ctx.now_unix, dust)?, counted))
}

/// When the current state of a live KAS-book order can be filled, as `db::maintain_live_books`
/// stores it in `book_live` (finding R4C2-2): the rules of [`fillable_now`], [`RESTING_TIF`],
/// [`CUSTODY_OK`], [`NOT_FROZEN`] and [`resting_level_of`], as DAA bounds.
pub(crate) struct LiveWindow {
    /// The order can be filled while the window is open: exact custody, not possibly frozen, a
    /// known state with an amount left, a pinned template, a resting (GTC) kind, not an empty curve.
    pub ok: bool,
    /// `activeFrom`; for a TWAP / DCA order, also its UTXO's DAA plus `interval` (its slice).
    pub open_from: i64,
    /// The expiry, and for every kind but a curve the soft expiry (its UTXO's DAA plus 90 days).
    pub closed_from: i64,
    /// The day-order deadline (unix seconds).
    pub deadline: Option<i64>,
    /// The quote moves ([`auction_of`]).
    pub auction: bool,
    /// Worth less than half the listing minimum to a taker now ([`CLASS_DUST`]).
    pub dust: bool,
    /// Base units one fill can take ([`super::takeable::Offer`]): what a book shows of the order at most.
    pub offer: i64,
    /// A curve's smallest valid fill ([`super::takeable::Offer::take_min`]); `None` for any other kind.
    pub take_min: Option<i64>,
    /// A curve's least payout of a partial fill (`matcher::candidate::curve_pay_floor`, from its carrier and custody);
    /// `None` for any other kind, or a curve whose every fill must end it.
    pub pay_floor: Option<i64>,
    /// The key of a curve: its current level's price per base unit (negated for a bid). `None`:
    /// the limit, as the trigger wrote it.
    pub key: Option<f64>,
    /// The resting levels a book read counts for it (a curve: its remaining levels), so the statistics
    /// count them without decoding.
    pub levels: i64,
    /// What a pair book takes of a pair order (`pairs::PairSpec`); `None` for a KAS-book order.
    pub pair: Option<super::pairs::PairSpec>,
}

impl LiveWindow {
    /// The `book_live.auction` class the reads take the row by.
    pub fn class(&self) -> i64 {
        if self.dust {
            CLASS_DUST
        } else if self.auction {
            CLASS_AUCTION
        } else {
            CLASS_FIXED
        }
    }
}

/// Whether the store knows `token`: an order names it (as its token or a pair's quote), it was seen (`token_events`) or it
/// is declared (KCC-23). Four index probes (finding R7C2b-1).
pub fn token_known(conn: &Connection, token: &Hash32) -> DbResult<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM orders INDEXED BY orders_token_genesis WHERE token_id = (SELECT id FROM ids WHERE h = ?1)) \
             OR EXISTS (SELECT 1 FROM orders INDEXED BY orders_quote_genesis WHERE quote_id = (SELECT id FROM ids WHERE h = ?1)) \
             OR EXISTS (SELECT 1 FROM token_events WHERE token_cov_id = ?1) OR EXISTS (SELECT 1 FROM kcc23_declarations WHERE covenant_id = ?1)",
        )?
        .query_row([token.0.to_vec()], |r| r.get(0))?)
}

/// The listed order `order_id` as the matcher sees it, for the writer's decision of its row: a read that panics or fails
/// is no order (the row is not open, it is counted, and the commit goes on).
pub(crate) fn guarded_order(conn: &Connection, order_id: i64) -> Option<crate::matcher::book::ListedOrder> {
    match crate::indexer::processor::guarded(|| super::book::listed_order_of(conn, order_id)) {
        Some(Ok(o)) => o,
        Some(Err(e)) => {
            UNDECIDED_ROWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(order_id, "live book: the order could not be read for its row, so it is not open: {e}");
            None
        }
        None => {
            UNDECIDED_ROWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            None
        }
    }
}

/// Whether the order view's parts render a state without a panic: its auction, repeat, pair, curve and delivery views
/// and its JSON. A row of a state that does not is in no book, so no book shows an order its view cannot.
pub(crate) fn renders(s: &AnyState, udaa: i64, now: i64) -> bool {
    crate::indexer::processor::guarded(|| {
        let _ = auction_of(s, udaa, u64::try_from(now).ok());
        let _ = repeat_of(s);
        let _ = curve_view(s);
        let _ = crate::indexer::delivery::block_of(s);
        let _ = s.delivery();
        if s.is_pair() {
            let _ = pair_view(s, true, None);
        }
        serde_json::to_value(s).is_ok()
    })
    .unwrap_or(false)
}

/// Rows the writer could not decide (a panic or an error reading or judging their order): they are not open.
pub static UNDECIDED_ROWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The [`LiveWindow`] of the live KAS-book order `order_id`, its dust bound `dust_below` sompi (half the listing
/// minimum); `None` when it has no state row.
pub(crate) fn book_window(conn: &Connection, order_id: i64, dust_below: i64, daa: i64) -> DbResult<Option<LiveWindow>> {
    use kob_protocol::state::{MAX_IDLE, TIF_GTC};
    let sql = format!(
        "SELECT o.contract, kob_ustate(u.state, {GENESIS_O}), COALESCE(u.created_daa, s.last_daa), COALESCE(o.active_from, 0), \
                o.expiry_daa, o.deadline, o.price, COALESCE(o.scale, 1), o.side, s.remaining_amount, \
                COALESCE((s.status IN ('open','partial') AND s.state_known = 1 AND {HAS_AMOUNT} AND {NOT_FROZEN} AND {CUSTODY_OK} AND {pinned} AND {RESTING_TIF}), 0), \
                s.cur_value \
         FROM order_state s CROSS JOIN orders o ON o.id = s.order_id \
         LEFT JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx{ORDER_IDS_O} WHERE s.order_id = ?1",
        pinned = pinned_template()
    );
    // It runs in every commit: a NULL anywhere (a compound condition over a NULL column is NULL) reads
    // as not fillable, never as an error that would fail every commit.
    let row = conn
        .prepare_cached(&sql)?
        .query_row([order_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<Vec<u8>>>(1)?,
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<i64>>(7)?.unwrap_or(1),
                r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<bool>>(10)?.unwrap_or(false),
                r.get::<_, Option<i64>>(11)?,
            ))
        })
        .optional()?;
    let Some((contract, raw, udaa, active_from, expiry, deadline, price, scale, side, _remaining, sql_ok, _value)) = row else {
        return Ok(None);
    };
    let state = tip_state(&contract, raw);
    let curve = contract == TemplateId::KobCurveAsk.name();
    // A TWAP / DCA slice opens `interval` after the UTXO; a taker kind never rests.
    let (resting, slice_open) = match &state {
        Some(AnyState::KobAsk(a) | AnyState::KobAskKron(a)) => {
            (a.tif == TIF_GTC, if a.interval > 0 { udaa.saturating_add(a.interval) } else { 0 })
        }
        Some(AnyState::KobBid(b) | AnyState::KobBidKron(b)) => {
            (b.tif == TIF_GTC, if b.interval > 0 { udaa.saturating_add(b.interval) } else { 0 })
        }
        _ => (true, 0),
    };
    let sign = if side == 2 { -1.0 } else { 1.0 };
    let curve_ok = match &state {
        Some(AnyState::KobCurveAsk(c)) => c.price_now().is_some() && !crate::model::curve_levels(c).is_empty(),
        _ => true,
    };
    let priced = price.is_some() || curve;
    let open_from = active_from.max(slice_open);
    let closed_from = expiry.unwrap_or(i64::MAX).min(if curve { i64::MAX } else { udaa.saturating_add(MAX_IDLE) });
    let auction = state.as_ref().is_some_and(|s| auction_of(s, udaa, None).is_some());
    // What one fill can take, and what the taker pays or gets for it, by the matcher's own rules for
    // the order as it stands (finding R6C2a-2): an order no fill can take cannot be filled and takes no place.
    // It is the least of what it offers at both ends of the row's window (finding R7C2a-1): its first DAA (from the
    // commit on) and its last. Every kind's offer is monotone over the window, so the smaller end is its
    // least favourable moment: a fixed quote does not move; a decaying ask falls to its floor (least at the
    // end); a rising bid rises from its first quote with a buying power fixed at its highest (least at the
    // start); an armed entry's band moves one way from its stop to its limit; a TWAP or DCA slice is the
    // same slice at each opening. The ends never pass the window: a row decided late is judged
    // at its last DAA, and the window, not the offer, says it closed.
    let last = closed_from.saturating_sub(1).max(udaa);
    let first = open_from.max(daa).max(udaa).min(last);
    let listed = guarded_order(conn, order_id);
    let offer = match &listed {
        Some(o) => crate::indexer::processor::guarded(|| {
            let (a, b) = (super::takeable::kas_offer(o, first), super::takeable::kas_offer(o, last));
            super::takeable::Offer {
                amount: a.amount.min(b.amount),
                value: a.value.min(b.value),
                take_min: a.take_min.max(b.take_min),
            }
        })
        .unwrap_or_default(),
        None => super::takeable::Offer::default(),
    };
    // a curve's least partial payout: its carrier and custody stay over its life, so the reads apply it to every step
    let pay_floor = match (&state, &listed) {
        (Some(AnyState::KobCurveAsk(_)), Some(o)) => {
            let kas = |v: u64| v.min(i64::MAX as u64) as i64;
            crate::matcher::candidate::curve_pay_floor(kas(o.order.utxo.amount), o.custody.as_ref().map_or(0, |c| kas(c.utxo.amount)))
        }
        _ => None,
    };
    // A curve is ranked by its smallest valid fill, at the mean price a taker pays for it (finding R7C2a-2): one cheap unit
    // bundled by its minimum fill with dear ones does not take the place of its cheap level.
    let key = match &state {
        Some(AnyState::KobCurveAsk(c)) => crate::model::curve_fill_price(c, offer.take_min.clamp(1, c.amount_left.max(1)))
            .map(|p| sign * p as f64 / scale.max(1) as f64),
        _ => None,
    };
    // A row whose order view could not be rendered is in no book: the view's parts run here as they would there.
    let renderable = state.as_ref().is_none_or(|s| renders(s, udaa, first));
    // Dust: one fill takes less than `dust_below` (half the listing minimum) of real value from it
    // there. It is read in a range of its own ([`CLASS_DUST`], finding R5C2-1).
    let dust = offer.value < dust_below as i128;
    Ok(Some(LiveWindow {
        ok: sql_ok && resting && curve_ok && priced && renderable && offer.amount > 0,
        open_from,
        closed_from,
        deadline,
        auction,
        dust,
        offer: offer.amount,
        take_min: matches!(state, Some(AnyState::KobCurveAsk(_))).then_some(offer.take_min),
        pay_floor,
        key,
        levels: match &state {
            // every table level the shown sequence covers (a bundle covers several): the counts of the statistics
            Some(AnyState::KobCurveAsk(c)) => {
                let covered: i64 = curve_shown(c, Some(offer.take_min), pay_floor, usize::MAX).iter().map(|l| l.2.unwrap_or(0)).sum();
                curve_levels_covered(c, covered)
            }
            _ => 1,
        },
        pair: None,
    }))
}

fn book_side_levels(
    conn: &Connection,
    ctx: &ReadCtx,
    token: &Hash32,
    side: i64,
    depth: usize,
    dust: bool,
) -> DbResult<(Vec<LevelView>, bool)> {
    let (levels, _) = book_side_sorted(conn, ctx, token, side, Some(depth), dust)?;
    let truncated = book_beyond_scan(conn, token, side, book_daa(conn, ctx)?, ctx.now_unix, false)?;
    let levels = levels
        .into_iter()
        .take(depth)
        .map(|((price, scale), (amount, orders, estimated, dust))| LevelView {
            price: price.to_string(),
            amount: amount.to_string(),
            amount_estimated: estimated,
            dust,
            orders,
            scale,
        })
        .collect();
    Ok((levels, truncated))
}

fn deadline_passed(deadline: Option<i64>, ctx: &ReadCtx) -> bool {
    matches!((deadline, ctx.now_unix), (Some(d), Some(n)) if n as i64 >= d)
}

/// The decoded tip state of an order UTXO, or `None` when unknown or undecodable.
pub fn tip_state(contract: &str, state: Option<Vec<u8>>) -> Option<AnyState> {
    let id = TemplateId::from_name(contract)?;
    AnyState::decode(id, &state?).ok()
}

/// An auction in progress: a decaying ask, a rising bid, an armed stop leg or an armed stop entry.
#[derive(Debug, Clone, Serialize)]
pub struct AuctionView {
    /// `decay` (ask), `rise` (bid), `stop` (armed stop leg) or `entry` (armed stop entry).
    ///
    /// A pair order's auctions have the same kinds with prices in token B base units per whole A
    /// (`pair_decay`, `pair_rise`, `pair_stop`, `pair_entry`).
    pub kind: &'static str,
    /// DAA score the price path starts from.
    pub origin_daa: i64,
    pub start_price: String,
    /// The bound the price path ends at.
    pub end_price: String,
    /// The quote at the node's current DAA score (the start price until `origin_daa`).
    pub current_price: String,
    pub elapsed_daa: i64,
    /// The path has reached its end price.
    pub complete: bool,
}

/// Auction path of a tip state at the node's DAA score.
///
/// All arithmetic is guarded, because the values come from chain content.
pub fn auction_of(state: &AnyState, utxo_daa: i64, node_daa: Option<u64>) -> Option<AuctionView> {
    let now = node_daa.map(|n| n as i64);
    crate::indexer::processor::guarded(|| {
        let view = |kind: &'static str, origin: i64, start: i64, end: i64, cur: &dyn Fn(i64) -> i64| {
            let t = now.map(|n| n.max(origin)).unwrap_or(origin);
            let current = cur(t);
            AuctionView {
                kind,
                origin_daa: origin,
                start_price: start.to_string(),
                end_price: end.to_string(),
                current_price: current.to_string(),
                elapsed_daa: t - origin,
                complete: current == end,
            }
        };
        match state {
            AnyState::KobAsk(a) | AnyState::KobAskKron(a) if a.slope > 0 && a.decay_step > 0 => {
                Some(view("decay", a.origin(utxo_daa)?, a.price, a.price_end, &|t| a.price_at(t, utxo_daa).unwrap_or(a.price_end)))
            }
            AnyState::KobBid(b) | AnyState::KobBidKron(b) if b.slope > 0 && b.decay_step > 0 => {
                Some(view("rise", b.origin(utxo_daa)?, b.price, b.price_end, &|t| b.price_at(t, utxo_daa).unwrap_or(b.price_end)))
            }
            AnyState::KobCondAsk(c) | AnyState::KobCondAskKron(c) if c.armed != 0 && c.band_daa > 0 => {
                let o = armed_origin(c.armed, utxo_daa)?;
                Some(view("stop", o, c.stop_price, c.stop_floor(), &|t| c.stop_at(false, t, utxo_daa).unwrap_or(c.stop_floor())))
            }
            AnyState::KobCondBid(c) | AnyState::KobCondBidKron(c) if c.armed != 0 && c.band_daa > 0 => {
                let o = armed_origin(c.armed, utxo_daa)?;
                Some(view("stop", o, c.stop_price, c.stop_ceiling(), &|t| c.stop_at(false, t, utxo_daa).unwrap_or(c.stop_ceiling())))
            }
            AnyState::KobIfdBid(b) | AnyState::KobIfdBidKron(b) if b.entry_stop > 0 && b.armed != 0 && b.band_daa > 0 => {
                let o = armed_origin(b.armed, utxo_daa)?;
                Some(view("entry", o, b.entry_stop, b.price, &|t| b.price_at(false, t, utxo_daa).unwrap_or(b.price)))
            }
            AnyState::KobIfdAsk(a) | AnyState::KobIfdAskKron(a) if a.entry_stop > 0 && a.armed != 0 && a.band_daa > 0 => {
                let o = armed_origin(a.armed, utxo_daa)?;
                Some(view("entry", o, a.entry_stop, a.price, &|t| a.price_at(false, t, utxo_daa).unwrap_or(a.price)))
            }
            // The pair kinds: prices in token B base units per whole A.
            AnyState::KobPair(p) if p.slope > 0 && p.decay_step > 0 => {
                let kind = if p.is_ask() { "pair_decay" } else { "pair_rise" };
                Some(view(kind, p.origin(utxo_daa)?, p.price, p.price_end, &|t| p.price_at(t, utxo_daa).unwrap_or(p.price_end)))
            }
            AnyState::KobCondPair(c) if c.armed != 0 && c.band_daa > 0 => {
                let o = armed_origin(c.armed, utxo_daa)?;
                Some(view("pair_stop", o, c.stop_price, c.stop_worst(), &|t| c.stop_at(false, t, utxo_daa).unwrap_or(c.stop_worst())))
            }
            AnyState::KobIfdPair(e) if e.entry_stop > 0 && e.armed != 0 && e.band_daa > 0 => {
                let o = armed_origin(e.armed, utxo_daa)?;
                Some(view("pair_entry", o, e.entry_stop, e.price, &|t| e.price_at(false, t, utxo_daa).unwrap_or(e.price)))
            }
            _ => None,
        }
    })
    .flatten()
}

/// The listed book of one token: asks ascending, bids descending (ties by age, then covenant id).
///
/// A side of more than [`BOOK_ORDERS_MAX`] orders a taker can fill now (or [`BOOK_MOVING_MAX`] auctions) is
/// read as its best that many by price per base unit, and `truncated` says so (finding R4C2-2). Orders that
/// cannot be filled now take no place ([`book_from`]).
pub fn book(conn: &Connection, ctx: &ReadCtx, token: &Hash32, depth: usize, aggregate: bool) -> DbResult<BookView> {
    book_with(conn, ctx, token, depth, aggregate, false)
}

/// [`book`], with the dust range in the answer when `include_dust`, each such order or level marked
/// `dust`. Without it no dust is in the answer, so no client needs a dust rule
/// of its own; `dust_orders` says how many were left out.
pub fn book_with(
    conn: &Connection,
    ctx: &ReadCtx,
    token: &Hash32,
    depth: usize,
    aggregate: bool,
    include_dust: bool,
) -> DbResult<BookView> {
    let (asks, bids, truncated) = if aggregate {
        let (a, ta) = book_side_levels(conn, ctx, token, 1, depth, include_dust)?;
        let (b, tb) = book_side_levels(conn, ctx, token, 2, depth, include_dust)?;
        (BookSide::Levels(a), BookSide::Levels(b), ta || tb)
    } else {
        let (a, ta) = book_side_orders(conn, ctx, token, 1, depth, include_dust)?;
        let (b, tb) = book_side_orders(conn, ctx, token, 2, depth, include_dust)?;
        (BookSide::Orders(a), BookSide::Orders(b), ta || tb)
    };
    let dust_orders = dust_count(conn, ctx, token, 1)? + dust_count(conn, ctx, token, 2)?;
    Ok(BookView { token: token.to_hex(), aggregated: aggregate, node_daa: ctx.node_daa, asks, bids, truncated, dust_orders })
}

/// The aggregated book for `/v1/depth`: per side every level (of any scale) whose price per base unit is among the best
/// `n`, and whether each side (asks, bids) had `n` such prices. A read of `n` prices per base unit decodes no more orders than a
/// book read of depth `n`, where fetching more raw levels to merge the scales would decode several times as many.
pub(crate) fn book_by_unit_price(
    conn: &Connection,
    ctx: &ReadCtx,
    token: &Hash32,
    n: usize,
    include_dust: bool,
) -> DbResult<(BookView, [bool; 2])> {
    let mut full = [false; 2];
    let mut side_of = |side: i64| -> DbResult<Vec<LevelView>> {
        let (levels, _) = book_side_sorted(conn, ctx, token, side, Some(n), include_dust)?;
        let (mut out, mut ratios, mut last) = (vec![], 0usize, None::<(i64, i64)>);
        for ((price, scale), (amount, orders, estimated, dust)) in levels {
            if last.is_none_or(|(p, s)| p as i128 * scale as i128 != price as i128 * s as i128) {
                ratios += 1;
                if ratios > n {
                    break;
                }
            }
            last = Some((price, scale));
            out.push(LevelView {
                price: price.to_string(),
                amount: amount.to_string(),
                amount_estimated: estimated,
                dust,
                orders,
                scale,
            });
        }
        full[(side - 1) as usize] = ratios >= n;
        Ok(out)
    };
    let (asks, bids) = (side_of(1)?, side_of(2)?);
    let now = book_daa(conn, ctx)?;
    let truncated =
        book_beyond_scan(conn, token, 1, now, ctx.now_unix, false)? || book_beyond_scan(conn, token, 2, now, ctx.now_unix, false)?;
    let dust_orders = dust_count(conn, ctx, token, 1)? + dust_count(conn, ctx, token, 2)?;
    let v = BookView {
        token: token.to_hex(),
        aggregated: true,
        node_daa: ctx.node_daa,
        asks: BookSide::Levels(asks),
        bids: BookSide::Levels(bids),
        truncated,
        dust_orders,
    };
    Ok((v, full))
}

/// The dust orders of one side a taker can fill now, at most [`BOOK_ORDERS_MAX`] + 2 [`BOOK_MOVING_MAX`].
pub(crate) fn dust_count(conn: &Connection, ctx: &ReadCtx, token: &Hash32, side: i64) -> DbResult<i64> {
    let now = book_daa(conn, ctx)?;
    let mut window = format!("(bl.closed_from IS NULL OR bl.closed_from > {now}) AND (bl.open_from IS NULL OR bl.open_from <= {now})");
    if let Some(u) = ctx.now_unix {
        window.push_str(&format!(" AND (bl.deadline IS NULL OR bl.deadline > {})", u.min(i64::MAX as u64)));
    }
    let sql = format!(
        "SELECT COUNT(*) FROM (SELECT 1 FROM book_live bl INDEXED BY book_live_key WHERE bl.token_id = (SELECT id FROM ids WHERE h = ?1) \
         AND bl.side = ?2 AND bl.open = 1 AND bl.auction = {CLASS_DUST} AND {window} LIMIT {})",
        BOOK_ORDERS_MAX + 2 * BOOK_MOVING_MAX
    );
    Ok(conn.prepare_cached(&sql)?.query_row(rusqlite::params![token.0.to_vec(), side], |r| r.get(0))?)
}

// ---------------------------------------------------------------------------------------------
// Orders

/// Where an order was created: its transaction, output, block and confirmations.
#[derive(Debug, Clone, Serialize)]
pub struct GenesisView {
    pub txid: Option<String>,
    pub out: Option<i64>,
    pub block_seq: i64,
    pub daa: i64,
    pub confirmations: Option<i64>,
    pub settled: bool,
}

/// An outpoint with its value in sompi.
#[derive(Debug, Clone, Serialize)]
pub struct OutpointView {
    pub txid: String,
    pub index: i64,
    pub value: Option<String>,
}

/// An order as `GET /v1/orders` and `GET /v1/orders/{id}` serve it.
#[derive(Debug, Clone, Serialize)]
pub struct OrderView {
    pub covenant_id: String,
    pub contract: String,
    pub template_hash: String,
    pub family: i64,
    /// 1 sells the token, 2 buys the token.
    pub side: i64,
    pub maker: Option<String>,
    pub token: Option<String>,
    pub token_template_hash: Option<String>,
    /// KCC-20 extension commitment of the token.
    ///
    /// For the bid kinds it comes from the state, for the ask kinds from the placement custody.
    pub extension_commitment: Option<String>,
    /// Base units per whole token, the price denominator.
    ///
    /// For a pair order it is the scale of its base token A.
    pub scale: Option<i64>,
    /// Smallest fill in base units, unless the fill takes everything left.
    ///
    /// For a bid, unless it ends the bid.
    pub min_fill: Option<String>,
    /// The limit, in sompi per whole token.
    ///
    /// It is `null` for the conditional kinds and the pair orders (see `pair.price`).
    pub price: Option<String>,
    /// Priority tip, in sompi per whole token.
    ///
    /// For a pair order it is KAS per whole A, released to the filler.
    pub tip: Option<String>,
    pub tif: Option<i64>,
    pub expiry_daa: Option<i64>,
    pub active_from: Option<i64>,
    pub in_book: bool,
    /// Bids: the rate a fill consumes the escrow at, `pMax + tip` sompi per whole token.
    ///
    /// For buy-first entries it is `price + tip`.
    pub budget_rate: Option<String>,
    pub reserve: Option<String>,
    /// Base units at creation (`amountLeft`).
    ///
    /// It is `null` for a bid, whose quantity is its escrow.
    pub initial_amount: Option<String>,
    pub listed: bool,
    pub unlisted_reason: Option<String>,
    pub origin: String,
    pub parent: Option<String>,
    pub genesis: GenesisView,
    pub status: String,
    /// Base units filled so far.
    pub filled_amount: String,
    /// Base units left: `amountLeft` of the current state.
    ///
    /// For a bid it is the buying power, the most its escrow buys in one fill.
    pub amount_left: Option<String>,
    pub amount_estimated: bool,
    pub current: Option<OutpointView>,
    pub state_known: bool,
    /// The decoded state of the current UTXO, when proven.
    ///
    /// It is `{"kind", "state"}`, with 64-bit fields as strings.
    pub state: Option<Value>,
    /// The placement state of an order without a current state, decoded like `state`.
    ///
    /// An order without a current state is closed or not proven. The placement state lets a client
    /// still show the type and terms of the order. It is never the basis of a spend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placed_state: Option<Value>,
    /// Set when the order was closed by a transaction on a lane other than the native one (R9-K,
    /// `docs/spec/indexer-lanes.md`): `{"reason": "spent_on_other_lane", "txid", "lane", "note", "remainder": [{"txid",
    /// "index", "value", "amount_left", "state"}]}`. KOB state is created only by native-lane transactions, so the index
    /// stops following the order there; what the spend left under the order's covenant id is the remainder, which the
    /// maker can import (`kobd db import-orders`) or find and cancel with `kob recover` (`--amount-left`). `state` is the
    /// encoded state of the remainder when it could be proven from its script, else null. Only on the single-order view
    /// and on a maker's list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane_end: Option<Value>,
    /// DAA score of the block that created the current UTXO.
    pub current_daa: Option<i64>,
    /// Deadline of a day order, in UTC unix seconds, from the placement record.
    ///
    /// Conforming matchers do not fill after it.
    pub deadline: Option<i64>,
    pub deadline_passed: bool,
    /// DAA score from which anyone may refund.
    ///
    /// It follows from the soft expiry, 90 days idle, and the IOC / FOK kill time.
    pub refund_due_daa: Option<i64>,
    /// The kill time of an IOC / FOK order: `max(UTXO DAA, activeFrom) + 600`, or the expiry if
    /// earlier.
    pub kill_daa: Option<i64>,
    /// Auction in progress (decay, rise, armed stop leg or stop entry): start and current price.
    pub auction: Option<AuctionView>,
    /// Quote now: the auction price, else the limit.
    pub quote: Option<String>,
    /// Repeat IFD / IFO: the entry role or the booked exit role.
    ///
    /// The entry role carries `rpt_amount`, the amount left to re-arm.
    pub repeat: Option<RepeatView>,
    /// Exact custody of the ask kinds: the token UTXO holding `amountLeft` base units.
    ///
    /// It is set on single-order lookups and on the live orders of a `maker=` list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody: Option<CustodyView>,
    /// How a fill hands the bought tokens to the maker (`docs/design/bid-delivery-spec.md`):
    /// `wallet` (mode 0: a new token UTXO per fill), `order` (mode 1: the order keeps them in its
    /// bought-custody until it ends, is refunded, cancelled or claimed) or `topup` (mode 2: a fill
    /// may top up the maker's receive UTXO and keep `topup_tip`).
    ///
    /// It is set for the delivering kinds (`KobBid`, `KobCondBid`, `KobPair`, `KobCondPair` and
    /// the KRON twins, always `wallet`) and, for an if-done entry (`KobIfdAsk`, `KobIfdPair`), is
    /// the mode its exits deliver in. An order placed before the delivery modes reads `wallet`.
    /// From the current state, else the placement state. Absent for the other kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<&'static str>,
    /// `delivery` as the state's `mode` (0, 1, 2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_mode: Option<i64>,
    /// Mode 1: base units the bought-custody holds now (the current state's `bought`). 0 for the
    /// other modes, and once a claim took them (`bought` < `filled_amount`). Absent without a
    /// current state, or for a kind that does not deliver.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bought: Option<String>,
    /// Mode 2: the sompi a top-up fill keeps (`topupTip`), "0" otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topup_tip: Option<String>,
    /// Mode 2: the smallest guard threshold of a receive UTXO a fill may top up
    /// (`recvThreshold`, base units), "0" otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recv_threshold: Option<String>,
    /// Mode 1: the exact bought-custody check, as `custody` is for an ask. `expected_amount` is
    /// `bought`; `utxo` the live token UTXO of role `bought` (owned by the order id); `ok` when
    /// exactly one holds `bought` (none for `bought` = 0). A bid's `custody` is this view too
    /// while `bought` > 0.
    ///
    /// It is set on single-order lookups and on the live orders of a `maker=` list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bought_custody: Option<CustodyView>,
    /// Stray token UTXOs owned by the order id. They are never liquidity.
    ///
    /// It is set on single-order lookups and on the live orders of a `maker=` list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strays: Option<Vec<TokenUtxoView>>,
    /// Number of live strays, when `strays` holds only the first [`MAX_VIEW_STRAYS`] of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strays_total: Option<i64>,
    pub last_block: i64,
    pub last_daa: i64,
    pub confirmations: Option<i64>,
    pub settled: bool,
    /// The order is open or partially filled past `expiry_daa`, so a refund is pending.
    pub expired: bool,
    /// The pre-simulation of this order's next fill was rejected by the token program.
    ///
    /// A frozen or blacklisted balance, or a program that changed its rules, can cause that. The
    /// order is not listed as live liquidity. Cancel or refund still work if the program lets the
    /// covenant move the tokens. The flag clears when a later pre-simulation passes or the order
    /// moves.
    pub possibly_frozen: bool,
    /// What `possibly_frozen` rests on: this operator's own engine pre-simulation.
    ///
    /// It is a judgement of the matcher of the operator, not chain data, and another operator may
    /// see none. `null` when the order is not flagged.
    pub possibly_frozen_basis: Option<&'static str>,
    /// Why the order is flagged (`possibly_frozen`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen_reason: Option<String>,
    /// Covenant ids of orders created by this order (IFD exits).
    ///
    /// It is set only on single-order lookups.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<String>>,
    /// Number of child orders, when `children` holds only the newest [`MAX_VIEW_CHILDREN`] of
    /// them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children_total: Option<i64>,
    /// Pair orders (`KobPair`, `KobCondPair`, `KobIfdPair`): the pair, the side, the price in token
    /// B and the custodies.
    ///
    /// `token` is the base token A. `price` and `quote` are null, because there is no KAS price.
    /// `tip` is the KAS tip per whole A.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair: Option<PairView>,
    /// A `KobCurveAsk`: its levels, from its current state. `price` and `quote` are the current
    /// level's price; `expiry_daa` is null (a curve rests until sold out or cancelled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub curve: Option<CurveView>,
    /// Warnings a client must show for the tokens of the order, derived from the registry's facts.
    ///
    /// See `docs/spec/matcher.md` 1.2a. `genesis_unverified` is given unless the registry says
    /// `genesis_verified: true` of every token the order trades (a pair order: A and B).
    /// `live_mint_authority` is given when a genesis record of one of them lists a live mint
    /// authority. The API fills the field ([`OrderView::with_warnings`]), because it holds the
    /// token registry.
    pub warnings: Vec<&'static str>,
    /// The order is under a retired template of the cancel-only table (`kob_protocol::retired`).
    ///
    /// `template_hash` names the template. Only the cancel of its maker is ever built for it. Only
    /// the single-order view serves such an order, and no list, book or plan includes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_only: Option<bool>,
}

impl OrderView {
    /// The covenant ids of the tokens the order trades: its token and a pair order's quote token B.
    pub fn token_ids(&self) -> Vec<Hash32> {
        let mut out: Vec<Hash32> = vec![];
        for t in self.token.iter().chain(self.pair.as_ref().map(|p| &p.quote)) {
            if let Ok(h) = Hash32::parse(t) {
                if !out.contains(&h) {
                    out.push(h);
                }
            }
        }
        out
    }

    /// The order with the warnings of its tokens, each code once.
    ///
    /// `warnings_of` gives the warnings of the covenant id of a token.
    pub fn with_warnings(mut self, warnings_of: impl Fn(&Hash32) -> Vec<&'static str>) -> Self {
        for t in self.token_ids() {
            for w in warnings_of(&t) {
                if !self.warnings.contains(&w) {
                    self.warnings.push(w);
                }
            }
        }
        self
    }
}

/// One custody a pair order holds (`AnyState::custodies`).
#[derive(Debug, Clone, Serialize)]
pub struct PairCustodyView {
    /// The custody's token (A or B).
    pub token: String,
    /// `base` (A) or `quote` (B).
    pub role: &'static str,
    /// The exact amount the current state requires (base units of that token).
    pub expected_amount: String,
    /// The live custody UTXO of that token (`role = custody`), when there is exactly one.
    ///
    /// It is set on single-order lookups and on the live orders of a `maker=` list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utxo: Option<TokenUtxoView>,
    /// Exactly one live custody UTXO of that token holds the expected amount (set with `utxo`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
}

/// A pair order's pair, side, price and custodies.
///
/// Token base units and prices are decimal strings.
#[derive(Debug, Clone, Serialize)]
pub struct PairView {
    /// The base token A (the order's `token`) and the quote token B.
    pub base: String,
    pub quote: String,
    pub base_family: Option<&'static str>,
    pub quote_family: Option<&'static str>,
    pub base_template_hash: String,
    pub quote_template_hash: String,
    /// Base units per whole A (the price's denominator) and per whole B.
    pub base_scale: i64,
    pub quote_scale: i64,
    /// `ask` (sells A for B; a sell-first entry) or `bid` (buys A with B; a buy-first entry).
    pub side: &'static str,
    /// The limit in B base units per whole A.
    ///
    /// For `KobPair` it is its price, the start of a decay. For `KobIfdPair` it is the limit of the
    /// entry. For `KobCondPair` it is its take-profit / limit leg, `null` without one.
    pub price: Option<String>,
    /// `price` as a reduced fraction per A base unit (`price / base_scale`).
    pub price_num: Option<String>,
    pub price_den: Option<String>,
    /// The stop price.
    ///
    /// For `KobCondPair` it is the stop (B per whole A, `null` without a stop leg). For
    /// `KobIfdPair` it is the entry stop (`null` for a limit entry).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_price: Option<String>,
    /// The quote now (an auction's current price, else `price`), B per whole A.
    pub quote_now: Option<String>,
    /// Base units of A still to trade, from the current state. `null` once closed.
    pub amount_left: Option<String>,
    /// The custodies the current state holds, in record order.
    ///
    /// A sell-first entry holds A, then its B prefund.
    pub custodies: Vec<PairCustodyView>,
    /// `KobIfdPair` sell-first: the B prefund per whole A.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefund: Option<String>,
    /// KAS on each token delivery.
    pub delivery_carrier: String,
}

fn family_name(code: i64) -> Option<&'static str> {
    kob_protocol::state::family_of_code(code).map(|f| if f == kob_protocol::family::Family::Kron { "kron" } else { "kcc20" })
}

/// The pair view of a pair order state.
///
/// `current` says that the tip state is known, so its custodies and amount are current.
pub fn pair_view(s: &AnyState, current: bool, quote_now: Option<String>) -> Option<PairView> {
    let t = s.pair_tokens()?;
    let (side, price, stop, prefund, carrier) = match s {
        AnyState::KobPair(p) => (p.is_ask(), Some(p.price), None, None, p.delivery_carrier),
        AnyState::KobCondPair(c) => (
            c.is_ask(),
            (c.tp_price > 0).then_some(c.tp_price),
            Some((c.stop_price > 0).then_some(c.stop_price)),
            None,
            c.delivery_carrier,
        ),
        AnyState::KobIfdPair(e) => (
            !e.is_buy_first(),
            Some(e.price),
            Some((e.entry_stop > 0).then_some(e.entry_stop)),
            (!e.is_buy_first()).then_some(e.prefund),
            e.delivery_carrier,
        ),
        _ => return None,
    };
    let frac = price.and_then(|p| reduce(p as i128, t.a.scale as i128));
    let custodies = if current {
        s.custodies()
            .into_iter()
            .map(|(tok, amount)| PairCustodyView {
                token: hex::encode(&tok),
                role: if tok == t.a.cov_id { "base" } else { "quote" },
                expected_amount: amount.to_string(),
                utxo: None,
                ok: None,
            })
            .collect()
    } else {
        vec![]
    };
    Some(PairView {
        base: hex::encode(&t.a.cov_id),
        quote: hex::encode(&t.b.cov_id),
        base_family: family_name(t.a.family),
        quote_family: family_name(t.b.family),
        base_template_hash: hex::encode(&t.a.tpl_hash),
        quote_template_hash: hex::encode(&t.b.tpl_hash),
        base_scale: t.a.scale,
        quote_scale: t.b.scale,
        side: if side { "ask" } else { "bid" },
        price: price.map(|p| p.to_string()),
        price_num: frac.map(|f| f.0.to_string()),
        price_den: frac.map(|f| f.1.to_string()),
        stop_price: stop.flatten().map(|v| v.to_string()),
        quote_now: quote_now.or_else(|| price.map(|p| p.to_string())),
        amount_left: if current { s.amount_left().map(|a| a.to_string()) } else { None },
        custodies,
        prefund: prefund.map(|p| p.to_string()),
        delivery_carrier: carrier.to_string(),
    })
}

fn gcd_u128(a: u128, b: u128) -> u128 {
    if b == 0 {
        a
    } else {
        gcd_u128(b, a % b)
    }
}

/// `(num / g, den / g)` of two positive values, or `None` when either is not positive.
pub fn reduce(num: i128, den: i128) -> Option<(u128, u128)> {
    if num <= 0 || den <= 0 {
        return None;
    }
    let (n, d) = (num as u128, den as u128);
    let g = gcd_u128(n, d).max(1);
    Some((n / g, d / g))
}

const ORDER_SELECT: &str = concat!(
    "SELECT o.covenant_id, o.contract, o_tm.h, o.family, o.side, o_mk.h, o_tk.h, \
    o_tp.h, o.scale, o.min_fill, o.price, o.tip, o.tif, o.expiry_daa, o.active_from, o.in_book, o.budget_rate, \
    o.reserve, o.initial_amount, o.genesis_txid, o.genesis_out, o.genesis_block, o.genesis_daa, o.parent, o.listed, \
    o.unlisted_reason, o.origin, s.status, s.filled_amount, s.remaining_amount, s.cur_txid, s.cur_idx, s.cur_value, \
    s.state_known, s.last_block, s.last_daa, o_ex.h, o.deadline, s.amount_exact, ",
    sql_ustate!("u", "o"),
    ", u.created_daa, fl.reason, ",
    sql_genesis!("o"),
    " \
    FROM orders o LEFT JOIN order_state s ON s.order_id = o.id \
    LEFT JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx \
    LEFT JOIN order_flags fl ON fl.covenant_id = o.covenant_id AND fl.txid = s.cur_txid AND fl.idx = s.cur_idx",
    sql_order_ids!("o"),
    sql_order_ids_more!("o")
);

fn order_from_row(r: &Row<'_>, ctx: &ReadCtx) -> rusqlite::Result<OrderView> {
    let genesis_daa: i64 = r.get(22)?;
    let status: Option<String> = r.get(27)?;
    let status = status.unwrap_or_else(|| "unknown".to_string());
    let contract: String = r.get(1)?;
    let remaining: Option<i64> = r.get(29)?;
    let amount_exact: i64 = r.get::<_, Option<i64>>(38)?.unwrap_or(0);
    let last_daa: Option<i64> = r.get(35)?;
    let last_daa = last_daa.unwrap_or(genesis_daa);
    let expiry: Option<i64> = r.get(13)?;
    let active = status == "open" || status == "partial";
    let cur_txid: Option<Vec<u8>> = r.get(30)?;
    let cur_idx: Option<i64> = r.get(31)?;
    let cur_value: Option<i64> = r.get(32)?;
    let current = match (cur_txid, cur_idx) {
        (Some(t), Some(i)) => Some(OutpointView { txid: hx(t), index: i, value: sompi(cur_value) }),
        _ => None,
    };
    let deadline: Option<i64> = r.get(37)?;
    let state = tip_state(&contract, r.get(39)?);
    let current_daa: Option<i64> = r.get(40)?;
    let frozen_reason: Option<String> = r.get(41)?;
    let tif: Option<i64> = r.get(12)?;
    // Pair orders: the pair, the side and the price come from the state. That is the current one,
    // else the genesis state of a closed order, whose custodies and amount are then not shown.
    let genesis: Option<Vec<u8>> = r.get(42).ok().flatten();
    let placed = if state.is_none() { tip_state(&contract, genesis) } else { None };
    let pair_state = TemplateId::from_name(&contract)
        .filter(|t| t.is_pair())
        .and_then(|_| state.clone().map(|s| (s, true)).or_else(|| Some((placed.clone()?, false))));
    let (mut refund_due, mut kill) = (None, None);
    let (mut auction, mut quote, mut repeat) = (None, None, None);
    if let (Some(s), Some(d)) = (&state, current_daa) {
        refund_due = crate::indexer::processor::guarded(|| s.refund_due(d)).flatten();
        if matches!(tif, Some(1) | Some(2)) {
            kill = refund_due;
        }
        // Every part of the view a hostile state could make panic is guarded: an order view answers, never 500.
        auction = crate::indexer::processor::guarded(|| auction_of(s, d, ctx.node_daa)).flatten();
        quote = auction.as_ref().map(|a| a.current_price.clone());
        repeat = crate::indexer::processor::guarded(|| repeat_of(s)).flatten();
    }
    // A pair order has no KAS quote. Its quote now (B per whole A) is `pair.quote_now`.
    let pair = pair_state.and_then(|(s, cur)| crate::indexer::processor::guarded(|| pair_view(&s, cur, quote.take())).flatten());
    // The delivery terms: the current state's, else the placement's. `bought` is the current one.
    let block = state
        .as_ref()
        .or(placed.as_ref())
        .and_then(|s| crate::indexer::processor::guarded(|| crate::indexer::delivery::block_of(s)).flatten());
    let bought =
        state.as_ref().and_then(|s| crate::indexer::processor::guarded(|| s.delivery()).flatten()).map(|d| d.bought.to_string());
    let curve = state.as_ref().and_then(|s| crate::indexer::processor::guarded(|| curve_view(s)).flatten());
    // a curve's price is its current level's
    let price = match &curve {
        Some(c) => c.price_now.clone(),
        None => sompi(r.get(10)?),
    };
    if quote.is_none() && pair.is_none() {
        quote = price.clone();
    }
    let expiry = expiry.filter(|_| contract != TemplateId::KobCurveAsk.name());
    Ok(OrderView {
        cancel_only: None,
        covenant_id: hx(r.get(0)?),
        contract,
        template_hash: hx(r.get(2)?),
        family: r.get(3)?,
        side: r.get(4)?,
        maker: hxo(r.get(5)?),
        token: hxo(r.get(6)?),
        token_template_hash: hxo(r.get(7)?),
        extension_commitment: hxo(r.get(36)?),
        scale: r.get(8)?,
        min_fill: sompi(r.get(9)?),
        price,
        tip: sompi(r.get(11)?),
        tif,
        expiry_daa: expiry,
        active_from: r.get(14)?,
        in_book: r.get::<_, i64>(15)? != 0,
        budget_rate: sompi(r.get(16)?),
        reserve: sompi(r.get(17)?),
        initial_amount: sompi(r.get(18)?),
        genesis: GenesisView {
            txid: hxo(r.get(19)?),
            out: r.get(20)?,
            block_seq: r.get(21)?,
            daa: genesis_daa,
            confirmations: ctx.confirmations(genesis_daa),
            settled: ctx.settled(genesis_daa),
        },
        parent: hxo(r.get(23)?),
        listed: r.get::<_, i64>(24)? != 0,
        unlisted_reason: r.get(25)?,
        origin: r.get(26)?,
        expired: active && expiry.is_some_and(|e| ctx.node_daa.is_some_and(|n| n as i64 >= e)),
        possibly_frozen: frozen_reason.is_some() && active,
        possibly_frozen_basis: (frozen_reason.is_some() && active).then_some("operator-engine-pre-simulation"),
        frozen_reason: frozen_reason.filter(|_| active),
        status,
        filled_amount: r.get::<_, Option<i64>>(28)?.unwrap_or(0).to_string(),
        amount_left: sompi(remaining),
        amount_estimated: amount_exact == 0 || remaining.is_none(),
        current,
        state_known: r.get::<_, Option<i64>>(33)?.unwrap_or(0) != 0,
        state: state.as_ref().and_then(|s| crate::indexer::processor::guarded(|| serde_json::to_value(s).ok()).flatten()),
        placed_state: placed.as_ref().and_then(|s| crate::indexer::processor::guarded(|| serde_json::to_value(s).ok()).flatten()),
        lane_end: None,
        current_daa,
        deadline_passed: active && deadline_passed(deadline, ctx),
        deadline,
        refund_due_daa: refund_due,
        kill_daa: kill,
        auction,
        quote,
        repeat,
        custody: None,
        delivery: block.and_then(|d| crate::indexer::delivery::mode_name(d.mode)),
        delivery_mode: block.map(|d| d.mode),
        bought,
        topup_tip: block.map(|d| d.topup_tip.to_string()),
        recv_threshold: block.map(|d| d.recv_threshold.to_string()),
        bought_custody: None,
        strays: None,
        strays_total: None,
        last_block: r.get::<_, Option<i64>>(34)?.unwrap_or(0),
        confirmations: ctx.confirmations(last_daa),
        settled: ctx.settled(last_daa),
        last_daa,
        children: None,
        children_total: None,
        pair,
        curve,
        warnings: vec![],
    })
}

/// A `KobCurveAsk`'s levels (`docs/design/curve-ask-spec.md`).
#[derive(Debug, Clone, Serialize)]
pub struct CurveView {
    /// The current level: `(total - amountLeft) / levelSize`.
    pub level: i64,
    /// Levels of the table.
    pub levels: i64,
    /// Base units per level.
    pub level_size: String,
    /// Base units the curve sells in all.
    pub total: String,
    /// The current level's price, sompi per whole token (null when sold out).
    pub price_now: Option<String>,
    /// Most base units one fill takes from here: the rest of 8 levels.
    pub max_fill: String,
    /// Created in its token's genesis and not yet filled or amended: `tokenCovId` is zero in the
    /// state, and `token` is its custody's.
    pub unbound: bool,
    /// The remaining levels, the current first: at most [`CURVE_VIEW_LEVELS`] (the state has them
    /// all).
    pub remaining: Vec<CurveLevelView>,
}

/// One remaining level of a curve.
#[derive(Debug, Clone, Serialize)]
pub struct CurveLevelView {
    pub level: i64,
    /// Sompi per whole token.
    pub price: String,
    /// Base units left in the level.
    pub amount: String,
}

/// The most remaining levels a [`CurveView`] lists, so an order list of 1,000-level curves stays light.
pub const CURVE_VIEW_LEVELS: usize = 50;

/// The [`CurveView`] of a curve state.
pub fn curve_view(s: &AnyState) -> Option<CurveView> {
    let AnyState::KobCurveAsk(c) = s else { return None };
    Some(CurveView {
        level: c.level(),
        levels: c.levels() as i64,
        level_size: c.level_size.to_string(),
        total: c.total.to_string(),
        price_now: c.price_now().map(|p| p.to_string()),
        max_fill: c.max_fill().to_string(),
        unbound: c.is_unbound(),
        remaining: crate::model::curve_levels(c)
            .into_iter()
            .take(CURVE_VIEW_LEVELS)
            .map(|(l, p, a)| CurveLevelView { level: l as i64, price: p.to_string(), amount: a.to_string() })
            .collect(),
    })
}

/// Repeat IFD / IFO position data of a tip state.
///
/// It is an entry (`rptAmount > 0`) or a booked exit.
#[derive(Debug, Clone, Serialize)]
pub struct RepeatView {
    /// `entry` or `exit`.
    pub role: &'static str,
    /// Entry: `rptAmount`. 0 means not repeating, else 1 plus the base units it may still re-arm.
    pub rpt_amount: Option<String>,
    /// Entry: base units it may still re-arm (`rptAmount - 1`, never below 0).
    pub rearm_amount: Option<String>,
    /// Exit: the entry it re-arms.
    pub parent: Option<String>,
    /// Exit: from this DAA score a take-profit may skip the entry's merge.
    pub rpt_until: Option<String>,
    /// Exit: sompi per whole token returned to the entry, rounded up per merge.
    ///
    /// For a buy-first entry it is its budget rate `price + tip`. For a sell-first entry it is its
    /// proceeds rate `price - tip`.
    pub rpt_price: Option<String>,
}

fn repeat_of(s: &AnyState) -> Option<RepeatView> {
    let entry = |rpt: i64| RepeatView {
        role: "entry",
        rpt_amount: Some(rpt.to_string()),
        rearm_amount: Some(rpt.saturating_sub(1).max(0).to_string()),
        parent: None,
        rpt_until: None,
        rpt_price: None,
    };
    let exit = |parent: &[u8; 32], until: i64, price: i64| RepeatView {
        role: "exit",
        rpt_amount: None,
        rearm_amount: None,
        parent: Some(hex::encode(parent)),
        rpt_until: Some(until.to_string()),
        rpt_price: Some(price.to_string()),
    };
    match s {
        AnyState::KobIfdBid(b) | AnyState::KobIfdBidKron(b) if b.rpt_amount > 0 => Some(entry(b.rpt_amount)),
        AnyState::KobIfdAsk(a) | AnyState::KobIfdAskKron(a) if a.rpt_amount > 0 => Some(entry(a.rpt_amount)),
        AnyState::KobCondAsk(c) | AnyState::KobCondAskKron(c) if c.parent != [0; 32] => {
            Some(exit(&c.parent, c.rpt_until, c.rpt_price))
        }
        AnyState::KobCondBid(c) | AnyState::KobCondBidKron(c) if c.parent != [0; 32] => {
            Some(exit(&c.parent, c.rpt_until, c.rpt_price))
        }
        _ => None,
    }
}

/// A token UTXO owned by an order covenant id.
#[derive(Debug, Clone, Serialize)]
pub struct TokenUtxoView {
    pub txid: String,
    pub index: i64,
    pub token: String,
    pub owner: String,
    /// Token base units.
    pub amount: String,
    /// KAS carrier.
    pub value: String,
    /// `custody`, `bought` (a mode-1 order's bought-custody) or `stray`.
    pub role: String,
    pub created_daa: i64,
    pub spent: bool,
    pub spent_txid: Option<String>,
    pub confirmations: Option<i64>,
    pub settled: bool,
    /// The token state the indexer proved against the output's script public key, as JSON.
    ///
    /// It has the shape the builders of kob-wasm take, which is what a client needs to spend the
    /// UTXO in a cancel, cancel-replace or refund. Absent when the indexer holds no proven state
    /// (a token it does not track). A client then rebuilds a custody state from the owner, the
    /// amount and the extension commitment of the order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
    /// The token program `state` was proven under (`KCC20Ref_8x8`, `KronToken2433`, ...).
    ///
    /// A client needs it to move a FOREIGN stray. The program of the order's own token is in the
    /// state of the order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// `true` for a FOREIGN stray: a token other than the order's own.
    ///
    /// For a pair order, it is a token that is neither of its two (`matcher.md` 1.2). The program
    /// of the token authorises it with any spend of the order, so whoever builds that spend can
    /// move it. The maker's cancel or sweep does, and so do keepers that return foreign strays to
    /// the maker with a refund.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub foreign: bool,
}

/// The columns [`token_utxo_from_row`] reads.
///
/// `t` is `token_utxos` and `h` is the proven `token_holdings` row of the output.
const TOKEN_UTXO_COLUMNS: &str = concat!(
    "t.txid, t.idx, tk.h, fo.covenant_id, t.amount, t.value, t.role, t.created_daa, t.spent_block, t.spent_txid, ",
    program_name!("h.program_id"),
    ", kob_hstate(h.state, h.family, hw.h, h.owner_kind, h.amount), \
     (fo.token_id IS NOT NULL AND t.token_id != fo.token_id AND (fo.quote_id IS NULL OR t.token_id != fo.quote_id))"
);
/// The FROM of the token UTXO columns.
///
/// `fo` is the owning order, which always exists because the UTXO was stored under its row. `tk`
/// is the token.
const TOKEN_UTXO_FROM: &str = concat!(
    "FROM token_utxos t JOIN ids tk ON tk.id = t.token_id JOIN orders fo ON fo.id = t.order_id \
     LEFT JOIN token_holdings h ON h.tx_id = ",
    tx_of!("t.txid"),
    " AND h.idx = t.idx LEFT JOIN ids hw ON hw.id = h.owner_id"
);

/// A proven token state span as JSON, decoded with the program the indexer proved it for.
fn proven_state_json(program: Option<String>, state: Option<Vec<u8>>) -> Option<Value> {
    let tpl = TemplateId::from_name(&program?).filter(|t| t.is_token()).map(kob_protocol::artifacts::token_template)?;
    let decoded = kob_protocol::state::TokenState::decode_with(tpl, &state?).ok()?;
    serde_json::to_value(&decoded).ok()
}

fn token_utxo_from_row(r: &Row<'_>, ctx: &ReadCtx) -> rusqlite::Result<TokenUtxoView> {
    let daa: i64 = r.get(7)?;
    let spent_block: Option<i64> = r.get(8)?;
    Ok(TokenUtxoView {
        txid: hx(r.get(0)?),
        index: r.get(1)?,
        token: hx(r.get(2)?),
        owner: hx(r.get(3)?),
        amount: r.get::<_, i64>(4)?.to_string(),
        value: r.get::<_, i64>(5)?.to_string(),
        role: r.get(6)?,
        created_daa: daa,
        spent: spent_block.is_some(),
        spent_txid: hxo(r.get(9)?),
        confirmations: ctx.confirmations(daa),
        settled: ctx.settled(daa),
        state: proven_state_json(r.get(10)?, r.get(11)?),
        program: r.get::<_, Option<String>>(10)?.filter(|p| TemplateId::from_name(p).is_some_and(|t| t.is_token())),
        foreign: r.get::<_, Option<bool>>(12)?.unwrap_or(false),
    })
}

/// The exact-custody check of an ask-side order (`docs/spec/matcher.md` 1.2).
#[derive(Debug, Clone, Serialize)]
pub struct CustodyView {
    /// `amountLeft` of the current state (base units), when known.
    pub expected_amount: Option<String>,
    /// The live custody UTXO (`role = custody`), when there is exactly one.
    pub utxo: Option<TokenUtxoView>,
    /// Exactly one live custody UTXO holds the expected amount (or the order needs none).
    pub ok: bool,
}

fn live_token_utxos(conn: &Connection, ctx: &ReadCtx, owner: &Hash32, role: &str, limit: usize) -> DbResult<Vec<TokenUtxoView>> {
    // The role is written into the statement, so that the partial index of the live strays
    // (`token_utxos_strays_live`, finding R3C2-1) is used: a bound role could be any role. The roles are
    // this crate's constants.
    debug_assert!(role.bytes().all(|b| b.is_ascii_lowercase()), "{role}");
    let sql = format!(
        "SELECT {TOKEN_UTXO_COLUMNS} {TOKEN_UTXO_FROM} WHERE t.order_id = (SELECT id FROM orders WHERE covenant_id = ?1) AND t.role = '{role}' AND t.spent_block IS NULL \
         ORDER BY t.created_block, t.txid, t.idx LIMIT ?2"
    );
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map(rusqlite::params![owner.0.to_vec(), limit as i64], |r| token_utxo_from_row(r, ctx))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Most strays an order view carries.
///
/// Anyone can send token dust to an order id (about 0.08 KAS each), and the view is read on the
/// light lane. An unbounded list would make an answer of megabytes per request for 20,000
/// strays. One cancel transaction cannot take anywhere near this many (the CLI reports what it
/// leaves). `strays_total` says how many more there are, and `GET /v1/strays?maker=` pages all of
/// a maker's.
pub const MAX_VIEW_STRAYS: usize = 100;

/// The most `children_total` and `strays_total` of an order view count: past it they say this
/// number, "this many or more". Both are on the light lane, and anyone can make thousands of
/// either (finding R3C2-1).
pub const VIEW_COUNT_MAX: i64 = 10_000;

/// One order by covenant id, with its exit orders, custody and strays.
///
/// The exit orders are given as the covenant ids of any orders it created.
///
/// An order under a template this build neither pins nor keeps in its cancel-only table is not
/// found (`None`, a 404), as `/v1/orders` never lists it (`docs/spec/template-retirement.md`).
/// Its view would carry a state decoded with today's template and a current UTXO whose script
/// nothing this build plans hashes to. A client building its cancel from that view would fail on
/// chain. Instead, the web wallet resolves the order from its own placement record and marks it
/// `old-template`, ended with the release it was placed with.
///
/// An order under a retired template of the cancel-only table (`kob_protocol::retired`) is
/// served, marked `cancel_only`, and its `template_hash` is the retired one. Its maker's cancel
/// spends the `cancel(sig)` of that template, the only thing this build builds for it. No list
/// includes it.
pub fn order(conn: &Connection, ctx: &ReadCtx, covenant_id: &Hash32) -> DbResult<Option<OrderView>> {
    let pinned = pinned_template();
    let sql = format!("{ORDER_SELECT} WHERE o.covenant_id = ?1 AND {}", pinned_or_cancel_only_template());
    let v = conn.query_row(&sql, [covenant_id.0.to_vec()], |r| order_from_row(r, ctx)).optional()?;
    let Some(mut v) = v else { return Ok(None) };
    if kob_protocol::json::hex32(&v.template_hash).ok().and_then(|h| kob_protocol::retired::retired_by_hash(&h)).is_some() {
        v.cancel_only = Some(true);
    }
    // The newest children, oldest first. A repeating entry books an exit per fill, so the list is
    // bounded like the strays.
    let mut st = conn.prepare(&format!(
        "SELECT o.covenant_id FROM orders o WHERE o.parent = ?1 AND {pinned} ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT ?2"
    ))?;
    let mut kids = st
        .query_map(rusqlite::params![covenant_id.0.to_vec(), MAX_VIEW_CHILDREN as i64 + 1], |r| Ok(hx(r.get(0)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if kids.len() > MAX_VIEW_CHILDREN {
        kids.truncate(MAX_VIEW_CHILDREN);
        v.children_total = Some(conn.query_row(
            // The index alone, no row lookup (finding R4C2-1): every child this build books is of a pinned template, and the
            // count is "this many or more" anyway.
            &format!("SELECT COUNT(*) FROM (SELECT 1 FROM orders o INDEXED BY orders_parent_page WHERE o.parent = ?1 LIMIT {VIEW_COUNT_MAX})"),
            [covenant_id.0.to_vec()],
            |r| r.get(0),
        )?);
    }
    kids.reverse();
    v.children = Some(kids);
    attach_holdings(conn, ctx, covenant_id, &mut v)?;
    attach_lane_end(conn, covenant_id, &mut v)?;
    Ok(Some(v))
}

/// [`OrderView::lane_end`] of a closed order: its closing event, when a user-lane transaction closed it (R9-K). One
/// indexed read of its last closing event.
fn attach_lane_end(conn: &Connection, covenant_id: &Hash32, v: &mut OrderView) -> DbResult<()> {
    if v.status != "closed" {
        return Ok(());
    }
    let row: Option<(Option<String>, Vec<u8>)> = conn
        .prepare_cached(
            "SELECT kob_dtext(e.detail), e.txid FROM order_events e WHERE e.order_id = (SELECT id FROM orders WHERE covenant_id = ?1) \
             AND e.closes = 1 ORDER BY e.id DESC LIMIT 1",
        )?
        .query_row([covenant_id.0.to_vec()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((Some(text), txid)) = row else { return Ok(()) };
    let Ok(Value::Object(mut d)) = serde_json::from_str::<Value>(&text) else { return Ok(()) };
    if d.get("reason").and_then(Value::as_str) != Some(crate::indexer::processor::LANE_END_REASON) {
        return Ok(());
    }
    d.insert("txid".into(), Value::String(hex::encode(&txid)));
    v.lane_end = Some(Value::Object(d));
    Ok(())
}

/// Most child orders (if-done exits) an order view carries: the newest. `children_total` says how
/// many there are when there are more.
pub const MAX_VIEW_CHILDREN: usize = 100;

/// Whether [`order`] finds the order: the same template rule, without building the view.
pub fn order_exists(conn: &Connection, covenant_id: &Hash32) -> DbResult<bool> {
    let sql = format!("SELECT 1 FROM orders o WHERE o.covenant_id = ?1 AND {}", pinned_or_cancel_only_template());
    Ok(conn.prepare_cached(&sql)?.exists([covenant_id.0.to_vec()])?)
}

/// The exact custody of an order (ask kinds) and its live strays, as the single-order view has it.
fn attach_holdings(conn: &Connection, ctx: &ReadCtx, covenant_id: &Hash32, v: &mut OrderView) -> DbResult<()> {
    if let Some(p) = v.pair.as_mut() {
        // A pair order: each custody of its current state (one per token), checked against the
        // live custody rows of that token.
        let live = live_token_utxos(conn, ctx, covenant_id, "custody", 2)?;
        let mut all_ok = live.len() == p.custodies.len();
        for c in p.custodies.iter_mut() {
            let mut mine: Vec<TokenUtxoView> = live.iter().filter(|u| u.token == c.token).cloned().collect();
            let ok = mine.len() == 1 && mine[0].amount == c.expected_amount;
            all_ok &= ok;
            c.ok = Some(ok);
            c.utxo = if mine.len() == 1 { mine.pop() } else { None };
        }
        if v.state.is_some() {
            let first = p.custodies.first();
            v.custody = Some(CustodyView {
                expected_amount: first.map(|c| c.expected_amount.clone()),
                utxo: first.and_then(|c| c.utxo.clone()),
                ok: all_ok,
            });
        }
    } else if v.side == 1 {
        let expected = v
            .state
            .as_ref()
            .and_then(|s| serde_json::from_value::<AnyState>(s.clone()).ok())
            .and_then(|s| crate::indexer::processor::guarded(|| s.custody_amount()).flatten());
        let mut live = live_token_utxos(conn, ctx, covenant_id, "custody", 2)?;
        let ok = match expected {
            Some(0) => live.is_empty(),
            Some(e) => live.len() == 1 && live[0].amount == e.to_string(),
            None => false,
        };
        v.custody = Some(CustodyView {
            expected_amount: expected.map(|e| e.to_string()),
            utxo: if live.len() == 1 { live.pop() } else { None },
            ok,
        });
    }
    // A mode-1 order's bought-custody (`role = bought`), checked against its current `bought`.
    if let (Some(1), Some(bought)) = (v.delivery_mode, v.bought.clone()) {
        let mut live = live_token_utxos(conn, ctx, covenant_id, crate::indexer::delivery::ROLE_BOUGHT, 2)?;
        let ok = if bought == "0" { live.is_empty() } else { live.len() == 1 && live[0].amount == bought };
        let utxo = if live.len() == 1 { live.pop() } else { None };
        let view = CustodyView { expected_amount: Some(bought.clone()), utxo, ok };
        if v.pair.is_none() && v.side == 2 && bought != "0" {
            v.custody = Some(view.clone());
        }
        v.bought_custody = Some(view);
    }
    let strays = live_token_utxos(conn, ctx, covenant_id, "stray", MAX_VIEW_STRAYS + 1)?;
    if strays.len() > MAX_VIEW_STRAYS {
        v.strays_total = Some(conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM (SELECT 1 FROM token_utxos WHERE order_id = {} AND role = 'stray' AND spent_block IS NULL LIMIT {VIEW_COUNT_MAX})",
                order_of!("?1")
            ),
            [covenant_id.0.to_vec()],
            |r| r.get(0),
        )?);
    }
    v.strays = Some(strays.into_iter().take(MAX_VIEW_STRAYS).collect());
    Ok(())
}

/// A live stray with the order it is stuck on.
#[derive(Debug, Clone, Serialize)]
pub struct StrayView {
    #[serde(flatten)]
    pub utxo: TokenUtxoView,
    pub order_status: Option<String>,
    pub maker: Option<String>,
    /// The order has terminated: the maker's cancel can no longer sweep this stray.
    pub lost: bool,
}

/// Most live strays `GET /v1/strays?maker=` reads, newest first, to find the maker's ([`strays`]).
pub const STRAYS_SCAN_MAX: usize = 10_000;

/// Stray token UTXOs (sent to an order id outside the protocol), newest first.
///
/// They are read in the order of `token_utxos_strays_new`, the live strays only. With a maker,
/// only the newest [`STRAYS_SCAN_MAX`] live strays of all makers are searched: the maker is a
/// filter on each, and anyone can send strays (finding R3C2-1, item 7).
pub fn strays(conn: &Connection, ctx: &ReadCtx, maker: Option<&[u8]>, limit: usize) -> DbResult<Vec<StrayView>> {
    let floor: Option<i64> = match maker {
        Some(_) => conn
            .query_row(
                &format!(
                    "SELECT created_block FROM token_utxos INDEXED BY token_utxos_strays_new WHERE role = 'stray' AND spent_block IS NULL \
                     ORDER BY created_block DESC LIMIT 1 OFFSET {}",
                    STRAYS_SCAN_MAX - 1
                ),
                [],
                |r| r.get(0),
            )
            .optional()?,
        None => None,
    };
    // In the index's order, so that a page stops at its end (the planner would sort otherwise).
    let from = TOKEN_UTXO_FROM.replacen("FROM token_utxos t", "FROM token_utxos t INDEXED BY token_utxos_strays_new", 1);
    let sql = format!(
        "SELECT {TOKEN_UTXO_COLUMNS}, s.status, fo_mk.h \
         {from} LEFT JOIN order_state s ON s.order_id = t.order_id LEFT JOIN ids fo_mk ON fo_mk.id = fo.maker_id \
         WHERE t.role = 'stray' AND t.spent_block IS NULL AND (?1 IS NULL OR fo.maker_id = (SELECT id FROM ids WHERE h = ?1)) \
         AND t.created_block >= ?3 ORDER BY t.created_block DESC, t.txid, t.idx LIMIT ?2"
    );
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map(rusqlite::params![maker, limit as i64, floor.unwrap_or(i64::MIN)], |r| {
        let status: Option<String> = r.get(13)?;
        let lost = !matches!(status.as_deref(), Some("open") | Some("partial"));
        Ok(StrayView { utxo: token_utxo_from_row(r, ctx)?, order_status: status, maker: hxo(r.get(14)?), lost })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Token registry events (first sightings of a token identity), oldest first.
#[derive(Debug, Clone, Serialize)]
pub struct TokenEventView {
    pub token: String,
    pub template_hash: Option<String>,
    pub extension_commitment: Option<String>,
    pub kind: String,
    pub txid: String,
    pub daa: i64,
}

/// The token registry events, oldest first, of one token or of all, at most `limit`.
pub fn token_events(conn: &Connection, token: Option<&Hash32>, limit: usize) -> DbResult<Vec<TokenEventView>> {
    // One statement per case: `?1 IS NULL OR token_cov_id = ?1` would read every event in id order
    // for one token's (R4C2 route table). With a token, `token_events_token` holds its events in id
    // order.
    let mut st = conn.prepare(if token.is_some() {
        "SELECT token_cov_id, tpl_hash, ext_commit, kind, txid, daa FROM token_events INDEXED BY token_events_token \
         WHERE token_cov_id = ?1 ORDER BY id ASC LIMIT ?2"
    } else {
        "SELECT token_cov_id, tpl_hash, ext_commit, kind, txid, daa FROM token_events WHERE ?1 IS NULL ORDER BY id ASC LIMIT ?2"
    })?;
    let rows = st.query_map(rusqlite::params![token.map(|t| t.0.to_vec()), limit as i64], |r| {
        Ok(TokenEventView {
            token: hx(r.get(0)?),
            template_hash: hxo(r.get(1)?),
            extension_commitment: hxo(r.get(2)?),
            kind: r.get(3)?,
            txid: hx(r.get(4)?),
            daa: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The filters of the orders list.
#[derive(Debug, Clone, Default)]
pub struct OrderFilter {
    pub maker: Option<Vec<u8>>,
    pub token: Option<Hash32>,
    /// Status filter, one of [`ORDER_STATUSES`].
    ///
    /// `active` means open or partial.
    pub status: Option<String>,
}

/// The order statuses a filter may name.
pub const ORDER_STATUSES: [&str; 8] = ["open", "partial", "filled", "cancelled", "refunded", "killed", "closed", "active"];

/// Cursor of the orders list: `<genesis_block>:<covenant id hex>`.
pub fn parse_order_cursor(s: &str) -> Option<(i64, Vec<u8>)> {
    let (b, c) = s.split_once(':')?;
    Some((b.parse().ok()?, hex::decode(c).ok()?))
}

/// [`ORDER_SELECT`] driven from `order_state`, for a status filter whose orders are few.
///
/// The rows of the statuses are read through `order_state_status` and joined to their orders
/// (`CROSS JOIN` keeps that order), instead of every order of the token or maker being read for
/// the few of that status.
const ORDER_SELECT_BY_STATUS: &str = concat!(
    "SELECT o.covenant_id, o.contract, o_tm.h, o.family, o.side, o_mk.h, o_tk.h, \
    o_tp.h, o.scale, o.min_fill, o.price, o.tip, o.tif, o.expiry_daa, o.active_from, o.in_book, o.budget_rate, \
    o.reserve, o.initial_amount, o.genesis_txid, o.genesis_out, o.genesis_block, o.genesis_daa, o.parent, o.listed, \
    o.unlisted_reason, o.origin, s.status, s.filled_amount, s.remaining_amount, s.cur_txid, s.cur_idx, s.cur_value, \
    s.state_known, s.last_block, s.last_daa, o_ex.h, o.deadline, s.amount_exact, ",
    sql_ustate!("u", "o"),
    ", u.created_daa, fl.reason, ",
    sql_genesis!("o"),
    " \
    FROM order_state s CROSS JOIN orders o ON o.id = s.order_id \
    LEFT JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx \
    LEFT JOIN order_flags fl ON fl.covenant_id = o.covenant_id AND fl.txid = s.cur_txid AND fl.idx = s.cur_idx",
    sql_order_ids!("o"),
    sql_order_ids_more!("o")
);

/// The number of orders in `statuses`, from the row counters the write path keeps.
///
/// `None` without the counters.
fn status_count(conn: &Connection, statuses: &[&str]) -> DbResult<Option<i64>> {
    Ok(kept_counters(conn)?.map(|k| statuses.iter().map(|s| k.get(&format!("status:{s}")).copied().unwrap_or(0)).sum()))
}

/// Orders newest first, filtered, keyset-paginated on (genesis block, covenant id).
///
/// A page costs one index range read in `(genesis_block, covenant_id)` order that stops at the
/// end of the page. The index is `orders_token_genesis` and `orders_quote_genesis` merged for a
/// token, `orders_maker_genesis` for a maker, and `orders_genesis_page` otherwise. A status
/// filter whose orders are few (`active`, `open`, `partial`: the live set) reads those orders
/// instead and sorts them. Both give the same rows in the same order.
/// The indexes a history-order read of a maker's orders of one token walks, as base and as quote (finding R8C2b-1): both
/// filters in one index, so the read and its probe walk only the rows of both. Empty without a maker or a token.
fn maker_token_indexes(f: &OrderFilter) -> (&'static str, &'static str) {
    if f.maker.is_some() && f.token.is_some() {
        (" INDEXED BY orders_maker_token_genesis", " INDEXED BY orders_maker_quote_genesis")
    } else {
        ("", "")
    }
}

pub fn orders(
    conn: &Connection,
    ctx: &ReadCtx,
    f: &OrderFilter,
    limit: usize,
    cursor: Option<(i64, Vec<u8>)>,
) -> DbResult<Page<OrderView>> {
    // Never an order under a template this build does not pin ([`pinned_template`]).
    let mut conds: Vec<String> = vec![pinned_template().to_string()];
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(m) = &f.maker {
        args.push(SqlValue::Blob(m.clone()));
        conds.push(format!("o.maker_id = (SELECT id FROM ids WHERE h = ?{})", args.len()));
    }
    let statuses: Option<Vec<&str>> = f.status.as_deref().map(|s| if s == "active" { vec!["open", "partial"] } else { vec![s] });
    // Read the status rows and sort them when that is the cheaper side: n rows of the statuses,
    // against about (limit x orders / n) rows of the history read in order before a page of them
    // is found. That is n^2 <= limit x orders.
    let by_status = match &statuses {
        None => false,
        Some(s) => {
            let n = status_count(conn, s)?;
            let total = kept_counters(conn)?.and_then(|k| k.get("orders").copied());
            match (n, total) {
                (Some(n), Some(total)) => (n as i128) * (n as i128) <= (limit as i128 + 1) * total.max(1) as i128,
                // No counters (a database a writer of this build has not opened): the live
                // statuses are the few ones.
                _ => s.iter().all(|s| *s == "open" || *s == "partial"),
            }
        }
    };
    if let Some(s) = &f.status {
        // Read in history order, the status is a filter on the rows (`+`). The planner, left to
        // choose, reads every order of the status through `order_state_status` and sorts them.
        // Measured: `docs/ops/indexer.md`, 5.5.
        let col = if by_status { "s.status" } else { "+s.status" };
        if s == "active" {
            conds.push(format!("{col} IN ('open','partial')"));
        } else {
            args.push(SqlValue::Text(s.clone()));
            conds.push(format!("{col} = ?{}", args.len()));
        }
    }
    // A status read in history order reads at most `ORDERS_SCAN_MAX` orders of the history from the cursor:
    // many recent orders of other statuses in front of an old common status would otherwise be read until a page of
    // it is found. A page the budget ends carries the cursor of the point it reached, as `holdings` does.
    let scan_end: Option<(i64, Vec<u8>)> = if f.status.is_some() && !by_status {
        // The probe walks the rows the read walks, by the same filters and index order (finding R7C2b-2): the maker, the token
        // (as base or as quote) and the cursor; every template, so retired ones count too.
        let mut bconds: Vec<String> = vec!["1".into()];
        let mut bargs: Vec<SqlValue> = vec![];
        if let Some(m) = &f.maker {
            bargs.push(SqlValue::Blob(m.clone()));
            bconds.push(format!("o.maker_id = (SELECT id FROM ids WHERE h = ?{})", bargs.len()));
        }
        if let Some((b, c)) = &cursor {
            bargs.push(SqlValue::Integer(*b));
            bargs.push(SqlValue::Blob(c.clone()));
            bconds.push(format!("(o.genesis_block, o.covenant_id) < (?{}, ?{})", bargs.len() - 1, bargs.len()));
        }
        let base = bconds.join(" AND ");
        let (by_t, by_q) = maker_token_indexes(f);
        let sql = match &f.token {
            Some(t) => {
                bargs.push(SqlValue::Blob(t.0.to_vec()));
                let n = bargs.len();
                format!(
                    "SELECT o.genesis_block, o.covenant_id FROM orders o{by_t} WHERE {base} AND o.token_id = (SELECT id FROM ids WHERE h = ?{n}) \
                     UNION ALL SELECT o.genesis_block, o.covenant_id FROM orders o{by_q} WHERE {base} AND o.quote_id IS NOT NULL \
                     AND o.quote_id = (SELECT id FROM ids WHERE h = ?{n}) AND o.token_id IS NOT (SELECT id FROM ids WHERE h = ?{n}) \
                     ORDER BY 1 DESC, 2 DESC LIMIT 1 OFFSET {ORDERS_SCAN_MAX}"
                )
            }
            None => format!(
                "SELECT o.genesis_block, o.covenant_id FROM orders o WHERE {base} ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT 1 OFFSET {ORDERS_SCAN_MAX}"
            ),
        };
        conn.prepare(&sql)?.query_row(params_from_iter(bargs.iter()), |r| Ok((r.get(0)?, r.get(1)?))).optional()?
    } else {
        None
    };
    if let Some((b, c)) = &scan_end {
        args.push(SqlValue::Integer(*b));
        args.push(SqlValue::Blob(c.clone()));
        conds.push(format!("(o.genesis_block, o.covenant_id) >= (?{}, ?{})", args.len() - 1, args.len()));
    }
    if let Some((b, c)) = cursor {
        args.push(SqlValue::Integer(b));
        args.push(SqlValue::Blob(c));
        conds.push(format!("(o.genesis_block, o.covenant_id) < (?{}, ?{})", args.len() - 1, args.len()));
    }
    let token = f.token.as_ref().map(|t| {
        args.push(SqlValue::Blob(t.0.to_vec()));
        args.len()
    });
    let where_ = |extra: &[String]| {
        let all: Vec<&String> = conds.iter().chain(extra).collect();
        if all.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", all.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" AND "))
        }
    };
    args.push(SqlValue::Integer(limit as i64 + 1));
    let lim = args.len();
    let sql = match token {
        // A pair order trades two tokens: it is listed under either (base A, quote B).
        Some(n) if by_status => format!(
            "{ORDER_SELECT_BY_STATUS}{} ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT ?{lim}",
            where_(&[format!(
                "(o.token_id = (SELECT id FROM ids WHERE h = ?{n}) OR o.quote_id = (SELECT id FROM ids WHERE h = ?{n}))"
            )])
        ),
        // One index-ordered read per column, merged. A pair order of A / A is read once, from the
        // first. With a maker too, each read walks the maker's orders of that token only (finding R8C2b-1).
        Some(n) => {
            let (by_t, by_q) = maker_token_indexes(f);
            let from = "FROM orders o LEFT JOIN";
            format!(
                "{}{} UNION ALL {}{} ORDER BY 22 DESC, 1 DESC LIMIT ?{lim}",
                ORDER_SELECT.replacen(from, &format!("FROM orders o{by_t} LEFT JOIN"), 1),
                where_(&[format!("o.token_id = (SELECT id FROM ids WHERE h = ?{n})")]),
                ORDER_SELECT.replacen(from, &format!("FROM orders o{by_q} LEFT JOIN"), 1),
                where_(&[
                    "o.quote_id IS NOT NULL".to_string(),
                    format!("o.quote_id = (SELECT id FROM ids WHERE h = ?{n})"),
                    format!("o.token_id IS NOT (SELECT id FROM ids WHERE h = ?{n})")
                ])
            )
        }
        None if by_status => {
            format!("{ORDER_SELECT_BY_STATUS}{} ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT ?{lim}", where_(&[]))
        }
        None => format!("{ORDER_SELECT}{} ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT ?{lim}", where_(&[])),
    };
    let mut st = conn.prepare(&sql)?;
    let mut items = st.query_map(params_from_iter(args.iter()), |r| order_from_row(r, ctx))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let next_cursor = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|o| format!("{}:{}", o.genesis.block_seq, o.covenant_id))
    } else {
        // The budget ended the page: the next one goes on below the last order read.
        scan_end.map(|(b, c)| format!("{b}:{}", hex::encode(&c)))
    };
    // A maker's own list (the wallet's My orders) carries the custody and strays of its LIVE
    // orders, as the single-order view does. A cancel sweeps them and the wallet shows them per
    // order. It costs one indexed lookup per live order of one maker.
    if f.maker.is_some() {
        for v in items.iter_mut().filter(|v| v.status == "open" || v.status == "partial") {
            if let Ok(id) = Hash32::parse(&v.covenant_id) {
                attach_holdings(conn, ctx, &id, v)?;
            }
        }
        // and the lane end of its closed ones, so that a maker sees which order ended on another lane (R9-K)
        for v in items.iter_mut().filter(|v| v.status == "closed") {
            if let Ok(id) = Hash32::parse(&v.covenant_id) {
                attach_lane_end(conn, &id, v)?;
            }
        }
    }
    Ok(Page { items, next_cursor })
}

/// `GET /v1/pairs/{base}/{quote}/orders?maker=`: one maker's live orders of the pair (base A, quote B), listed or not:
/// status `open` or `partial`, whatever the book makes of them (a self-trade check needs every order of the maker that a
/// new order of his could meet, and an unlisted one can still be taken directly). Newest first, keyset paged by
/// `<genesis block>:<covenant id>` as `GET /v1/orders`. One range of `orders_maker_pair_genesis` (maker, base, quote)
/// per page, at most [`ORDERS_SCAN_MAX`] of the maker's orders of the pair (ended ones included) a page: a short page then
/// carries the cursor of the point it reached. Other makers' orders of the pair are never read.
pub fn maker_pair_orders(
    conn: &Connection,
    ctx: &ReadCtx,
    base: &Hash32,
    quote: &Hash32,
    maker: &[u8],
    limit: usize,
    cursor: Option<(i64, Vec<u8>)>,
) -> DbResult<Page<OrderView>> {
    let range = "FROM orders o INDEXED BY orders_maker_pair_genesis WHERE o.maker_id = (SELECT id FROM ids WHERE h = ?1) \
                 AND o.token_id = (SELECT id FROM ids WHERE h = ?2) AND o.quote_id IS NOT NULL AND o.quote_id = (SELECT id FROM ids WHERE h = ?3)";
    let after = if cursor.is_some() { " AND (o.genesis_block, o.covenant_id) < (?4, ?5)" } else { "" };
    let (b, c) = cursor.map_or((None, None), |(b, c)| (Some(b), Some(c)));
    let mut p: Vec<SqlValue> = vec![SqlValue::Blob(maker.to_vec()), SqlValue::Blob(base.0.to_vec()), SqlValue::Blob(quote.0.to_vec())];
    if let (Some(b), Some(c)) = (b, &c) {
        p.push(SqlValue::Integer(b));
        p.push(SqlValue::Blob(c.clone()));
    }
    // the scan's end: the ORDERS_SCAN_MAX-th order of the range from the cursor
    let end: Option<(i64, Vec<u8>)> = conn
        .prepare_cached(&format!(
            "SELECT o.genesis_block, o.covenant_id {range}{after} ORDER BY o.genesis_block DESC, o.covenant_id DESC \
             LIMIT 1 OFFSET {ORDERS_SCAN_MAX}"
        ))?
        .query_row(params_from_iter(p.iter()), |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let until = if end.is_some() { " AND (o.genesis_block, o.covenant_id) >= (?6, ?7)" } else { "" };
    let (eb, ec) = end.clone().map_or((None, None), |(b, c)| (Some(b), Some(c)));
    let ids: Vec<i64> = conn
        .prepare_cached(&format!(
            "SELECT o.id {range}{after}{until} AND EXISTS (SELECT 1 FROM order_state s WHERE s.order_id = o.id \
             AND s.status IN ('open', 'partial')) ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT ?8"
        ))?
        .query_map(rusqlite::params![maker, base.0.to_vec(), quote.0.to_vec(), b, c, eb, ec, limit as i64 + 1], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let more = ids.len() > limit;
    let mut view = conn.prepare_cached(&format!("{ORDER_SELECT} WHERE o.id = ?1 AND {}", pinned_template()))?;
    let mut items = Vec::new();
    for id in ids.iter().take(limit) {
        if let Some(v) = view.query_row([id], |r| order_from_row(r, ctx)).optional()? {
            items.push(v);
        }
    }
    let next_cursor = if more {
        let last = ids[limit - 1];
        conn.query_row("SELECT genesis_block, covenant_id FROM orders WHERE id = ?1", [last], |r| {
            Ok(format!("{}:{}", r.get::<_, i64>(0)?, hex::encode(&r.get::<_, Vec<u8>>(1)?)))
        })
        .optional()?
    } else {
        end.map(|(b, c)| format!("{b}:{}", hex::encode(&c)))
    };
    Ok(Page { items, next_cursor })
}

/// The live-row states of `pair_live.open` a pair's order list reads, each one keyset range of `pair_live_pair`: not yet
/// fillable, fillable, past its window, never as it stands, past its day-order deadline.
const PAIR_OPEN_STATES: [i64; 5] = [0, 1, 2, 3, 4];

/// `GET /v1/pairs/{base}/{quote}/orders`: the listed live orders of the pair (base A, quote B; an unlisted one, which no
/// executor fills, is only in `orders`), newest first, keyset paged by
/// `<genesis block>:<covenant id>` (R8C2b, the web's own-order check of a pair ticket). One range of `pair_live_pair` per
/// live state, each at most `limit + 1` index entries, merged; each row is rendered as `GET /v1/orders` renders it (a
/// template this build does not pin is left out). A page costs at most `5 (limit + 1)` index entries and `limit` order
/// views, whatever other orders either token has: only orders of the pair itself lengthen the list, and each of them
/// funds a fill.
pub fn pair_orders(
    conn: &Connection,
    ctx: &ReadCtx,
    base: &Hash32,
    quote: &Hash32,
    limit: usize,
    cursor: Option<(i64, Vec<u8>)>,
) -> DbResult<Page<OrderView>> {
    let after = if cursor.is_some() { " AND (p.genesis_block, p.covenant_id) < (?3, ?4)" } else { "" };
    let ranges: Vec<String> = PAIR_OPEN_STATES
        .iter()
        .map(|open| {
            format!(
                "SELECT * FROM (SELECT p.order_id, p.genesis_block, p.covenant_id FROM pair_live p INDEXED BY pair_live_pair \
                 WHERE p.token_id = (SELECT id FROM ids WHERE h = ?1) AND p.quote_id = (SELECT id FROM ids WHERE h = ?2) \
                 AND p.open = {open}{after} ORDER BY p.genesis_block DESC, p.covenant_id DESC LIMIT ?5)"
            )
        })
        .collect();
    let sql = format!("{} ORDER BY 2 DESC, 3 DESC LIMIT ?5", ranges.join(" UNION ALL "));
    let (b, c) = cursor.map_or((None, None), |(b, c)| (Some(b), Some(c)));
    let mut rows: Vec<(i64, i64, Vec<u8>)> = conn
        .prepare_cached(&sql)?
        .query_map(rusqlite::params![base.0.to_vec(), quote.0.to_vec(), b, c, limit as i64 + 1], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let next_cursor = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|(_, b, c)| format!("{b}:{}", hex::encode(c)))
    } else {
        None
    };
    let mut view = conn.prepare_cached(&format!("{ORDER_SELECT} WHERE o.id = ?1 AND {}", pinned_template()))?;
    let mut items = Vec::with_capacity(rows.len());
    for (id, ..) in rows {
        if let Some(v) = view.query_row([id], |r| order_from_row(r, ctx)).optional()? {
            items.push(v);
        }
    }
    Ok(Page { items, next_cursor })
}

// ---------------------------------------------------------------------------------------------
// Events and fills

/// A lifecycle event of an order.
#[derive(Debug, Clone, Serialize)]
pub struct EventView {
    pub id: i64,
    pub covenant_id: String,
    pub block_seq: i64,
    pub daa: i64,
    pub ts: i64,
    pub txid: String,
    pub tx_pos: i64,
    pub kind: String,
    pub token: Option<String>,
    pub side: Option<i64>,
    /// Base units, by event kind.
    ///
    /// It is the amount filled (`fill`), `amountLeft` at creation (`create`), returned (`kill`),
    /// left (`refund`, `amend`, `sweep`) or merged back (`rearm`).
    pub amount: Option<String>,
    /// Sompi per whole token.
    ///
    /// For a fill it is the quote of the fill (an auction: at the time argument of the fill),
    /// otherwise the limit of the order.
    pub price: Option<String>,
    pub payout: Option<String>,
    pub closes: bool,
    pub detail: Option<Value>,
    pub confirmations: Option<i64>,
    pub settled: bool,
    /// A fill: the public key that funded its transaction, as hex ([`payer_key`]). That is the
    /// taker's wallet for a direct take and the executor for a match. `None` for every other kind,
    /// and for a fill whose payer the store did not record.
    pub payer: Option<String>,
    /// The order's scale: the base units of the "whole token" its `price` is per, so the KAS of
    /// `amount` at `price` is `amount * price / scale`. Orders may use any power of ten. `None`
    /// when the store has none for the order.
    pub scale: Option<i64>,
}

/// The columns of an event read.
///
/// `e` is the event, `o` its order, `t` its token and `x` the script that funded a fill.
/// `CROSS JOIN` keeps the events first, in the order the page reads them.
const EVENT_SELECT: &str = "SELECT e.id, o.covenant_id, e.block_seq, e.daa, e.ts, e.txid, e.tx_pos, e.kind, t.h, e.side, e.amount, e.price, e.payout, e.closes, \
     kob_dtext(e.detail), x.spk, o.scale FROM order_events e CROSS JOIN orders o ON o.id = e.order_id LEFT JOIN ids t ON t.id = e.token_id \
     LEFT JOIN scripts x ON x.id = e.executor_id";

/// The P2PK script (version, then script) of a public key: a 32-byte x-only (Schnorr) key or a
/// 33-byte compressed (ECDSA) key. These are the scripts a fill's payer can be
/// (`record::payer_of`). `None` for any other length.
pub fn payer_script(key: &[u8]) -> Option<Vec<u8>> {
    match key.len() {
        32 => Some([&[0, 0, 0x20][..], key, &[0xac]].concat()),
        33 => Some([&[0, 0, 0x21][..], key, &[0xab]].concat()),
        _ => None,
    }
}

/// The public key of a P2PK script of [`payer_script`], as hex: 64 digits for a Schnorr key, 66
/// for an ECDSA key. `None` for any other script.
pub fn payer_key(spk: &[u8]) -> Option<String> {
    match spk {
        [0, 0, 0x20, key @ .., 0xac] if key.len() == 32 => Some(hex::encode(key)),
        [0, 0, 0x21, key @ .., 0xab] if key.len() == 33 => Some(hex::encode(key)),
        _ => None,
    }
}

fn event_from_row(r: &Row<'_>, ctx: &ReadCtx) -> rusqlite::Result<EventView> {
    let daa: i64 = r.get(3)?;
    let detail: Option<String> = r.get(14)?;
    Ok(EventView {
        id: r.get(0)?,
        covenant_id: hx(r.get(1)?),
        block_seq: r.get(2)?,
        daa,
        ts: r.get(4)?,
        txid: hx(r.get(5)?),
        tx_pos: r.get(6)?,
        kind: r.get(7)?,
        token: hxo(r.get(8)?),
        side: r.get(9)?,
        amount: sompi(r.get(10)?),
        price: sompi(r.get(11)?),
        payout: sompi(r.get(12)?),
        closes: r.get::<_, i64>(13)? != 0,
        detail: detail.map(|d| serde_json::from_str(&d).unwrap_or(Value::String(d))),
        confirmations: ctx.confirmations(daa),
        settled: ctx.settled(daa),
        payer: r.get::<_, Option<Vec<u8>>>(15)?.as_deref().and_then(payer_key),
        scale: r.get(16)?,
    })
}

/// Lifecycle events of one order, oldest first.
///
/// `after` is the id of the last event already seen.
pub fn order_events(
    conn: &Connection,
    ctx: &ReadCtx,
    covenant_id: &Hash32,
    limit: usize,
    after: Option<i64>,
) -> DbResult<Page<EventView>> {
    let sql = format!(
        "{EVENT_SELECT} WHERE e.order_id = (SELECT id FROM orders WHERE covenant_id = ?1) AND e.id > ?2 ORDER BY e.id ASC LIMIT ?3"
    );
    let mut st = conn.prepare(&sql)?;
    let mut items = st
        .query_map(rusqlite::params![covenant_id.0.to_vec(), after.unwrap_or(0), limit as i64 + 1], |r| event_from_row(r, ctx))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_cursor = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|e| e.id.to_string())
    } else {
        None
    };
    Ok(Page { items, next_cursor })
}

/// Recent fills, newest first.
///
/// `before` is the id of the oldest fill already seen.
pub fn fills(
    conn: &Connection,
    ctx: &ReadCtx,
    token: Option<&Hash32>,
    side: Option<i64>,
    before: Option<i64>,
    limit: usize,
) -> DbResult<Page<EventView>> {
    let mut conds = vec!["e.kind = 'fill'".to_string()];
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(t) = token {
        args.push(SqlValue::Blob(t.0.to_vec()));
        conds.push(format!("e.token_id = (SELECT id FROM ids WHERE h = ?{})", args.len()));
    }
    if let Some(s) = side {
        args.push(SqlValue::Integer(s));
        conds.push(format!("e.side = ?{}", args.len()));
    }
    if let Some(b) = before {
        args.push(SqlValue::Integer(b));
        conds.push(format!("e.id < ?{}", args.len()));
    }
    args.push(SqlValue::Integer(limit as i64 + 1));
    let sql = format!("{EVENT_SELECT} WHERE {} ORDER BY e.id DESC LIMIT ?{}", conds.join(" AND "), args.len());
    let mut st = conn.prepare(&sql)?;
    let mut items = st.query_map(params_from_iter(args.iter()), |r| event_from_row(r, ctx))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let next_cursor = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|e| e.id.to_string())
    } else {
        None
    };
    Ok(Page { items, next_cursor })
}

/// Most fills of one payer that a [`fills_by_payer`] page reads. With a token or a side filter, a
/// page that reaches it before it is full is short and carries the cursor of the last fill read.
pub const PAYER_SCAN_MAX: usize = 10_000;

/// The fills of payer `?1`, newest first, at most `?2`: one range of `order_events_executor`.
pub(crate) const PAYER_SCAN: &str = "SELECT e.id, e.token_id, e.side, e.block_seq FROM order_events e \
     WHERE e.kind = 'fill' AND e.executor_id = ?1 ORDER BY e.block_seq DESC, e.id DESC LIMIT ?2";

/// [`PAYER_SCAN`] below the cursor: block `?3`, event `?4`.
pub(crate) const PAYER_SCAN_FROM: &str = "SELECT e.id, e.token_id, e.side, e.block_seq FROM order_events e \
     WHERE e.kind = 'fill' AND e.executor_id = ?1 AND e.block_seq <= ?3 AND (e.block_seq < ?3 OR e.id < ?4) \
     ORDER BY e.block_seq DESC, e.id DESC LIMIT ?2";

/// The cursor of a [`fills_by_payer`] page, `<block_seq>:<event id>` of the last fill it holds or
/// read. `None` for any other form.
pub fn parse_payer_cursor(s: &str) -> Option<(i64, i64)> {
    let (seq, id) = s.split_once(':')?;
    Some((seq.parse().ok()?, id.parse().ok()?))
}

/// The fills whose transaction was funded by the P2PK script `payer` ([`payer_script`]), newest
/// first: by block, then by event id.
///
/// They are the payer's direct takes (a wallet that filled resting orders itself) and, for an
/// executor's key, its matches. `token` and `side` narrow them. `before` is the (block, event id)
/// of the oldest fill already seen (the `next_cursor` of the page before, [`parse_payer_cursor`]);
/// the page holds the fills strictly below it in that order, so a cursor whose fill a reorg or the
/// lean pruning removed still continues where it was. The read walks the payer's range of
/// `order_events_executor (executor_id, block_seq)` from the cursor and reads at most
/// [`PAYER_SCAN_MAX`] of its fills, so other payers' fills are never read. A payer the store never
/// recorded and a token it does not know are an empty page.
pub fn fills_by_payer(
    conn: &Connection,
    ctx: &ReadCtx,
    payer: &[u8],
    token: Option<&Hash32>,
    side: Option<i64>,
    before: Option<(i64, i64)>,
    limit: usize,
) -> DbResult<Page<EventView>> {
    let empty = || Ok(Page { items: vec![], next_cursor: None });
    let Some(script) =
        conn.prepare_cached("SELECT id FROM scripts WHERE spk = ?1")?.query_row([payer], |r| r.get::<_, i64>(0)).optional()?
    else {
        return empty();
    };
    let token_id = match token {
        None => None,
        Some(t) => {
            let id: Option<i64> =
                conn.prepare_cached("SELECT id FROM ids WHERE h = ?1")?.query_row([&t.0[..]], |r| r.get(0)).optional()?;
            match id {
                Some(id) => Some(id),
                None => return empty(),
            }
        }
    };
    let window = PAYER_SCAN_MAX.max(limit + 1) as i64;
    let cursor = |seq: i64, id: i64| format!("{seq}:{id}");
    let (mut picked, mut read, mut last_read) = (Vec::new(), 0usize, None);
    {
        // Two statements, so that the cursor bounds the index range (`block_seq <= ?3`) rather
        // than filtering it.
        let mut st = conn.prepare_cached(if before.is_some() { PAYER_SCAN_FROM } else { PAYER_SCAN })?;
        let mut rows = match before {
            Some((seq, id)) => st.query(rusqlite::params![script, window, seq, id])?,
            None => st.query(rusqlite::params![script, window])?,
        };
        while let Some(r) = rows.next()? {
            let (id, t, s, seq): (i64, Option<i64>, Option<i64>, i64) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            read += 1;
            last_read = Some((seq, id));
            if token_id.is_none_or(|x| t == Some(x)) && side.is_none_or(|x| s == Some(x)) {
                picked.push((seq, id));
                if picked.len() > limit {
                    break;
                }
            }
        }
    }
    let next_cursor = if picked.len() > limit {
        picked.truncate(limit);
        picked.last().map(|&(seq, id)| cursor(seq, id))
    } else if read as i64 == window {
        last_read.map(|(seq, id)| cursor(seq, id))
    } else {
        None
    };
    if picked.is_empty() {
        return Ok(Page { items: vec![], next_cursor });
    }
    let ids = picked.iter().map(|(_, id)| id.to_string()).collect::<Vec<_>>().join(",");
    let sql = format!("{EVENT_SELECT} WHERE e.id IN ({ids}) ORDER BY e.block_seq DESC, e.id DESC");
    let mut st = conn.prepare(&sql)?;
    let items = st.query_map([], |r| event_from_row(r, ctx))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Page { items, next_cursor })
}

// ---------------------------------------------------------------------------------------------
// Counters

/// The `/v1/health` counters of the store.
#[derive(Debug, Clone, Serialize)]
pub struct Counters {
    pub orders_total: i64,
    pub orders_listed: i64,
    pub orders_by_status: BTreeMap<String, i64>,
    pub rejects_total: i64,
    pub fills_total: i64,
    pub last_block_seq: i64,
    pub last_block_daa: i64,
    /// Block time of the oldest order event the store read from the chain, in unix ms. `None` when
    /// it has read none.
    ///
    /// It says how far back the history goes. `book_complete` does not: it says that the store read
    /// everything its node retained when it started, and a pruned node retains only recent blocks.
    pub first_event_ms: Option<i64>,
    /// The previous transactions the store keeps (`super::prev_txs`).
    pub prev_txs: i64,
    /// The bytes of their encoding.
    pub prev_tx_bytes: i64,
    /// The transactions not kept since the process started because their id did not recompute
    /// (`prev_txs::refused_total`).
    pub prev_txs_refused_total: u64,
}

fn count(conn: &Connection, sql: &str) -> DbResult<i64> {
    conn.query_row(sql, [], |r| r.get::<_, i64>(0)).map_err(DbError::from)
}

/// The row counters the write path keeps (`counters`, `schema.sql`).
///
/// It is `None` on a database a writer of this build has not opened yet: no table, or not counted
/// yet ([`super::db::backfill_counters`]).
fn kept_counters(conn: &Connection) -> DbResult<Option<BTreeMap<String, i64>>> {
    let kept = conn.prepare_cached("SELECT 1 FROM meta WHERE k = 'counters'")?.exists([])?
        && conn.prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'counters'")?.exists([])?;
    if !kept {
        return Ok(None);
    }
    let mut st = conn.prepare_cached("SELECT name, n FROM counters")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    Ok(Some(rows.collect::<rusqlite::Result<_>>()?))
}

/// Where the trade history of a lean store is complete from, in unix ms.
///
/// It feeds `history_from` of `/v1/health` and `/v1/stats`. It is the last event of the oldest
/// closed order that the store still holds and that its pruning could delete (no live exit). When
/// there is no such order, it is the oldest event. `None` for an empty store. The lean pruning
/// ([`super::lean`]) deletes closed orders, oldest last activity first, with their fills. So
/// every order with a fill after that time is still there, while closed orders before it may be
/// gone (the live book keeps its own older events). The read is read only, in two index reads
/// (`order_state_closed_daa`, `order_events_cov`, `order_events_ts`).
pub fn history_from(conn: &Connection) -> DbResult<Option<i64>> {
    let closed: Option<i64> = conn.query_row(
        "SELECT MAX(e.ts) FROM order_events e WHERE e.order_id = (\
           SELECT s.order_id FROM order_state s WHERE s.status NOT IN ('open','partial') \
           AND NOT EXISTS (SELECT 1 FROM orders p JOIN orders c ON c.parent = p.covenant_id JOIN order_state cs ON cs.order_id = c.id \
                           WHERE p.id = s.order_id AND cs.status IN ('open','partial')) \
           ORDER BY s.last_daa LIMIT 1)",
        [],
        |r| r.get(0),
    )?;
    let oldest: Option<i64> = conn.query_row("SELECT MIN(ts) FROM order_events", [], |r| r.get(0))?;
    Ok(closed.max(oldest))
}

/// The time of the oldest order event read from the chain, in unix ms (one index read,
/// `order_events_ts`). An imported order's event has no time (0) and says nothing about the history.
fn first_event_ms(conn: &Connection) -> DbResult<Option<i64>> {
    Ok(conn.prepare_cached("SELECT MIN(ts) FROM order_events WHERE ts > 0")?.query_row([], |r| r.get(0))?)
}

/// The `/v1/health` counters.
///
/// They come from the counters the write path keeps (a few rows). A database not yet opened by a
/// writer of this build has none, and then they are counted: a scan of every order, event and
/// state.
pub fn counters(conn: &Connection) -> DbResult<Counters> {
    let last = conn
        .query_row("SELECT seq, daa FROM blocks ORDER BY seq DESC LIMIT 1", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
        .optional()?;
    let (last_block_seq, last_block_daa) = last.unwrap_or((0, 0));
    if let Some(kept) = kept_counters(conn)? {
        let get = |k: &str| kept.get(k).copied().unwrap_or(0);
        // A status no order has any more is left out, as the count by status leaves it out.
        let by_status =
            kept.iter().filter_map(|(k, n)| Some((k.strip_prefix("status:")?.to_string(), *n)).filter(|_| *n != 0)).collect();
        return Ok(Counters {
            orders_total: get("orders"),
            orders_listed: get("orders_listed"),
            orders_by_status: by_status,
            rejects_total: get("rejects"),
            fills_total: get("fills"),
            last_block_seq,
            last_block_daa,
            first_event_ms: first_event_ms(conn)?,
            prev_txs: get("prev_txs"),
            prev_tx_bytes: get("prev_tx_bytes"),
            prev_txs_refused_total: super::prev_txs::refused_total(),
        });
    }
    counted(conn, last_block_seq, last_block_daa)
}

/// [`counters`] counted from the tables.
pub fn counted(conn: &Connection, last_block_seq: i64, last_block_daa: i64) -> DbResult<Counters> {
    let mut by_status = BTreeMap::new();
    let mut st = conn.prepare("SELECT status, COUNT(*) FROM order_state GROUP BY status")?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (s, n) = r?;
        by_status.insert(s, n);
    }
    let prev = conn.prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'prev_txs'")?.exists([])?;
    Ok(Counters {
        orders_total: count(conn, "SELECT COUNT(*) FROM orders")?,
        orders_listed: count(conn, "SELECT COUNT(*) FROM orders WHERE listed = 1")?,
        orders_by_status: by_status,
        rejects_total: count(conn, "SELECT COUNT(*) FROM rejects")?,
        fills_total: count(conn, "SELECT COUNT(*) FROM order_events WHERE kind = 'fill'")?,
        last_block_seq,
        last_block_daa,
        first_event_ms: first_event_ms(conn)?,
        // A store no writer of this build has opened has no table yet.
        prev_txs: if prev { count(conn, "SELECT COUNT(*) FROM prev_txs")? } else { 0 },
        prev_tx_bytes: if prev { count(conn, "SELECT COALESCE(SUM(length(tx)), 0) FROM prev_txs")? } else { 0 },
        prev_txs_refused_total: super::prev_txs::refused_total(),
    })
}

/// Number of KOB1 payloads that did not produce an order.
pub fn rejects_count(conn: &Connection) -> DbResult<i64> {
    match kept_counters(conn)? {
        Some(kept) => Ok(kept.get("rejects").copied().unwrap_or(0)),
        None => count(conn, "SELECT COUNT(*) FROM rejects"),
    }
}

// ---------------------------------------------------------------------------------------------
// Token holdings (`GET /v1/token-utxos`)

/// A token UTXO of a tracked token with its PROVEN state.
///
/// The state is proven when its P2SH equals the script public key of the output. The leading
/// fields are those of [`TokenUtxoView`]. `role` is `owned` for a holder that is not a KOB order.
#[derive(Debug, Clone, Serialize)]
pub struct HoldingView {
    pub txid: String,
    pub index: i64,
    pub token: String,
    /// `kcc20` or `kron`.
    pub family: &'static str,
    /// Token program template (`KCC20Ref_8x8`, `KronToken2433`, ...).
    ///
    /// It is what `tokenScriptPublicKey` and the builders take.
    pub program: String,
    pub template_hash: String,
    /// The state's 32-byte owner (x-only key, script hash or covenant id).
    pub owner: String,
    /// The owner scheme of the state.
    ///
    /// kcc20: `owner_scheme` (0 key, 4 covenant id). kron: `id_type` (0 key, 1 script hash, 2
    /// covenant id, 3 address presence).
    pub owner_kind: i64,
    /// Token base units.
    pub amount: String,
    /// KAS carrier.
    pub value: String,
    /// `owned`, `custody`, `bought` (a mode-1 order's bought-custody) or `stray`.
    pub role: String,
    /// The token state as JSON, in the shape the token state functions of kob-wasm take.
    ///
    /// The builders take the same shape.
    pub state: Value,
    pub state_hex: String,
    pub created_daa: i64,
    pub spent: bool,
    pub spent_txid: Option<String>,
    pub confirmations: Option<i64>,
    pub settled: bool,
}

/// The filters of the holdings list.
#[derive(Debug, Clone, Default)]
pub struct HoldingFilter {
    /// The state's owner (32 bytes).
    pub owner: Option<Vec<u8>>,
    pub token: Option<Hash32>,
    /// Include spent holdings.
    pub include_spent: bool,
}

/// Cursor of the holdings list: `<created_block>:<txid hex>:<index>`.
pub fn parse_holding_cursor(s: &str) -> Option<(i64, Vec<u8>, i64)> {
    let mut it = s.splitn(3, ':');
    let b = it.next()?.parse().ok()?;
    let t = hex::decode(it.next()?).ok()?;
    let i = it.next()?.parse().ok()?;
    Some((b, t, i))
}

/// Most orders of the history a status read in history order reads per page ([`orders`]).
pub const ORDERS_SCAN_MAX: usize = 10_000;

/// Holdings, oldest first, keyset-paginated on (created block, txid, index).
pub fn holdings(
    conn: &Connection,
    ctx: &ReadCtx,
    f: &HoldingFilter,
    limit: usize,
    cursor: Option<(i64, Vec<u8>, i64)>,
) -> DbResult<Page<HoldingView>> {
    let mut conds: Vec<String> = Vec::new();
    let mut args: Vec<SqlValue> = Vec::new();
    // With an owner and a token the token is a filter on the owner's rows, and an owner may hold
    // any number of other tokens. So a page reads at most `HOLDINGS_SCAN_MAX` of the owner's rows:
    // it ends at the block of the next one, and a short page then carries the cursor of that point
    // (findings R3C2-1, item 6, and R4C2-1). The rows of one block are read whole.
    let scan_end = match (&f.owner, &f.token) {
        (Some(o), Some(_)) => {
            let (index, live) = if f.include_spent {
                ("token_holdings_owner_page", "")
            } else {
                ("token_holdings_live_owner", " AND spent_block IS NULL")
            };
            // The budget counts from the block after a cursor that ends one (a short page's), so a
            // block of more rows than the budget is passed, never read again.
            let from = match cursor.as_ref() {
                None => i64::MIN,
                Some((b, t, i)) if *i == i64::MAX && t.len() == 32 && t.iter().all(|x| *x == 0xff) => b.saturating_add(1),
                Some((b, _, _)) => *b,
            };
            let end: Option<i64> = conn
                .query_row(
                    &format!(
                        "SELECT created_block FROM token_holdings INDEXED BY {index} WHERE owner_id = (SELECT id FROM ids WHERE h = ?1){live} \
                         AND created_block >= ?2 ORDER BY created_block LIMIT 1 OFFSET {HOLDINGS_SCAN_MAX}"
                    ),
                    rusqlite::params![o, from],
                    |r| r.get(0),
                )
                .optional()?;
            // A block of more rows than the budget is read whole.
            end.map(|e| if e <= from { (e, true) } else { (e, false) })
        }
        _ => None,
    };
    if let Some((end, inclusive)) = scan_end {
        conds.push(format!("x.created_block {} {end}", if inclusive { "<=" } else { "<" }));
    }
    if let Some(o) = &f.owner {
        args.push(SqlValue::Blob(o.clone()));
        conds.push(format!("x.owner_id = (SELECT id FROM ids WHERE h = ?{})", args.len()));
    }
    if let Some(t) = &f.token {
        args.push(SqlValue::Blob(t.0.to_vec()));
        // An owner's unspent holdings are read through `token_holdings_live_owner` (its live rows
        // only, in page order). The token is a filter on them (`+`: no index may take it). They
        // are never read through `token_holdings_owner` (owner, token), which holds every spent
        // row of the pair as well. Measured: `docs/ops/indexer.md`, 5.5.
        let col = if f.owner.is_some() { "+x.token_id" } else { "x.token_id" };
        conds.push(format!("{col} = (SELECT id FROM ids WHERE h = ?{})", args.len()));
    }
    if !f.include_spent {
        conds.push("x.spent_block IS NULL".to_string());
    }
    if let Some((b, t, i)) = cursor {
        args.push(SqlValue::Integer(b));
        let nb = args.len();
        args.push(SqlValue::Blob(t));
        let nt = args.len();
        args.push(SqlValue::Integer(i));
        let ni = args.len();
        // The first term keeps the range on the page index: the row value names a joined column.
        conds.push(format!("x.created_block >= ?{nb} AND (x.created_block, xt.h, x.idx) > (?{nb}, ?{nt}, ?{ni})"));
    }
    args.push(SqlValue::Integer(limit as i64 + 1));
    let sql = format!(
        concat!(
            "SELECT xt.h, x.idx, tk.h, ",
            program_name!("x.program_id"),
            ", x.family, ow.h, x.owner_kind, x.amount, x.value, kob_hstate(x.state, x.family, ow.h, x.owner_kind, x.amount), ",
            role_name!("x.role_code"),
            ", x.created_block, x.created_daa, x.spent_block, ",
            tx_hash!("x.spent_tx_id"),
            " FROM token_holdings x CROSS JOIN txs xt ON xt.id = x.tx_id CROSS JOIN ids tk ON tk.id = x.token_id CROSS JOIN ids ow ON ow.id = x.owner_id {} \
             ORDER BY x.created_block, xt.h, x.idx LIMIT ?{}"
        ),
        if conds.is_empty() { String::new() } else { format!("WHERE {}", conds.join(" AND ")) },
        args.len()
    );
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map(params_from_iter(args.iter()), |r| holding_row(r, ctx))?;
    let mut all = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    let next_cursor = if all.len() > limit {
        all.truncate(limit);
        all.last().map(|(b, v)| format!("{b}:{}:{}", v.txid, v.index))
    } else {
        // The budget ended the page: the next one starts after the last block read.
        scan_end.map(|(end, inclusive)| {
            let last = if inclusive { end } else { end - 1 };
            format!("{last}:{}:{}", "ff".repeat(32), i64::MAX)
        })
    };
    Ok(Page { items: all.into_iter().map(|(_, v)| v).collect(), next_cursor })
}

/// One row of the holdings select ([`holdings`], [`holdings_by_amount`]): its created block and its view.
fn holding_row(r: &Row<'_>, ctx: &ReadCtx) -> rusqlite::Result<(i64, HoldingView)> {
    {
        let program: String = r.get(3)?;
        // a state the store cannot unpack reads as empty (no decoded view), never a failed page
        let state: Vec<u8> = r.get::<_, Option<Vec<u8>>>(9)?.unwrap_or_default();
        let daa: i64 = r.get(12)?;
        let spent_block: Option<i64> = r.get(13)?;
        let block: i64 = r.get(11)?;
        let family: i64 = r.get(4)?;
        let tpl = TemplateId::from_name(&program).filter(|t| t.is_token()).map(kob_protocol::artifacts::token_template);
        let decoded = tpl.and_then(|t| kob_protocol::state::TokenState::decode_with(t, &state).ok());
        let view = HoldingView {
            txid: hx(r.get(0)?),
            index: r.get(1)?,
            token: hx(r.get(2)?),
            family: if family == 2 { "kron" } else { "kcc20" },
            template_hash: tpl.map(|t| hex::encode(&t.hash)).unwrap_or_default(),
            program,
            owner: hx(r.get(5)?),
            owner_kind: r.get(6)?,
            amount: r.get::<_, i64>(7)?.to_string(),
            value: r.get::<_, i64>(8)?.to_string(),
            role: r.get(10)?,
            state: decoded.and_then(|s| serde_json::to_value(&s).ok()).unwrap_or(Value::Null),
            state_hex: hex::encode(&state),
            created_daa: daa,
            spent: spent_block.is_some(),
            spent_txid: hxo(r.get(14)?),
            confirmations: ctx.confirmations(daa),
            settled: ctx.settled(daa),
        };
        Ok((block, view))
    }
}

/// Cursor of the holdings list by amount: `<amount>:<txid hex>:<index>` of the last item.
pub fn parse_amount_cursor(s: &str) -> Option<(i64, Vec<u8>, i64)> {
    let mut it = s.splitn(3, ':');
    let a = it.next()?.parse().ok()?;
    let t = hex::decode(it.next()?).ok().filter(|t| t.len() == 32)?;
    let i = it.next()?.parse().ok()?;
    Some((a, t, i))
}

/// `GET /v1/token-utxos?owner=&token=&order=amount`: the owner's live holdings of one token, the largest amount first,
/// then by transaction and output (finding R9T-1). Keyset paged on (amount, txid, index): each page is at most two ranges of
/// `token_holdings_live_amount` (the rest of the cursor's amount, then the smaller amounts), `limit + 1` entries each,
/// whatever dust anyone sent to the owner or its other tokens.
pub fn holdings_by_amount(
    conn: &Connection,
    ctx: &ReadCtx,
    owner: &[u8],
    token: &Hash32,
    limit: usize,
    cursor: Option<(i64, Vec<u8>, i64)>,
) -> DbResult<Page<HoldingView>> {
    // the cursor's transaction as the store numbers it (the index orders by that number; the cursor names the txid)
    let after = match &cursor {
        None => None,
        Some((a, t, i)) => {
            let tx: i64 = conn.query_row(concat!("SELECT ", tx_of!("?1")), [t], |r| r.get::<_, Option<i64>>(0))?.unwrap_or(i64::MAX);
            Some((*a, tx, *i))
        }
    };
    let base = "FROM token_holdings x INDEXED BY token_holdings_live_amount WHERE x.owner_id = (SELECT id FROM ids WHERE h = ?1) \
                AND x.token_id = (SELECT id FROM ids WHERE h = ?2) AND x.spent_block IS NULL";
    let range = match after {
        None => format!("SELECT x.rowid AS r, x.amount AS a, x.tx_id AS t, x.idx AS i {base} ORDER BY x.amount DESC, x.tx_id, x.idx LIMIT ?6"),
        Some(_) => format!(
            "SELECT * FROM (SELECT x.rowid AS r, x.amount AS a, x.tx_id AS t, x.idx AS i {base} AND x.amount = ?3 AND (x.tx_id, x.idx) > (?4, ?5) \
             ORDER BY x.tx_id, x.idx LIMIT ?6) UNION ALL SELECT * FROM (SELECT x.rowid AS r, x.amount AS a, x.tx_id AS t, x.idx AS i {base} \
             AND x.amount < ?3 ORDER BY x.amount DESC, x.tx_id, x.idx LIMIT ?6) ORDER BY a DESC, t, i LIMIT ?6"
        ),
    };
    let (a, t, i) = after.unwrap_or((0, 0, 0));
    let mut rows: Vec<i64> = conn
        .prepare_cached(&range)?
        .query_map(rusqlite::params![owner, token.0.to_vec(), a, t, i, limit as i64 + 1], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let mut items = Vec::with_capacity(rows.len());
    for rowid in rows {
        let sql = format!(
            concat!(
                "SELECT xt.h, x.idx, tk.h, ",
                program_name!("x.program_id"),
                ", x.family, ow.h, x.owner_kind, x.amount, x.value, kob_hstate(x.state, x.family, ow.h, x.owner_kind, x.amount), ",
                role_name!("x.role_code"),
                ", x.created_block, x.created_daa, x.spent_block, ",
                tx_hash!("x.spent_tx_id"),
                " FROM token_holdings x CROSS JOIN txs xt ON xt.id = x.tx_id CROSS JOIN ids tk ON tk.id = x.token_id \
                 CROSS JOIN ids ow ON ow.id = x.owner_id WHERE x.rowid = ?1{}"
            ),
            ""
        );
        if let Some(v) = conn.prepare_cached(&sql)?.query_row([rowid], |r| holding_row(r, ctx)).optional()? {
            items.push(v.1);
        }
    }
    let next_cursor = if more { items.last().map(|v| format!("{}:{}:{}", v.amount, v.txid, v.index)) } else { None };
    Ok(Page { items, next_cursor })
}

/// Most of an owner's holdings one page of `GET /v1/token-utxos?owner=&token=` reads ([`holdings`]).
pub const HOLDINGS_SCAN_MAX: usize = 10_000;

#[cfg(test)]
#[path = "reads_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "reads_scale_tests.rs"]
mod scale_tests;

#[cfg(test)]
#[path = "bounds_tests.rs"]
mod bounds_tests;

#[cfg(test)]
#[path = "book_rule_props.rs"]
mod book_rule_props;
