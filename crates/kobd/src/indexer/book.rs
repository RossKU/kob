//! The matcher's view of the indexer's store, so the matcher and the keepers plan against exactly
//! the orders the API serves (`docs/ops/indexer.md`).
//!
//! [`StoreBook`] implements [`OrderBookView`](crate::matcher::book::OrderBookView) over the SQLite
//! tables.
//!
//! # What is listed
//!
//! The rules are in `docs/spec/matcher.md`, sections 1.1 and 1.2.
//!
//! - An order the indexer validated (`orders.listed`), whose current UTXO is unspent and whose
//!   state is proven (`order_state.state_known`). That means the placement record was checked, the
//!   covenant id is fresh, and the continuation was derived and verified against the output's
//!   script public key.
//! - Its custody, when the kind holds tokens: the one live `custody` token UTXO per token. An order
//!   with several custody rows for one token is left out, so the view fails closed. A missing or
//!   wrong-sized custody is reported as it is, and the matcher's `custody_ok` rejects the order.
//! - Its strays: live token UTXOs owned by the order id that are not its custody. They are never
//!   liquidity. A fill never spends them. The keepers move them only inside a kill, refund or
//!   close, and return foreign strays to the maker only with `KeeperConfig::return_foreign_strays`.
//!
//! The book is read in one transaction ([`snapshot`]), so orders, custody and strays are of one
//! cursor. The trait methods read piecewise. The runner uses [`snapshot`] through
//! [`crate::executor::IndexerSource`].

use super::db::DbResult;
use super::ids::{program_name, tx_of};
use super::packed::{sql_order_ids_more, GENESIS_O, ORDER_IDS_O};
use super::reads::tip_state;
use crate::hex::Hash32;
use crate::matcher::book::{ListedOrder, MemoryBook, OrderBookView};
use kob_protocol::family::Family;
use kob_protocol::state::{AnyState, TokenState};
use kob_protocol::tx::{OrderUtxo, TokenUtxo, Utxo};
use rusqlite::Connection;
use std::collections::HashMap;

/// The store as an [`OrderBookView`].
///
/// Nothing in the view depends on `operator`, the key the matcher signs with. It is informational.
pub struct StoreBook<'a> {
    /// The store connection the book reads.
    pub conn: &'a Connection,
    /// The key the matcher signs with.
    pub operator: Option<[u8; 32]>,
}

impl<'a> StoreBook<'a> {
    /// A book over `conn`.
    pub fn new(conn: &'a Connection, operator: Option<[u8; 32]>) -> Self {
        StoreBook { conn, operator }
    }
}

fn logged<T: Default>(what: &str, r: DbResult<T>) -> T {
    r.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "cannot read {what} from the store; offering an empty book");
        T::default()
    })
}

impl OrderBookView for StoreBook<'_> {
    fn daa_score(&self) -> u64 {
        logged("the cursor", cursor_daa(self.conn))
    }

    fn orders(&self) -> Vec<ListedOrder> {
        logged("the orders", listed_orders(self.conn))
    }
}

/// DAA score of the chain block the store is synced to.
pub fn cursor_daa(conn: &Connection) -> DbResult<u64> {
    Ok(super::db::meta_get(conn, "cursor_daa")?.and_then(|d| d.parse().ok()).unwrap_or(0))
}

/// One consistent read of the whole book, in a single read transaction.
///
/// It holds the listed orders and, apart, the proven unlisted ones that the keepers serve
/// (`keeper_only`). A snapshot written to a file (`match` or `keep --book-file`) therefore leaves
/// no keeper-only order without its kill, refund or close.
pub fn snapshot(conn: &Connection, _operator: Option<[u8; 32]>) -> DbResult<MemoryBook> {
    let tx = conn.unchecked_transaction()?;
    let book = MemoryBook {
        daa_score: cursor_daa(&tx)?,
        orders: listed_orders(&tx)?,
        // The operator's P2PK token inventory is not on any order id: the indexer does not track
        // it.
        wallet_tokens: vec![],
        keeper_only: unlisted_orders(&tx)?,
    };
    tx.commit()?;
    Ok(book)
}

