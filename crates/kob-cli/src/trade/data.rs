//! What the trading commands read from the node and the indexer, as in `web/src/app/env.ts`.
//!
//! That is the clock, the KAS and token UTXOs of the maker, the book, the own orders of the
//! maker, the last fill, and the live order that an action spends. Every UTXO that the indexer
//! names is looked up on the node before anything is built from it, by exact script, covenant id
//! and outpoint.

use std::collections::BTreeMap;
use std::time::Duration;

use kob_protocol::artifacts::{token_template, TemplateId};
use kob_protocol::json::to_hex;
use kob_protocol::state::{AnyState, TokenState};
use kob_protocol::tx::{KeyUtxo, OrderUtxo, TokenUtxo};
use serde_json::{json, Value};

use super::http;
use super::market::{self, TokenMarket};
use super::plan::{Book, BookOrder, Clock, Level, MinOrderValue, OwnOrder, Side};
use crate::common::{lookup, maker_funding, order_spk, order_template, spk_bytes, utxo_of, NODE_TIMEOUT};
use crate::inputs;

/// The timeout of one indexer request.
pub const INDEXER_TIMEOUT: Duration = Duration::from_secs(30);

/// The chain's blocks per second (10 BPS): the DAA score advances by about this much per second.
pub const DAA_PER_SEC: i64 = 10;

/// The skew, in seconds, two honest nodes' virtual DAA scores may show when asked one after the
/// other: block propagation and the two round trips. Their DAA may differ by
/// [`CLOCK_MARGIN_DAA`] = `DAA_PER_SEC * CLOCK_SKEW_SECS` = 100 (finding R9FC-1).
pub const CLOCK_SKEW_SECS: i64 = 10;
/// See [`CLOCK_SKEW_SECS`].
pub const CLOCK_MARGIN_DAA: i64 = DAA_PER_SEC * CLOCK_SKEW_SECS;
/// How far the node's present may be from the indexer's verified present ([`verified_present`]) before the clock is
/// disputed: 600 DAA, a minute at the block rate (block time against the local clock, a cursor a round behind).
pub const INDEXER_CLOCK_MARGIN_DAA: i64 = DAA_PER_SEC * 60;
/// The node's past median time may trail the wall clock by a few minutes; beyond this the local
/// clock (or the node) is off and a wall-clock date would be converted wrongly: a warning.
pub const WALL_CLOCK_SKEW_SECS: i64 = 600;

fn daa_of(node: &str, p: &Value) -> Result<i64, String> {
    match p.get("virtualDaaScore") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| format!("node {}: no virtualDaaScore in getBlockDagInfo", crate::wrpc::shown(node)))
}

/// The chain's present (virtual DAA score) and the local UTC clock (finding R9FC-1).
///
/// The default pair: both nodes are asked (one `getBlockDagInfo` each: no subscription, no
/// streaming) and must agree within [`CLOCK_MARGIN_DAA`], else "the two nodes disagree about the
/// chain's time" and nothing is planned. The present is the lower of the two: an expiry counted
/// from it ends no later than the one asked for, and a time lock from it is never in the future. A
/// node the user names is trusted for it, under the same bounds that need no other party
/// ([`Clock::at_least`], and the indexer witness of [`indexer_witness`]). The node's
/// `pastMedianTime` far from the local clock is a warning, not a refusal: the order's times are
/// chain times (DAA), and the local clock enters only the conversion of a wall-clock date and the
/// times shown; refusing would also block cancels.
pub fn clock(node: &str) -> Result<Clock, String> {
    let answers =
        crate::wrpc::call_each(node, "getBlockDagInfo", json!({}), NODE_TIMEOUT).map_err(|e| crate::wrpc::node_failure(node, &e))?;
    let daas = answers.iter().map(|p| daa_of(node, p)).collect::<Result<Vec<_>, _>>()?;
    let (lo, hi) = (daas.iter().copied().min().unwrap_or(0), daas.iter().copied().max().unwrap_or(0));
    if hi - lo > CLOCK_MARGIN_DAA {
        return Err(format!(
            "the two nodes disagree about the chain's time (DAA {lo} against {hi}, more than {CLOCK_MARGIN_DAA} apart): nothing \
             was planned; try again, or name one node you trust with --node [NODES_DISAGREE_ON_TIME]"
        ));
    }
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let median = answers.iter().filter_map(|p| p.get("pastMedianTime").and_then(Value::as_u64)).map(|ms| (ms / 1000) as i64).max();
    if let Some(m) = median.filter(|m| *m > 0 && (unix - m).abs() > WALL_CLOCK_SKEW_SECS) {
        eprintln!(
            "warning: this computer's clock is {} s {} the chain's median time: a date typed as a wall-clock time converts with it",
            (unix - m).abs(),
            if unix > m { "ahead of" } else { "behind" }
        );
    }
    Ok(Clock { daa: lo, unix, rate_milli: 10_000, disputed: false })
}

/// Most seconds the indexer's verified present runs ahead of its cursor: kobd's
/// `indexer::reads::PRESENT_AHEAD_MAX_SECS` (90 s), the same bound as the web's witness.
pub const PRESENT_AHEAD_MAX_SECS: i64 = 90;

/// The indexer's verified present, as kobd's `indexer::reads::present_daa` computes it: its cursor
/// DAA (verified) advanced by the local wall clock since the cursor block's verified header time at
/// the block rate, at most [`PRESENT_AHEAD_MAX_SECS`] ahead and never behind. `None` without a
/// cursor or without the header time (an older kobd): then there is no witness.
pub fn verified_present(cursor_daa: i64, cursor_time_ms: Option<i64>, now_ms: i64) -> Option<i64> {
    let t = cursor_time_ms?;
    if cursor_daa <= 0 {
        return None;
    }
    let ahead = now_ms.saturating_sub(t).max(0).saturating_mul(DAA_PER_SEC) / 1_000;
    Some(cursor_daa.saturating_add(ahead.min(PRESENT_AHEAD_MAX_SECS * DAA_PER_SEC)))
}