/// The operator's own key-owned token UTXOs, live and accepted, oldest first.
///
/// They come from `token_holdings`, which has every proven token output of a pinned program,
/// whoever owns it. The runner keeps the tokens that `Processor::operator_token` accepts. Tokens
/// that a transaction leaves the operator, such as a route of an older planner or a taker's own
/// inventory, land here. The maintenance jobs (`crate::maintenance`) merge or sell them.
pub fn operator_tokens(conn: &Connection, operator: &[u8; 32]) -> DbResult<Vec<crate::maintenance::OwnToken>> {
    let mut st = conn.prepare_cached(concat!(
        "SELECT xt.h, x.idx, tk.h, ",
        program_name!("x.program_id"),
        ", x.value, kob_hstate(x.state, x.family, ow.h, x.owner_kind, x.amount), x.created_daa FROM token_holdings x \
             CROSS JOIN txs xt ON xt.id = x.tx_id JOIN ids tk ON tk.id = x.token_id JOIN ids ow ON ow.id = x.owner_id \
             WHERE x.owner_id = (SELECT id FROM ids WHERE h = ?1) AND x.spent_block IS NULL ORDER BY x.created_block, xt.h, x.idx"
    ))?;
    let rows = st.query_map([&operator[..]], |r| {
        Ok((
            r.get::<_, Vec<u8>>(0)?,
            r.get::<_, u32>(1)?,
            r.get::<_, Vec<u8>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Vec<u8>>(5)?,
            r.get::<_, i64>(6)?,
        ))
    })?;
    let mut out = vec![];
    for r in rows {
        let (txid, idx, token, program, value, state, daa) = r?;
        let Some(program) = kob_protocol::artifacts::TemplateId::from_name(&program).filter(|p| p.is_token()) else { continue };
        let Ok(state) = TokenState::decode_with(kob_protocol::artifacts::token_template(program), &state) else { continue };
        let (Some(txid), Some(token)) = (h32(txid), h32(token)) else { continue };
        // Key-owned only: the operator's P2PK and address-presence tokens, never an order's custody
        // or stray.
        if !state.is_user() || state.owner() != *operator {
            continue;
        }
        let utxo = Utxo {
            transaction_id: txid,
            index: idx,
            amount: value.max(0) as u64,
            block_daa_score: daa.max(0) as u64,
            covenant_id: Some(token),
        };
        out.push(crate::maintenance::OwnToken { program, token: TokenUtxo { utxo, state } });
    }
    Ok(out)
}

fn h32(b: Vec<u8>) -> Option<[u8; 32]> {
    <[u8; 32]>::try_from(b.as_slice()).ok()
}

/// A live token UTXO owned by an order id.
struct OwnedToken {
    utxo: Utxo,
    amount: i64,
    custody: bool,
    /// The bought-custody of a mode-1 order (`role = bought`, `super::delivery`).
    bought: bool,
    /// The state the indexer proved for the output (`token_holdings`), when it has one.
    proven: Option<TokenState>,
    /// The program it was proven under.
    program: Option<kob_protocol::artifacts::TemplateId>,
}

fn owned_tokens(conn: &Connection) -> DbResult<HashMap<[u8; 32], Vec<OwnedToken>>> {
    owned_tokens_of(conn, None)
}

/// [`owned_tokens`] of every order, or of the order `one` (its `orders.id`) only.
fn owned_tokens_of(conn: &Connection, one: Option<i64>) -> DbResult<HashMap<[u8; 32], Vec<OwnedToken>>> {
    let sql = concat!(
        "SELECT fo.covenant_id, t.txid, t.idx, t.amount, t.value, t.role, t.created_daa, tk.h, ",
        program_name!("h.program_id"),
        ", kob_hstate(h.state, h.family, hw.h, h.owner_kind, h.amount) \
             FROM token_utxos t JOIN orders fo ON fo.id = t.order_id JOIN ids tk ON tk.id = t.token_id \
             LEFT JOIN token_holdings h ON h.tx_id = ",
        tx_of!("t.txid"),
        " AND h.idx = t.idx LEFT JOIN ids hw ON hw.id = h.owner_id \
             WHERE t.spent_block IS NULL{} ORDER BY t.created_block, t.txid, t.idx"
    );
    let sql = sql.replace("{}", if one.is_some() { " AND t.order_id = ?1" } else { "" });
    let mut st = conn.prepare_cached(&sql)?;
    let rows = st.query_map(rusqlite::params_from_iter(one), |r| {
        Ok((
            (
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, u32>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Vec<u8>>(7)?,
            ),
            r.get::<_, Option<String>>(8)?,
            r.get::<_, Option<Vec<u8>>>(9)?,
        ))
    })?;
    let mut m: HashMap<[u8; 32], Vec<OwnedToken>> = HashMap::new();
    for r in rows {
        let ((owner, txid, idx, amount, value, role, daa, token), program, state) = r?;
        let program = program.and_then(|p| kob_protocol::artifacts::TemplateId::from_name(&p)).filter(|p| p.is_token());
        let proven =
            program.zip(state).and_then(|(p, s)| TokenState::decode_with(kob_protocol::artifacts::token_template(p), &s).ok());
        let program = program.filter(|_| proven.is_some());
        let (Some(owner), Some(txid), Some(token)) = (h32(owner), h32(txid), h32(token)) else { continue };
        let utxo = Utxo {
            transaction_id: txid,
            index: idx,
            amount: value.max(0) as u64,
            block_daa_score: daa.max(0) as u64,
            covenant_id: Some(token),
        };
        m.entry(owner).or_default().push(OwnedToken {
            utxo,
            amount,
            custody: role == "custody",
            bought: role == super::delivery::ROLE_BOUGHT,
            proven,
            program,
        });
    }
    Ok(m)
}

/// The live bought-custody of every mode-1 order that holds one, by order covenant id
/// (bid-delivery-spec §1, `super::delivery`).
///
/// It is exactly `bought` base units of the order's bought token, owned by the order id, as the
/// indexer proved it. The order views carry it as `bought_custody`; a fill into it, a refund and a
/// claim spend it. It is never one of the order's strays. An order with more than one such row has
/// none here (the view fails closed).
pub fn bought_custodies(conn: &Connection) -> DbResult<HashMap<[u8; 32], TokenUtxo>> {
    let mut out: HashMap<[u8; 32], TokenUtxo> = HashMap::new();
    let mut twice: Vec<[u8; 32]> = vec![];
    for (cov, owned) in owned_tokens(conn)? {
        for t in owned.into_iter().filter(|t| t.bought) {
            let Some(state) = t.proven else { continue };
            if out.insert(cov, TokenUtxo { utxo: t.utxo, state }).is_some() {
                twice.push(cov);
            }
        }
    }
    for c in twice {
        out.remove(&c);
    }
    Ok(out)
}

/// Every listed live order with its custody and strays.
pub fn listed_orders(conn: &Connection) -> DbResult<Vec<ListedOrder>> {
    live_orders(conn, true)
}

/// Every live order the indexer proved but does not list, with its custody and strays.
///
/// An order is unlisted when, for example, its token is outside the allowlist or it is an exit of
/// an unlisted entry. These orders are never offered to the matcher. The keepers kill, refund and
/// close them when that pays.
pub fn unlisted_orders(conn: &Connection) -> DbResult<Vec<ListedOrder>> {
    live_orders(conn, false)
}