/// The indexer as a third witness of the chain's time (finding R9FC-1): its VERIFIED present
/// ([`verified_present`] of `/v1/health` `cursor_daa` and `cursor_time_unix_ms`), never its
/// node's claim (`node_daa`, `lag_daa`). A present further than [`INDEXER_CLOCK_MARGIN_DAA`] from
/// it marks the clock `disputed`: a timed order is refused, a cancel never is. No answer, no cursor
/// or no cursor time (an older kobd) is no witness.
pub fn indexer_witness(indexer: &str, clock: Clock) -> Clock {
    witnessed(indexer_health(indexer).as_ref(), clock)
}

/// The indexer's `/v1/health`, or `None` when it does not answer.
pub fn indexer_health(indexer: &str) -> Option<Value> {
    http::get_ok(indexer, "/v1/health", INDEXER_TIMEOUT).ok()
}

/// The minimum order value that `/v1/health` reports (`min_order_value_sompi`, sompi as a decimal
/// string or a number), else the default, as the web ticket's `minOrderValueOf`.
pub fn min_order_value_of(health: Option<&Value>) -> MinOrderValue {
    let v = health.and_then(|h| h.get("min_order_value_sompi"));
    let reported = match v {
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s.parse::<i64>().ok(),
        Some(Value::Number(n)) => n.as_i64().filter(|n| *n >= 0),
        _ => None,
    };
    match reported {
        Some(sompi) => MinOrderValue { sompi, from_indexer: true },
        None => MinOrderValue::default(),
    }
}

/// [`indexer_witness`] of a `/v1/health` already read (`None`: the indexer did not answer).
pub fn witnessed(health: Option<&Value>, clock: Clock) -> Clock {
    let Some(h) = health else { return clock };
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let Some(seen) = h
        .get("cursor_daa")
        .and_then(Value::as_i64)
        .and_then(|c| verified_present(c, h.get("cursor_time_unix_ms").and_then(Value::as_i64), now_ms))
    else {
        return clock;
    };
    Clock { disputed: clock.disputed || (seen - clock.daa).abs() > INDEXER_CLOCK_MARGIN_DAA, ..clock }
}

/// The plain KAS UTXOs of the maker.
pub fn funding(node: &str, network: &str, maker: &[u8; 32]) -> Result<Vec<KeyUtxo>, String> {
    maker_funding(node, network, maker)
}

/// The token list, from the registry and the indexer.
///
/// The registry is `--registry`, else the embedded one when its network matches.
pub fn token_lists(
    registry: Option<&std::path::Path>,
    network: &str,
    indexer: Option<&str>,
) -> Result<(Vec<market::TokenFacts>, Vec<market::TokenFacts>), String> {
    let reg = match registry {
        Some(p) => {
            market::registry_tokens(&std::fs::read_to_string(p).map_err(|e| format!("cannot read {}: {e}", p.display()))?, network)
                .map_err(|e| format!("{}: {e}", p.display()))?
        }
        None => {
            let r = kob_protocol::registry::DEFAULT_REGISTRY_JSON;
            let net = serde_json::from_str::<Value>(r).ok().and_then(|v| v.get("network").and_then(Value::as_str).map(str::to_owned));
            if net.as_deref() == Some(network) {
                market::registry_tokens(r, network)?
            } else {
                vec![]
            }
        }
    };
    let idx = match indexer {
        Some(u) => market::indexer_tokens(&http::get_ok(u, "/v1/tokens", INDEXER_TIMEOUT)?)?,
        None => vec![],
    };
    Ok((reg, idx))
}

/// The KCC-23 declaration of `cov`, see section 4 of `docs/spec/token-metadata.md`.
///
/// It is the launch proof that the indexer serves (`GET /v1/tokens/{id}/declaration`), verified
/// against the covenant id with [`market::declared_from_proof`]. A 404 means no declaration, for
/// a token created before KCC-23 or an indexer without the route. A proof that does not verify,
/// or that names another covenant id, is refused.
pub fn declaration(indexer: &str, cov: &[u8; 32]) -> Result<Option<market::Declared>, String> {
    let path = format!("/v1/tokens/{}/declaration", to_hex(cov));
    match http::get(indexer, &path, INDEXER_TIMEOUT)? {
        (200, v) => market::declared_from_proof(cov, &v).map(Some).map_err(|e| format!("indexer {}{path}: {e}", http::shown(indexer))),
        (404, _) => Ok(None),
        (status, v) => {
            let msg = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("");
            Err(format!("indexer {}{path}: HTTP {status} {msg}", http::shown(indexer)))
        }
    }
}

/// The token program of `cov` that the own token UTXOs of the key prove.
///
/// It is for a token that no list names, such as a declared token without orders. The candidates
/// are:
/// - The UTXOs that the indexer lists (`GET /v1/token-utxos`) under the program it proved.
/// - The record of this machine of the own outputs of the key, see [`crate::recent`]. It covers a
///   token created here, tried under every program of its family.
///
/// Each candidate is confirmed on the node: the script of its state under the program, at that
/// outpoint, carrying the covenant id. The result is `None` when none is confirmed, and an error
/// when the confirmed UTXOs name more than one program, or when the indexer's list did not end.
pub fn held_program(indexer: &str, node: &str, network: &str, cov: &[u8; 32], owner: &[u8; 32]) -> Result<Option<TemplateId>, String> {
    held_program_from(Some(indexer), node, network, cov, owner)
}

/// [`held_program`] with the indexer optional.
///
/// Without one, only the record of this machine of the own outputs of the key names the
/// candidates.
pub fn held_program_from(
    indexer: Option<&str>,
    node: &str,
    network: &str,
    cov: &[u8; 32],
    owner: &[u8; 32],
) -> Result<Option<TemplateId>, String> {
    let items = match indexer {
        // the program shows in any unit read; a cut list still names it
        Some(indexer) => owner_token_items(indexer, owner, cov)?.0,
        None => vec![],
    };
    let mut cands: Vec<(TemplateId, TokenState, [u8; 32], u32)> = vec![];
    for it in items {
        if it.get("spent").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let program = it.get("program").and_then(Value::as_str).and_then(TemplateId::from_name).filter(|p| p.is_token());
        let state = it.get("state").and_then(|s| serde_json::from_value::<TokenState>(s.clone()).ok());
        let txid = it.get("txid").and_then(Value::as_str).and_then(kob_protocol::registry::parse_hex32);
        let index = it.get("index").and_then(Value::as_u64).and_then(|i| u32::try_from(i).ok());
        if let (Some(p), Some(st), Some(txid), Some(index)) = (program, state, txid, index) {
            cands.push((p, st, txid, index));
        }
    }
    for (st, txid, index) in crate::recent::candidates(network, owner, cov) {
        for p in TemplateId::TOKEN_PROGRAMS.into_iter().filter(|p| p.family() == st.family()) {
            cands.push((p, st.clone(), txid, index));
        }
    }
    cands.retain(|(p, st, _, _)| st.is_holder(*p) && st.owner() == *owner);
    if cands.is_empty() {
        return Ok(None);
    }
    let spks: Vec<_> = cands.iter().map(|(p, st, _, _)| st.spk_with(token_template(*p))).collect();
    let at = lookup(node, network, &spks)?;
    let mut programs: std::collections::BTreeSet<TemplateId> = std::collections::BTreeSet::new();
    for ((p, _, txid, index), spk) in cands.iter().zip(&spks) {
        let found = at
            .get(&spk_bytes(spk))
            .is_some_and(|v| v.iter().any(|u| u.txid == *txid && u.index == *index && u.covenant_id == Some(*cov)));
        if found {
            programs.insert(*p);
        }
    }
    match programs.len() {
        0 => Ok(None),
        1 => Ok(programs.pop_first()),
        _ => Err(format!(
            "{}: your token UTXOs of it (checked on the node) are of {} token programs: refused",
            to_hex(cov),
            programs.len()
        )),
    }
}

/// Whether `c` has the form of a holdings cursor, `<block>:<64 hex>:<index>`.
fn holding_cursor_ok(c: &str) -> bool {
    let mut it = c.splitn(3, ':');
    let (Some(b), Some(t), Some(i)) = (it.next(), it.next(), it.next()) else { return false };
    let num = |x: &str| !x.is_empty() && x.len() <= 20 && x.bytes().all(|d| d.is_ascii_digit() || d == b'-');
    num(b) && num(i) && t.len() == 64 && t.bytes().all(|d| d.is_ascii_hexdigit())
}

/// Most pages of `GET /v1/token-utxos?owner=&token=` one listing follows.
const OWNER_TOKEN_PAGES: usize = 50;