/// The SQL of the live orders, with `?1` selecting listed or unlisted ones.
///
/// It reads the live set, the `order_state` rows `open` and `partial` through `order_state_status`,
/// and never walks the order history (`docs/ops/indexer.md`, section 5.5). An order has a current
/// UTXO (`cur_txid`) exactly when its status is `open` or `partial`, and
/// `processor::refresh_order_state` derives both from the same unspent UTXO. The status filter
/// therefore only says which rows the join to the current UTXO can match. Only orders under a
/// template this build pins are read (`reads::pinned_template`).
pub(crate) fn live_orders_sql() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        format!(
            "SELECT o.covenant_id, o.contract, o.family, o.deadline, o_ex.h, u.txid, u.idx, u.value, kob_ustate(u.state, {GENESIS_O}), u.created_daa, \
             o_tm.h \
             FROM order_state s \
             CROSS JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx \
             CROSS JOIN orders o ON o.id = s.order_id{ORDER_IDS_O}{more} \
             WHERE s.status IN ('open','partial') AND o.listed = ?1 AND s.state_known = 1 AND u.spent_block IS NULL AND u.state IS NOT NULL \
             AND {} \
             ORDER BY o.genesis_block, o.covenant_id",
            super::reads::pinned_template(),
            more = sql_order_ids_more!("o")
        )
    })
}

/// The listed live order `order_id` (`orders.id`) as the matcher sees it ([`listed_orders`]): its
/// order UTXO, decoded state, custodies, bought-custody and strays. `None` when it is not one (not
/// listed, not live, not proven, a state the numeric gate refuses, an inexact custody set).
///
/// The book reads decide with it what one fill can take now (`indexer::takeable`, finding R6C2a-2), by the
/// matcher's own candidate rules, so a book and an executor never disagree on what is fillable.
pub(crate) fn listed_order_of(conn: &Connection, order_id: i64) -> DbResult<Option<ListedOrder>> {
    Ok(live_orders_with(conn, true, Some(order_id))?.into_iter().next())
}

/// The live orders with their custody and strays ([`owned_tokens`]: the unspent token UTXOs).
fn live_orders(conn: &Connection, listed: bool) -> DbResult<Vec<ListedOrder>> {
    live_orders_with(conn, listed, None)
}

/// [`live_orders`] of every order, or of the order `one` only.
fn live_orders_with(conn: &Connection, listed: bool, one: Option<i64>) -> DbResult<Vec<ListedOrder>> {
    let mut tokens = owned_tokens_of(conn, one)?;
    let sql = match one {
        Some(_) => {
            live_orders_sql().replace(" ORDER BY o.genesis_block", " AND s.order_id = ?2 AND o.id = ?2 ORDER BY o.genesis_block")
        }
        None => live_orders_sql().to_string(),
    };
    let mut st = conn.prepare_cached(&sql)?;
    let args: Vec<i64> = std::iter::once(listed as i64).chain(one).collect();
    let rows = st.query_map(rusqlite::params_from_iter(args), |r| {
        Ok((
            r.get::<_, Vec<u8>>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, Option<Vec<u8>>>(4)?,
            r.get::<_, Vec<u8>>(5)?,
            r.get::<_, u32>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, Option<Vec<u8>>>(8)?,
            r.get::<_, i64>(9)?,
            r.get::<_, Vec<u8>>(10)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (cov, contract, family, deadline, ext, txid, idx, value, state, daa, tpl_hash) = r?;
        let Some(fam) = u8::try_from(family).ok().and_then(Family::from_code) else { continue };
        let (Some(cov), Some(txid)) = (h32(cov), h32(txid)) else { continue };
        let Some(state) = tip_state(&contract, state) else { continue };
        // An order placed under a template this build does not pin lives at a script that nothing
        // this build plans (a fill, kill, refund or close) hashes to. That happens in a database
        // carried over a template change, where an older template with today's state layout decodes
        // as today's kind. The order is unknown here, like any other template, and is never offered
        // to the matcher or the keepers. The query leaves it out already. This also holds the hash
        // to the contract's own template.
        if kob_protocol::artifacts::try_template(state.template_id()).is_none_or(|t| t.hash[..] != tpl_hash[..]) {
            continue;
        }
        // A state the numeric gate refuses is never offered to the matcher. The listing flag
        // already says so, so this is belt and braces.
        if let Err(why) = crate::sanity::check(&state) {
            if !listed {
                continue; // often the very reason it is unlisted
            }
            tracing::warn!(order = %Hash32(cov), %why, "order state fails the numeric gate; not listed");
            continue;
        }
        // A KRON token has no extension commitment: the placement record's is zero, and
        // `TokenState` ignores it.
        let ext = ext.and_then(h32).unwrap_or([0; 32]);
        // A mode-1 order's bought-custody is the order's, never a stray: it is served apart
        // ([`bought_custodies`]).
        let (bought, own): (Vec<OwnedToken>, Vec<OwnedToken>) =
            tokens.remove(&cov).unwrap_or_default().into_iter().partition(|t| t.bought);
        // exactly one proven row, as [`bought_custodies`] (the view fails closed on more)
        let bought_custody = match <[OwnedToken; 1]>::try_from(bought) {
            Ok([t]) => t.proven.map(|state| TokenUtxo { utxo: t.utxo, state }),
            Err(_) => None,
        };
        // Tokens of the order itself (a pair order has A and B) versus foreign strays (any other
        // token, `docs/spec/matcher.md` 1.2).
        let pair = state.pair_tokens();
        // an unbound curve's token is its custody row's
        let named = match own.iter().find(|t| t.custody).and_then(|t| t.utxo.covenant_id) {
            Some(tk) if crate::model::is_unbound(&state) => crate::model::bound(&state, tk),
            _ => state.clone(),
        };
        let mine = |t: &OwnedToken| {
            let tok = t.utxo.covenant_id;
            tok == Some(named.token_cov_id()) || pair.is_some_and(|p| tok == Some(p.b.cov_id))
        };
        let (own, foreign_tokens): (Vec<_>, Vec<_>) = own.into_iter().partition(|t| mine(t));
        let mut foreign: Vec<kob_protocol::build::ForeignStrays> = vec![];
        for t in foreign_tokens {
            // Only a state the indexer proved, under a program this build pins, can be moved.
            let (Some(state), Some(program), Some(tok)) = (t.proven, t.program, t.utxo.covenant_id) else { continue };
            let utxo = TokenUtxo { utxo: t.utxo, state };
            match foreign.iter_mut().find(|g| g.token.covenant_id == tok) {
                Some(g) => g.utxos.push(utxo),
                None => foreign.push(kob_protocol::build::ForeignStrays {
                    token: kob_protocol::build::TokenRef { covenant_id: tok, program },
                    utxos: vec![utxo],
                }),
            }
        }
        let (custody, strays): (Vec<_>, Vec<_>) = own.into_iter().partition(|t| t.custody);
        // One custody per token the state holds. A pair order lists them in `AnyState::custodies`
        // order, at most one per token.
        let mut custody_tokens: Vec<Option<[u8; 32]>> = custody.iter().map(|t| t.utxo.covenant_id).collect();
        custody_tokens.sort();
        custody_tokens.dedup();
        if custody.len() > 1 && (pair.is_none() || custody_tokens.len() != custody.len()) {
            if listed {
                tracing::warn!(order = %Hash32(cov), custody = custody.len(), "order has several live custody outputs; not listed");
            }
            continue;
        }
        // Every custody or stray carries the state the indexer proved against the output's script
        // public key when it stored the row. A stray of another token, such as token B of a pair
        // order, has its own family and extension commitment. A stray of the order's own token need
        // not be plain nor carry the order's commitment. Without a proven state, for a token the
        // indexer does not track, the state is rebuilt as `custody(family, amount, owner, ext)`,
        // the exact custody's state.
        let as_token = |t: OwnedToken| {
            // A pair order's token B has its own family. Its custody's commitment is proven,
            // because every custody row has its holding.
            let tfam = match pair {
                Some(p) if t.utxo.covenant_id == Some(p.b.cov_id) => p.b.family_of().unwrap_or(fam),
                Some(p) => p.a.family_of().unwrap_or(fam),
                None => fam,
            };
            let state = t.proven.unwrap_or_else(|| TokenState::custody(tfam, t.amount, cov, ext));
            TokenUtxo { utxo: t.utxo, state }
        };
        // The custodies in `AnyState::custodies` order: `custody` the first, `custody_b` the
        // second, which is a sell-first pair entry's B prefund.
        let order_of: Vec<[u8; 32]> = named.custodies().iter().map(|c| c.0).collect();
        let mut custody = custody;
        custody.sort_by_key(|t| t.utxo.covenant_id.and_then(|c| order_of.iter().position(|x| *x == c)).unwrap_or(usize::MAX));
        let mut custody = custody.into_iter();
        let (first, second) = (custody.next().map(as_token), custody.next().map(as_token));
        out.push(ListedOrder {
            family: fam,
            order: OrderUtxo {
                utxo: Utxo {
                    transaction_id: txid,
                    index: idx,
                    amount: value.max(0) as u64,
                    block_daa_score: daa.max(0) as u64,
                    covenant_id: Some(cov),
                },
                state,
            },
            custody: first,
            custody_b: second,
            bought_custody,
            deadline: deadline.and_then(|d| u64::try_from(d).ok()),
            // The chain block that made this UTXO visible. An earlier one is served first among
            // immediate orders (`docs/spec/matcher.md` 3.1). It is deterministic across restarts,
            // unlike a wall clock.
            seen_daa: daa.max(0) as u64,
            foreign,
            strays: strays.into_iter().map(as_token).collect(),
            receive: vec![],
        });
    }
    // A mode-2 bid's top-up targets: the maker's live receive UTXOs of its token and commitment.
    let mut seen: HashMap<([u8; 32], [u8; 32]), Vec<TokenUtxo>> = HashMap::new();
    for o in out.iter_mut() {
        let s = &o.order.state;
        let (AnyState::KobBid(_) | AnyState::KobCondBid(_)) = s else { continue };
        if s.delivery().is_none_or(|d| d.mode != kob_protocol::state::MODE_TOPUP) {
            continue;
        }
        let (maker, token, ext) = (s.maker(), s.token_cov_id(), o.extension().unwrap_or([0; 32]));
        let all = match seen.get(&(maker, token)) {
            Some(v) => v.clone(),
            None => {
                let v = key_tokens(conn, &maker, &token)?;
                seen.insert((maker, token), v.clone());
                v
            }
        };
        o.receive = all.into_iter().filter(|t| crate::matcher::book::receive_threshold(&t.state, &maker, &ext).is_some()).collect();
    }
    Ok(out)
}

/// The live, proven token UTXOs of `token` that key `owner` holds, oldest first.
fn key_tokens(conn: &Connection, owner: &[u8; 32], token: &[u8; 32]) -> DbResult<Vec<TokenUtxo>> {
    let mut st = conn.prepare_cached(
        concat!(
            "SELECT xt.h, x.idx, ",
            program_name!("x.program_id"),
            ", x.value, kob_hstate(x.state, x.family, ow.h, x.owner_kind, x.amount), x.created_daa FROM token_holdings x \
             CROSS JOIN txs xt ON xt.id = x.tx_id JOIN ids ow ON ow.id = x.owner_id \
             WHERE x.owner_id = (SELECT id FROM ids WHERE h = ?1) AND x.token_id = (SELECT id FROM ids WHERE h = ?2) AND x.spent_block IS NULL \
             ORDER BY x.created_block, xt.h, x.idx"
        ),
    )?;
    let rows = st.query_map([&owner[..], &token[..]], |r| {
        Ok((
            r.get::<_, Vec<u8>>(0)?,
            r.get::<_, u32>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Vec<u8>>(4)?,
            r.get::<_, i64>(5)?,
        ))
    })?;
    let mut out = vec![];
    for r in rows {
        let (txid, idx, program, value, state, daa) = r?;
        let Some(program) = kob_protocol::artifacts::TemplateId::from_name(&program).filter(|p| p.is_token()) else { continue };
        let Ok(state) = TokenState::decode_with(kob_protocol::artifacts::token_template(program), &state) else { continue };
        let Some(txid) = h32(txid) else { continue };
        let utxo = Utxo {
            transaction_id: txid,
            index: idx,
            amount: value.max(0) as u64,
            block_daa_score: daa.max(0) as u64,
            covenant_id: Some(*token),
        };
        out.push(TokenUtxo { utxo, state });
    }
    Ok(out)
}