// The holdings lists that were cut in this run: (token, why). An outsider can lengthen a list by
// sending dust, so a cut list degrades (what was read is used, every unit confirmed on the node)
// and is said once, never an error (finding R9T-1). `flow::finish` turns them into a warning.
thread_local! {
    static CUT_LISTS: std::cell::RefCell<Vec<([u8; 32], String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The holdings lists cut since the last call, emptied.
pub fn take_cut_lists() -> Vec<([u8; 32], String)> {
    CUT_LISTS.with(|v| std::mem::take(&mut *v.borrow_mut()))
}

/// The indexer's token UTXOs of `owner` and the token `cov`, following `next_cursor` to its end.
///
/// A page may be short or empty and still carry a cursor: the indexer reads a bounded number of
/// the owner's rows of every token per page. A list that has not ended after
/// [`OWNER_TOKEN_PAGES`] pages, or whose cursor is malformed or repeats, is cut: what was read is
/// returned with the reason (the indexer lists oldest first, so the units read are the oldest).
fn owner_token_items(indexer: &str, owner: &[u8; 32], cov: &[u8; 32]) -> Result<(Vec<Value>, Option<String>), String> {
    let base = format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(owner), to_hex(cov));
    let mut items = vec![];
    let mut cursor: Option<String> = None;
    for _ in 0..OWNER_TOKEN_PAGES {
        let path = match &cursor {
            Some(c) => format!("{base}&cursor={c}"),
            None => base.clone(),
        };
        let page = http::get_ok(indexer, &path, INDEXER_TIMEOUT)?;
        items.extend(page.get("items").and_then(Value::as_array).cloned().unwrap_or_default());
        match page.get("next_cursor").and_then(Value::as_str) {
            // A holdings cursor is `<block>:<txid hex>:<index>`; anything else would put the indexer's
            // text into the request.
            Some(c) if !holding_cursor_ok(c) => return Ok((items, Some("the indexer sent a malformed cursor".into()))),
            Some(c) if Some(c) != cursor.as_deref() => cursor = Some(c.to_string()),
            Some(_) => return Ok((items, Some("the indexer's list does not advance".into()))),
            None => return Ok((items, None)),
        }
    }
    Ok((items, Some(format!("the list did not end after {OWNER_TOKEN_PAGES} pages"))))
}

fn i64_of(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// The token UTXOs of the maker for `m`, each confirmed on the node.
///
/// They are listed by the indexer (`GET /v1/token-utxos`) or by the record of the own recent
/// transactions of the key, see [`crate::recent`]. The record has outputs that the indexer may
/// not have seen yet.
pub fn token_utxos(indexer: &str, node: &str, network: &str, m: &TokenMarket, owner: &[u8; 32]) -> Result<Vec<TokenUtxo>, String> {
    token_utxos_from(Some(indexer), node, network, m, owner)
}

/// [`token_utxos`] with the indexer optional.
///
/// Without one, only the record of the own recent transactions of the key names the candidates,
/// and each is still confirmed on the node.
pub fn token_utxos_from(
    indexer: Option<&str>,
    node: &str,
    network: &str,
    m: &TokenMarket,
    owner: &[u8; 32],
) -> Result<Vec<TokenUtxo>, String> {
    let items = match indexer {
        Some(indexer) => {
            let (items, cut) = owner_token_items(indexer, owner, &m.cov)?;
            if let Some(why) = cut {
                CUT_LISTS.with(|v| v.borrow_mut().push((m.cov, why)));
            }
            items
        }
        None => vec![],
    };
    let tt = token_template(m.program);
    let mut cands: Vec<(TokenState, [u8; 32], u32)> = vec![];
    for it in items {
        if it.get("spent").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(st) = it.get("state").and_then(|s| serde_json::from_value::<TokenState>(s.clone()).ok()) else { continue };
        if st.family() != m.family || !st.is_holder(m.program) || st.owner() != *owner {
            continue;
        }
        let (Some(txid), Some(index)) = (
            it.get("txid").and_then(Value::as_str).and_then(kob_protocol::registry::parse_hex32),
            it.get("index").and_then(Value::as_u64),
        ) else {
            continue;
        };
        cands.push((st, txid, index as u32));
    }
    // The own outputs of the key that the indexer has not seen yet, such as the token change of a
    // transaction just sent. They are candidates like those of the indexer, confirmed on the node
    // below.
    for (st, txid, index) in crate::recent::candidates(network, owner, &m.cov) {
        if st.family() == m.family
            && st.is_holder(m.program)
            && st.owner() == *owner
            && !cands.iter().any(|c| c.1 == txid && c.2 == index)
        {
            cands.push((st, txid, index));
        }
    }
    let spks: Vec<_> = cands.iter().map(|c| c.0.spk_with(tt)).collect();
    let at = lookup(node, network, &spks)?;
    let mut out = vec![];
    for ((st, txid, index), spk) in cands.into_iter().zip(spks) {
        let found = at
            .get(&spk_bytes(&spk))
            .and_then(|v| v.iter().find(|u| u.txid == txid && u.index == index && u.covenant_id == Some(m.cov)));
        if let Some(u) = found {
            out.push(TokenUtxo { utxo: utxo_of(u), state: st });
        }
    }
    Ok(out)
}

/// The standard scale of the listed orders of `cov`, or `None` without orders.
///
/// It comes from `market::standard_scale` of the per-order book. It gives the decimals of a token
/// without a registry entry.
pub fn order_scale(indexer: &str, cov: &[u8; 32]) -> Result<Option<i64>, String> {
    let v = http::get_ok(indexer, &format!("/v1/books/{}?depth=100&aggregate=false", to_hex(cov)), INDEXER_TIMEOUT)?;
    Ok(market::standard_scale(&v))
}

/// The KAS book of `m`, as per-order rows. Orders of another scale are not part of it.
pub fn book(indexer: &str, m: &TokenMarket) -> Result<Book, String> {
    let v = http::get_ok(indexer, &format!("/v1/books/{}?depth=100&aggregate=false", to_hex(&m.cov)), INDEXER_TIMEOUT)?;
    Ok(book_from_indexer(m.scale, &v))
}

/// The indexer book view, per order or aggregated, as the book of the planners (`bookFromIndexer`).
pub fn book_from_indexer(scale: i64, v: &Value) -> Book {
    let side = |rows: Option<&Vec<Value>>| -> (Vec<Level>, Option<Vec<BookOrder>>) {
        let rows = rows.cloned().unwrap_or_default();
        let same = |r: &Value| r.get("scale").and_then(Value::as_i64).is_none_or(|s| s == scale);
        if rows.iter().all(|r| r.get("covenant_id").is_some()) && !rows.is_empty() {
            let mut orders = vec![];
            for r in rows.iter().filter(|r| same(r)) {
                // the price now (`quote`) of an auction, not its start
                let Some(price) = i64_of(r.get("quote")).or_else(|| i64_of(r.get("price"))) else { continue };
                orders.push(BookOrder {
                    price,
                    amount: i64_of(r.get("amount_left")).unwrap_or(1),
                    tip: i64_of(r.get("tip")).unwrap_or(0),
                    min_fill: i64_of(r.get("min_fill")),
                });
            }
            let mut levels: Vec<Level> = vec![];
            for o in &orders {
                match levels.last_mut() {
                    Some(l) if l.price == o.price => {
                        l.amount = l.amount.saturating_add(o.amount);
                        l.orders = l.orders.saturating_add(1);
                    }
                    _ => levels.push(Level { price: o.price, amount: o.amount, orders: 1, tip: 0 }),
                }
            }
            (levels, Some(orders))
        } else {
            let mut levels: Vec<Level> = vec![];
            for r in rows.iter().filter(|r| same(r)) {
                let (Some(price), amount) = (i64_of(r.get("price")), i64_of(r.get("amount")).unwrap_or(0)) else { continue };
                let n = r.get("orders").and_then(Value::as_i64).unwrap_or(1);
                match levels.iter_mut().find(|l| l.price == price) {
                    Some(l) => {
                        l.amount = l.amount.saturating_add(amount);
                        l.orders = l.orders.saturating_add(n);
                    }
                    None => levels.push(Level { price, amount, orders: n, tip: 0 }),
                }
            }
            (levels, if rows.is_empty() { Some(vec![]) } else { None })
        }
    };
    let (asks, ask_orders) = side(v.get("asks").and_then(Value::as_array));
    let (bids, bid_orders) = side(v.get("bids").and_then(Value::as_array));
    Book { asks, bids, ask_orders, bid_orders }
}

/// Most pages [`active_orders`] reads before it gives up and calls the list incomplete.
const ACTIVE_PAGES_MAX: usize = 200;

/// Whether an order-list cursor has the form the indexer gives: `<genesis block>:<64 hex covenant id>`.
pub(crate) fn order_cursor_ok(c: &str) -> bool {
    c.split_once(':').is_some_and(|(b, id)| {
        !b.is_empty() && b.bytes().all(|x| x.is_ascii_digit()) && id.len() == 64 && id.bytes().all(|x| x.is_ascii_hexdigit())
    })
}

/// The live orders (`status=active`) of `maker` under `token`, following the cursor to the end: a page may stop short
/// of `limit` and still carry a cursor (a status read in history order is bounded per call). It ends with the whole
/// list or an error, never a cut list taken as whole: past [`ACTIVE_PAGES_MAX`] pages, on a malformed or
/// repeated cursor, it says the list is incomplete, and the caller raises its own-orders guard.
fn active_orders(indexer: &str, maker: &[u8; 32], token: &[u8; 32]) -> Result<Vec<Value>, String> {
    let mut out = vec![];
    let mut cursor: Option<String> = None;
    for _ in 0..ACTIVE_PAGES_MAX {
        let mut path = format!("/v1/orders?maker={}&token={}&status=active&limit=200", to_hex(maker), to_hex(token));
        if let Some(c) = &cursor {
            path.push_str(&format!("&cursor={c}"));
        }
        let v = http::get_ok(indexer, &path, INDEXER_TIMEOUT)?;
        out.extend(v.get("items").and_then(Value::as_array).cloned().unwrap_or_default());
        match v.get("next_cursor").and_then(Value::as_str) {
            Some(c) if !c.is_empty() => {
                if !order_cursor_ok(c) || cursor.as_deref() == Some(c) {
                    return Err(format!("the indexer's live-order list is incomplete: a bad cursor {c:?}"));
                }
                cursor = Some(c.to_string());
            }
            _ => return Ok(out),
        }
    }
    Err(format!("the indexer's live-order list is incomplete: more than {ACTIVE_PAGES_MAX} pages"))
}

/// The live orders of the maker for `m` in its KAS book, for self-trade prevention.
///
/// Pair orders and unpriced stops are left out.
pub fn own_orders(indexer: &str, m: &TokenMarket, maker: &[u8; 32]) -> Result<Vec<OwnOrder>, String> {
    let mut out = vec![];
    for o in active_orders(indexer, maker, &m.cov)? {
        let status = o.get("status").and_then(Value::as_str).unwrap_or("");
        if !(status == "open" || status == "partial") || o.get("pair").is_some_and(|p| !p.is_null()) {
            continue;
        }
        if o.get("token").and_then(Value::as_str).and_then(kob_protocol::registry::parse_hex32) != Some(m.cov) {
            continue;
        }
        if o.get("scale").and_then(Value::as_i64).is_some_and(|s| s != m.scale) {
            continue;
        }
        let Some(price) = i64_of(o.get("quote")).or_else(|| i64_of(o.get("price"))) else { continue };
        let Some(cov) = o.get("covenant_id").and_then(Value::as_str).and_then(kob_protocol::registry::parse_hex32) else { continue };
        out.push(OwnOrder {
            cov,
            side: if o.get("side").and_then(Value::as_i64) == Some(1) { Side::Sell } else { Side::Buy },
            price,
            tip: i64_of(o.get("tip")).unwrap_or(0),
            amount_left: i64_of(o.get("amount_left")).or_else(|| i64_of(o.get("initial_amount"))).unwrap_or(0),
            active: !o.get("expired").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    Ok(out)
}

/// The price of the newest KAS trade of `m`, per whole token of its scale.
pub fn last_fill(indexer: &str, m: &TokenMarket) -> Result<Option<i64>, String> {
    let v = http::get_ok(indexer, &format!("/v1/trades/{}?limit=1", to_hex(&m.cov)), INDEXER_TIMEOUT)?;
    let basis = i64_of(v.get("price_basis")).filter(|b| *b > 0);
    let price = v.get("items").and_then(Value::as_array).and_then(|a| a.first()).and_then(|t| i64_of(t.get("price")));
    Ok(match (price, basis) {
        (Some(p), Some(b)) => Some((p as i128 * m.scale as i128 / b as i128) as i64),
        _ => None,
    })
}

/// A KAS reference price of `m` that a far-off quote cannot move (`firmReferencePrice`).
///
/// It is the bid at which the bids add up to 10 KAS. It is midpointed with the best ask when
/// that ask is at least the bid and at most twice the bid.
pub fn firm_reference(b: &Book, scale: i64) -> Option<i64> {
    let mut value = 0i128;
    let mut bid = None;
    for l in &b.bids {
        value = value.saturating_add(l.amount as i128 * l.price as i128 / scale as i128);
        if value >= 1_000_000_000 {
            bid = Some(l.price);
            break;
        }
    }
    let bid = bid.filter(|x| *x > 0)?;
    match b.asks.first() {
        Some(a) if a.price >= bid && a.price as i128 <= 2 * bid as i128 => Some(((a.price as i128 + bid as i128) / 2) as i64),
        _ => Some(bid),
    }
}

/// The pair book of A/B as a book in B per whole A, as `pairBookToBookView` makes it.
///
/// Asks are rounded up and bids down.
pub fn pair_book(indexer: &str, a: &TokenMarket, b: &TokenMarket) -> Result<Book, String> {
    let v = http::get_ok(indexer, &format!("/v1/pairs/{}/{}/book?depth=100", to_hex(&a.cov), to_hex(&b.cov)), INDEXER_TIMEOUT)?;
    Ok(pair_book_from(&v, a.scale))
}

/// [`pair_book`] from its JSON.
pub fn pair_book_from(v: &Value, scale_a: i64) -> Book {
    let side = |rows: Option<&Vec<Value>>, up: bool| -> Vec<Level> {
        let mut out: Vec<Level> = vec![];
        for l in rows.cloned().unwrap_or_default() {
            let (Some(num), Some(den), Some(amount)) = (
                l.get("price_num").and_then(Value::as_str).and_then(|s| s.parse::<i128>().ok()),
                l.get("price_den").and_then(Value::as_str).and_then(|s| s.parse::<i128>().ok()),
                l.get("amount").and_then(Value::as_str).and_then(|s| s.parse::<i64>().ok()),
            ) else {
                continue;
            };
            if den <= 0 || amount <= 0 {
                continue;
            }
            // These are numbers of the indexer, and an overflow drops the level.
            let Some(n) = num.checked_mul(scale_a as i128) else { continue };
            let Some(price) = (if up { n.checked_add(den - 1).map(|x| x / den) } else { Some(n / den) }) else { continue };
            let Ok(price) = i64::try_from(price) else { continue };
            if price <= 0 {
                continue;
            }
            let orders = l.get("orders").and_then(Value::as_i64).filter(|o| *o > 0).unwrap_or(1);
            match out.last_mut() {
                Some(x) if x.price == price => {
                    x.amount = x.amount.saturating_add(amount);
                    x.orders = x.orders.saturating_add(orders);
                }
                _ => out.push(Level { price, amount, orders, tip: 0 }),
            }
        }
        if up {
            out.sort_by_key(|l| l.price);
        } else {
            out.sort_by_key(|l| std::cmp::Reverse(l.price));
        }
        out
    };
    Book {
        asks: side(v.get("asks").and_then(Value::as_array), true),
        bids: side(v.get("bids").and_then(Value::as_array), false),
        ..Default::default()
    }
}

/// The live pair orders of the maker for A/B.
pub fn own_pair_orders(indexer: &str, a: &TokenMarket, b: &TokenMarket, maker: &[u8; 32]) -> Result<Vec<OwnOrder>, String> {
    let mut out = vec![];
    for o in active_orders(indexer, maker, &a.cov)? {
        let Some(p) = o.get("pair").filter(|p| !p.is_null()) else { continue };
        let status = o.get("status").and_then(Value::as_str).unwrap_or("");
        let h = |k: &str| p.get(k).and_then(Value::as_str).and_then(kob_protocol::registry::parse_hex32);
        if !(status == "open" || status == "partial") || h("base") != Some(a.cov) || h("quote") != Some(b.cov) {
            continue;
        }
        let Some(price) = i64_of(p.get("quote_now")).or_else(|| i64_of(p.get("price"))).filter(|x| *x > 0) else { continue };
        let Some(cov) = o.get("covenant_id").and_then(Value::as_str).and_then(kob_protocol::registry::parse_hex32) else { continue };
        out.push(OwnOrder {
            cov,
            side: if p.get("side").and_then(Value::as_str) == Some("ask") { Side::Sell } else { Side::Buy },
            price,
            tip: 0,
            amount_left: i64_of(p.get("amount_left")).or_else(|| i64_of(o.get("amount_left"))).unwrap_or(0),
            active: !o.get("expired").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------- a live order

/// A live order confirmed on the node.
///
/// It holds the UTXO and state of the order, its custodies and the strays of its own tokens.
#[derive(Debug, Clone)]
pub struct Live {
    /// The covenant id.
    pub cov: [u8; 32],
    /// The order UTXO.
    pub order: OrderUtxo<AnyState>,
    /// The custody. For a pair order it is the first of its custodies.
    pub custody: Option<TokenUtxo>,
    /// The B prefund of a sell-first pair entry.
    pub prefund: Option<TokenUtxo>,
    /// A mode-1 order's bought-custody (`bought > 0`), confirmed on the node.
    pub bought: Option<TokenUtxo>,
    /// The strays of its own tokens, confirmed on the node, with their extension commitment.
    pub strays: Vec<TokenUtxo>,
    /// The number of strays of other tokens.
    ///
    /// They are left where they are, and only `kob cancel` returns them.
    pub foreign: usize,
    /// Strays the indexer counts but did not list (`strays_total`).
    pub unlisted: usize,
    /// The deadline of a day order, from the placement record as the indexer reports it.
    pub deadline: Option<u64>,
    /// The DAA score of the placement of the order, as the indexer reports it.
    ///
    /// It tells a GTC order from a dated one.
    pub genesis_daa: Option<i64>,
}

impl Live {
    /// The order's state with its token named: an unbound curve takes its custody's token (the
    /// output of its own genesis, which `live_order` confirmed), any other state is as it is.
    pub fn named(&self) -> AnyState {
        match (&self.order.state, self.custody.as_ref().and_then(|k| k.utxo.covenant_id)) {
            (AnyState::KobCurveAsk(c), Some(token)) if c.is_unbound() => {
                AnyState::KobCurveAsk(kob_protocol::state::CurveAskState { token_cov_id: token, ..c.clone() })
            }
            (s, _) => s.clone(),
        }
    }
}

/// The bought-custody a mode-1 order holds: its state, script and token (`None` without one).
pub(crate) fn bought_target(
    state: &AnyState,
    cov: [u8; 32],
) -> Result<Option<(TokenState, kaspa_consensus_core::tx::ScriptPublicKey, [u8; 32])>, String> {
    let Some(amount) = state.bought_custody() else { return Ok(None) };
    let (token, hash, ext) = match state {
        AnyState::KobPair(p) => (p.t_cov_id, p.t_tpl_hash, p.t_ext),
        AnyState::KobCondPair(p) => (p.t_cov_id, p.t_tpl_hash, p.t_ext),
        AnyState::KobBid(b) | AnyState::KobBidKron(b) => (b.token_cov_id, b.token_tpl_hash, b.extension_commitment),
        AnyState::KobCondBid(b) | AnyState::KobCondBidKron(b) => (b.token_cov_id, b.token_tpl_hash, b.extension_commitment),
        _ => return Ok(None),
    };
    let tt = kob_protocol::artifacts::token_template_by_hash(&hash).ok_or("the bought token's program is not supported")?;
    let st = TokenState::custody(tt.family, amount, cov, ext);
    let spk = st.spk_with(tt);
    Ok(Some((st, spk, token)))
}

/// Reads `GET /v1/orders/{id}`, then the order UTXO, its custodies and its strays on the node.
pub fn live_order(indexer: &str, node: &str, network: &str, cov: &[u8; 32]) -> Result<Live, String> {
    let v = http::get_ok(indexer, &format!("/v1/orders/{}", to_hex(cov)), INDEXER_TIMEOUT)?;
    let parsed = inputs::parse(&v, &format!("indexer order {}", to_hex(cov)), network)?;
    let view = parsed.views.into_iter().next().ok_or_else(|| {
        format!(
            "the indexer's view of {} is not usable: {}",
            to_hex(cov),
            parsed.rejected.first().map(|r| crate::text::clean_long(&r.reason, 400)).unwrap_or_default()
        )
    })?;
    if view.covenant_id != *cov {
        return Err("the indexer answered with another order".into());
    }
    let state = view.state.clone().ok_or("the indexer has not proven the order's current state")?;
    let (txid, index, _) = view.current.ok_or("the order has no current UTXO (it has ended)")?;
    if kob_protocol::retired::retired_by_hash(&view.template_hash).is_some() {
        return Err(
            "the order is under an older contract version: it is only cancelled (kob cancel), nothing else is built for it".into()
        );
    }
    let tpl = order_template(&view.template_hash).ok_or("the order's template is not pinned by this build")?;
    let ospk = order_spk(tpl, &state)?;
    // An unbound curve is read under its custody's token, the output of its own genesis; `Live`
    // keeps the state as it is on chain (its amend binds it).
    let named = crate::recover::named_state(&state, Some(txid), view.custody.as_ref())?;
    // The custodies and the own strays.
    let targets = crate::recover::custody_targets(&named, *cov)?;
    let bought_target = bought_target(&named, *cov)?;
    let mut spks = vec![ospk.clone()];
    spks.extend(targets.iter().map(|t| t.1.clone()));
    spks.extend(bought_target.iter().map(|t| t.1.clone()));
    let own_tokens: Vec<[u8; 32]> = match named.pair_tokens() {
        Some(p) => vec![p.a.cov_id, p.b.cov_id],
        None => vec![named.token_cov_id()],
    };
    let program_of = |t: [u8; 32]| -> Option<kob_protocol::artifacts::TemplateId> {
        match named.pair_tokens() {
            Some(p) => {
                let k = if p.a.cov_id == t { p.a } else { p.b };
                kob_protocol::artifacts::token_template_by_hash(&k.tpl_hash).map(|x| x.id)
            }
            None => named.token_tpl_hash().and_then(|h| kob_protocol::artifacts::token_template_by_hash(&h)).map(|x| x.id),
        }
    };
    let mut stray_cands = vec![];
    let mut foreign = 0;
    // The view's custody entries are candidates like its strays: the custody is what the order's
    // state pins, found at its script on the node (finding R8F3c-1), and anything else the order owns is a stray.
    let mut seen_views: Vec<([u8; 32], u32)> = vec![];
    let named_views = view.strays.iter().chain(view.custody.iter()).chain(view.custody_b.iter()).chain(view.bought.iter());
    for s in named_views.filter(|s| !s.spent) {
        if seen_views.contains(&(s.txid, s.index)) {
            continue;
        }
        seen_views.push((s.txid, s.index));
        if !own_tokens.contains(&s.token) {
            foreign += 1;
            continue;
        }
        let Some(program) = program_of(s.token) else { continue };
        if let Ok((st, spk)) = crate::order::stray_script(s, program) {
            if st.owner() == *cov && st.is_covenant_owned() {
                stray_cands.push((s.clone(), st, spk));
            }
        }
    }
    spks.extend(stray_cands.iter().map(|c| c.2.clone()));
    let at: BTreeMap<Vec<u8>, Vec<crate::wrpc::NodeUtxo>> = lookup(node, network, &spks)?;
    let node_order = at
        .get(&spk_bytes(&ospk))
        .and_then(|us| us.iter().find(|u| u.txid == txid && u.index == index && u.covenant_id == Some(*cov)))
        .ok_or("stale view: the node holds no unspent output of the order at its current outpoint")?;
    // Every UTXO at a custody's script holds exactly its state: the first (the view's, when it is
    // one of them) is the custody, the others are twins that go with the strays.
    let mut held = vec![];
    let mut twins: Vec<TokenUtxo> = vec![];
    for (k, (st, spk, token)) in targets.iter().enumerate() {
        let tv = if k == 0 { view.custody.as_ref() } else { view.custody_b.as_ref() };
        let mut all = crate::order::all_at(&at, spk, *token, tv);
        if all.is_empty() {
            return Err(format!(
                "the node holds no custody of exactly the state the order pins ({} base units of {}, extension commitment {}, owned by the order){}",
                st.amount(),
                to_hex(token),
                to_hex(&st.extension()),
                tv.map(|c| format!("; the indexer names {} instead", crate::common::outpoint_str(&c.txid, c.index))).unwrap_or_default()
            ));
        }
        held.push(TokenUtxo { utxo: all.remove(0), state: st.clone() });
        twins.extend(all.into_iter().map(|u| TokenUtxo { utxo: u, state: st.clone() }));
    }
    // The bought-custody: exactly `bought` base units of the order's class, owned by the order, on the node.
    let bought = match &bought_target {
        None => None,
        Some((st, spk, token)) => {
            let mut all = crate::order::all_at(&at, spk, *token, view.bought.as_ref());
            if all.is_empty() {
                return Err("the node holds no bought-custody of exactly the order's `bought` (it holds bought tokens)".into());
            }
            let b = TokenUtxo { utxo: all.remove(0), state: st.clone() };
            twins.extend(all.into_iter().map(|u| TokenUtxo { utxo: u, state: st.clone() }));
            Some(b)
        }
    };
    let taken: Vec<([u8; 32], u32)> =
        held.iter().chain(bought.iter()).chain(twins.iter()).map(|t| (t.utxo.transaction_id, t.utxo.index)).collect();
    let mut strays = twins;
    for (s, st, spk) in stray_cands {
        if taken.contains(&(s.txid, s.index)) {
            continue;
        }
        if let Some(u) = crate::order::on_node(&at, &spk, &s) {
            strays.push(TokenUtxo { utxo: u, state: st });
        }
    }
    crate::order::check_input_values(&view, held.iter().chain(bought.iter()).chain(strays.iter()))?;
    let mut held = held.into_iter();
    Ok(Live {
        cov: *cov,
        order: OrderUtxo { utxo: utxo_of(node_order), state },
        custody: held.next(),
        prefund: held.next(),
        bought,
        strays,
        foreign,
        unlisted: view.strays_total.map_or(0, |n| n.saturating_sub(view.strays.len())),
        deadline: v.get("deadline").and_then(Value::as_u64),
        genesis_daa: v.get("genesis").and_then(|g| i64_of(g.get("daa"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The third time witness is the indexer's verified present, as kobd computes it (`present_daa`): cursor plus the
    /// wall clock since its header time, capped 90 s ahead, never behind; no header time (an older kobd) is no witness.
    #[test]
    fn the_witness_is_the_verified_present() {
        assert_eq!(verified_present(1_000, Some(10_000), 15_000), Some(1_050));
        assert_eq!(verified_present(1_000, Some(10_000), 10_000 + 3_600_000), Some(1_000 + 900));
        assert_eq!(verified_present(1_000, Some(20_000), 10_000), Some(1_000));
        assert_eq!(verified_present(1_000, None, 15_000), None);
        assert_eq!(verified_present(0, Some(1), 15_000), None);
    }

    /// The owner's list of one token follows `next_cursor` through short and empty pages to its end; a list
    /// that does not advance is cut: what was read is kept, with the reason (never "nothing held", never an error) (finding R9T-1).
    #[test]
    fn the_owners_token_list_follows_the_cursor() {
        let (owner, cov) = ([0x11u8; 32], [0x22u8; 32]);
        let base = format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(&owner), to_hex(&cov));
        let past = format!("5:{}:{}", "ff".repeat(32), i64::MAX);
        let mut routes = BTreeMap::new();
        routes.insert(base.clone(), json!({"items": [], "next_cursor": past}));
        routes.insert(format!("{base}&cursor={past}"), json!({"items": [{"txid": "ab"}], "next_cursor": null}));
        let (url, _) = http::mock::start(routes);
        assert_eq!(owner_token_items(&url, &owner, &cov).unwrap(), (vec![json!({"txid": "ab"})], None));
        let mut routes = BTreeMap::new();
        routes.insert(base.clone(), json!({"items": [], "next_cursor": past}));
        routes.insert(format!("{base}&cursor={past}"), json!({"items": [], "next_cursor": past}));
        let (url, _) = http::mock::start(routes);
        // a list that does not advance is cut, not an error (finding R9T-1): what was read is kept, with the reason
        let (items, cut) = owner_token_items(&url, &owner, &cov).unwrap();
        assert!(items.is_empty() && cut.is_some_and(|w| w.contains("does not advance")));
    }

    /// The live-order list follows the cursor through short and empty pages to its end; a cursor that repeats or
    /// is malformed makes it incomplete (an error, so the own-orders guard is raised), never a cut list taken as whole.
    #[test]
    fn the_live_order_list_is_whole_or_an_error() {
        let (maker, cov) = ([0x11u8; 32], [0x22u8; 32]);
        let base = format!("/v1/orders?maker={}&token={}&status=active&limit=200", to_hex(&maker), to_hex(&cov));
        let c1 = format!("7:{}", "ab".repeat(32));
        let mut routes = BTreeMap::new();
        routes.insert(base.clone(), json!({"items": [], "next_cursor": c1}));
        routes.insert(format!("{base}&cursor={c1}"), json!({"items": [{"covenant_id": "x"}], "next_cursor": null}));
        let (url, _) = http::mock::start(routes);
        assert_eq!(active_orders(&url, &maker, &cov).unwrap().len(), 1);
        for bad in [c1.clone(), "7:zz".to_string()] {
            let mut routes = BTreeMap::new();
            routes.insert(base.clone(), json!({"items": [], "next_cursor": c1}));
            routes.insert(format!("{base}&cursor={c1}"), json!({"items": [], "next_cursor": bad}));
            let (url, _) = http::mock::start(routes);
            assert!(active_orders(&url, &maker, &cov).unwrap_err().contains("incomplete"), "{bad}");
        }
        assert!(order_cursor_ok(&c1) && !order_cursor_ok("x:ab") && !order_cursor_ok(&format!("7:{}&a=b", "ab".repeat(31))));
    }
}
