//! Equivalence tests for the read paths that start from the live set or an index in page order.
//!
//! The paths return exactly what the history-wide queries they replaced returned: rows, order,
//! pages and cursors. The tests use random stores, every filter and every page.

use super::*;
use crate::indexer::db::open_memory;
use crate::indexer::ids::intern;
use rusqlite::params;

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 17
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn pick<T: Clone>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize].clone()
    }
    fn bytes(&mut self) -> Vec<u8> {
        (0..32).map(|_| self.next() as u8).collect()
    }
}

const STATUSES: [&str; 7] = ["open", "partial", "filled", "cancelled", "refunded", "killed", "closed"];

fn tok(n: u8) -> Vec<u8> {
    vec![n; 32]
}

/// A random store of `n` orders, with ties and stale rows on purpose.
///
/// It covers:
/// - Tokens 1..=3, with pair orders that quote 1 or 2 and some of A / A.
/// - Makers 1..=3, empty and none.
/// - Ties of genesis blocks.
/// - Every status. `open` and `partial` match the current UTXO set exactly, or are sometimes spent
///   (a stale state).
/// - Custody rows: none, one, two, or the wrong amount.
/// - Frozen flags, and token identities and holdings with ties of created blocks.
pub(super) fn store(seed: u64, n: usize) -> Connection {
    let conn = open_memory("testnet-10").unwrap();
    let mut r = Rng(seed);
    let contracts = ["KobAsk", "KobBid", "KobAskKron", "KobCondAsk", "KobIfdBid", "KobPair"];
    let makers: Vec<Option<Vec<u8>>> = vec![Some(vec![1; 32]), Some(vec![2; 32]), Some(vec![3; 32]), Some(vec![]), None];
    // The blob columns of an order are ids of `ids`.
    let id = |v: Option<Vec<u8>>| v.map(|v| intern(&conn, &v).unwrap());
    for _ in 0..n {
        let cov = r.bytes();
        let contract = r.pick(&contracts);
        let token: Option<Vec<u8>> = r.pick(&[Some(tok(1)), Some(tok(2)), Some(tok(3)), None]);
        let quote: Option<Vec<u8>> = if r.below(3) == 0 { r.pick(&[Some(tok(1)), Some(tok(2)), token.clone()]) } else { None };
        let side = 1 + r.below(2) as i64;
        let price = r.below(50) as i64 + 1;
        let price = r.pick(&[Some(price), None]);
        let (genesis_out_block, genesis_daa) = (r.below(12) as i64, r.below(1000) as i64);
        let listed = (r.below(4) != 0) as i64;
        // The template the order was indexed under. It is the one this build pins for its contract,
        // or else another one, as in a database indexed by an older build. Every read leaves out
        // the other one.
        let pinned = TemplateId::from_name(contract).map(kob_protocol::artifacts::pinned_hash).unwrap();
        let template = if r.below(6) == 0 { vec![9u8; 32] } else { pinned.to_vec() };
        conn.execute(
            "INSERT INTO orders (covenant_id, contract, template_id, family, side, maker_id, token_id, token_tpl_id, scale, price, \
             tif, expiry_daa, active_from, in_book, deadline, genesis_state, genesis_txid, genesis_out, genesis_block, genesis_daa, \
             listed, origin, quote_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,0,?18,?19,?20,'chain',?21)",
            params![
                cov,
                contract,
                intern(&conn, &template).unwrap(),
                r.pick(&[1i64, 2]),
                side,
                id(r.pick(&makers)),
                id(token),
                id(r.pick(&[Some(vec![7u8; 32]), Some(vec![8u8; 32]), None])),
                r.pick(&[Some(1i64), Some(100), Some(1000), None]),
                price,
                r.pick(&[Some(0i64), Some(1), None]),
                r.pick(&[None, Some(500i64), Some(5_000)]),
                r.pick(&[None, Some(0i64), Some(4_000)]),
                (r.below(3) != 0) as i64,
                r.pick(&[None, Some(10i64), Some(i64::MAX)]),
                vec![0u8; 8],
                r.bytes(),
                genesis_out_block,
                genesis_daa,
                listed,
                id(quote),
            ],
        )
        .unwrap();
        if r.below(10) == 0 {
            continue; // no state row
        }
        let status = r.pick(&STATUSES);
        let live = status == "open" || status == "partial";
        let remaining: Option<i64> = r.pick(&[None, Some(0), Some(10), Some(25)]);
        let (txid, idx) = (r.bytes(), r.below(3) as i64);
        conn.execute(
            "INSERT OR REPLACE INTO order_state (order_id, status, filled_amount, remaining_amount, amount_exact, cur_txid, cur_idx, \
             cur_value, state_known, last_block, last_daa) VALUES ((SELECT id FROM orders WHERE covenant_id = ?1),?2,0,?3,?4,?5,?6,1000,?7,1,?8)",
            params![
                cov,
                status,
                remaining,
                r.below(2) as i64,
                live.then(|| txid.clone()),
                live.then_some(idx),
                (r.below(5) != 0) as i64,
                r.below(1000) as i64
            ],
        )
        .unwrap();
        if live {
            // The current UTXO's row: unspent, spent (a stale state) or not stored.
            if r.below(10) != 0 {
                conn.execute(
                    "INSERT INTO order_utxos (txid, idx, order_id, value, spk, state, created_block, created_daa, spent_block) \
                     VALUES (?1,?2,(SELECT id FROM orders WHERE covenant_id = ?3),1000,x'00',?4,1,?5,?6)",
                    params![
                        txid,
                        idx,
                        cov,
                        r.pick(&[Some(vec![1u8; 4]), None]),
                        r.below(1000) as i64,
                        if r.below(8) == 0 { Some(2i64) } else { None }
                    ],
                )
                .unwrap();
            }
            if r.below(10) == 0 {
                conn.execute("INSERT INTO order_flags VALUES (?1,?2,?3,'frozen',1)", params![cov, txid, idx]).unwrap();
            }
            // Custody: none, one (right or wrong amount), two.
            for _ in 0..r.pick(&[0u64, 1, 1, 1, 2]) {
                intern(&conn, &tok(1)).unwrap();
                conn.execute(
                    "INSERT INTO token_utxos (txid, idx, token_id, order_id, amount, value, role, created_block, created_daa, spent_block) \
                     VALUES (?1,0,(SELECT id FROM ids WHERE h = ?2),(SELECT id FROM orders WHERE covenant_id = ?3),?4,1,?5,1,1,?6)",
                    params![
                        r.bytes(),
                        tok(1),
                        cov,
                        r.pick(&[remaining.unwrap_or(0), 10, 7]),
                        r.pick(&["custody", "custody", "stray"]),
                        if r.below(6) == 0 { Some(3i64) } else { None }
                    ],
                )
                .unwrap();
            }
        }
    }
    for _ in 0..12 {
        conn.execute(
            "INSERT INTO token_events (token_cov_id, tpl_hash, kind, txid, block_seq, daa) VALUES (?1,?2,'seen',?3,1,1)",
            params![tok(1 + r.below(5) as u8), r.pick(&[Some(vec![7u8; 32]), Some(vec![6u8; 32]), None]), r.bytes()],
        )
        .unwrap();
    }
    for _ in 0..n {
        let (txid, idx) = (r.bytes(), r.below(2) as i64);
        let token = tok(1 + r.below(3) as u8);
        let owner = vec![1 + r.below(3) as u8; 32];
        let created_block = r.below(15) as i64;
        let spent_block = if r.below(3) == 0 { None } else { Some(4i64) };
        intern(&conn, &token).unwrap();
        intern(&conn, &owner).unwrap();
        crate::testkit::named_holdings_writable(&conn);
        conn.execute(
            "INSERT INTO token_holdings_named (txid, idx, token_id, program, family, owner_id, owner_kind, amount, value, state, role, \
             created_block, created_daa, spent_block) VALUES (?1,?2,(SELECT id FROM ids WHERE h = ?3),'KCC20Ref_8x8',1,\
             (SELECT id FROM ids WHERE h = ?4),0,5,1,x'08','owned',?5,1,?6)",
            params![txid, idx, token, owner, created_block, spent_block],
        )
        .unwrap();
    }
    conn
}

fn ctx() -> ReadCtx {
    ReadCtx { node_daa: Some(1_000), settle_depth_daa: 10, now_unix: Some(100) }
}

/// The reference orders list: one query over the whole history.
///
/// The token filter is an OR of both token columns.
fn old_orders(conn: &Connection, ctx: &ReadCtx, f: &OrderFilter, limit: usize, cursor: Option<(i64, Vec<u8>)>) -> Page<OrderView> {
    // Never an order under a template this build does not pin. The live reads have the same rule.
    let mut conds: Vec<String> = vec![pinned_template().to_string()];
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(m) = &f.maker {
        args.push(SqlValue::Blob(m.clone()));
        conds.push(format!("o.maker_id = (SELECT id FROM ids WHERE h = ?{})", args.len()));
    }
    if let Some(t) = &f.token {
        args.push(SqlValue::Blob(t.0.to_vec()));
        conds.push(format!(
            "(o.token_id = (SELECT id FROM ids WHERE h = ?{n}) OR o.quote_id = (SELECT id FROM ids WHERE h = ?{n}))",
            n = args.len()
        ));
    }
    if let Some(s) = &f.status {
        if s == "active" {
            conds.push("s.status IN ('open','partial')".to_string());
        } else {
            args.push(SqlValue::Text(s.clone()));
            conds.push(format!("s.status = ?{}", args.len()));
        }
    }
    if let Some((b, c)) = cursor {
        args.push(SqlValue::Integer(b));
        args.push(SqlValue::Blob(c));
        conds.push(format!("(o.genesis_block, o.covenant_id) < (?{}, ?{})", args.len() - 1, args.len()));
    }
    let where_ = if conds.is_empty() { String::new() } else { format!(" WHERE {}", conds.join(" AND ")) };
    args.push(SqlValue::Integer(limit as i64 + 1));
    let sql = format!("{ORDER_SELECT}{where_} ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT ?{}", args.len());
    let mut st = conn.prepare(&sql).unwrap();
    let mut items = st
        .query_map(params_from_iter(args.iter()), |r| order_from_row(r, ctx))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let next_cursor = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|o| format!("{}:{}", o.genesis.block_seq, o.covenant_id))
    } else {
        None
    };
    if f.maker.is_some() {
        for v in items.iter_mut().filter(|v| v.status == "open" || v.status == "partial") {
            if let Ok(id) = Hash32::parse(&v.covenant_id) {
                attach_holdings(conn, ctx, &id, v).unwrap();
            }
        }
    }
    Page { items, next_cursor }
}

#[test]
fn the_orders_list_pages_exactly_as_the_history_wide_query_did() {
    for seed in [1u64, 2, 3] {
        let conn = store(seed, 400);
        let ctx = ctx();
        let mut pages = 0;
        for maker in [None, Some(vec![1u8; 32]), Some(vec![])] {
            for token in [None, Some(Hash32(tok(1).try_into().unwrap())), Some(Hash32(tok(3).try_into().unwrap()))] {
                for status in [None, Some("active"), Some("open"), Some("filled"), Some("closed"), Some("cancelled")] {
                    // Small pages read the history in order, large ones the live statuses.
                    for limit in [1usize, 7, 60, 500] {
                        let f = OrderFilter { maker: maker.clone(), token, status: status.map(String::from) };
                        let mut cursor = None;
                        loop {
                            let new = orders(&conn, &ctx, &f, limit, cursor.clone()).unwrap();
                            let old = old_orders(&conn, &ctx, &f, limit, cursor.clone());
                            assert_eq!(
                                serde_json::to_value(&new).unwrap(),
                                serde_json::to_value(&old).unwrap(),
                                "seed {seed} {f:?} limit {limit} cursor {cursor:?}"
                            );
                            pages += 1;
                            match new.next_cursor {
                                Some(c) => cursor = parse_order_cursor(&c),
                                None => break,
                            }
                        }
                    }
                }
            }
        }
        assert!(pages > 1_000, "{pages}");
    }
}

#[test]
fn an_order_under_a_template_this_build_does_not_pin_is_in_no_read() {
    let mut would_list = 0;
    for seed in [1u64, 2, 3] {
        let conn = store(seed, 400);
        let ctx = ctx();
        let all: Vec<(Vec<u8>, Vec<u8>)> = conn
            .prepare("SELECT o.covenant_id, t.h FROM orders o JOIN ids t ON t.id = o.template_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let unpinned: Vec<String> = all.iter().filter(|(_, t)| t[..] == [9u8; 32]).map(|(c, _)| hex::encode(c)).collect();
        assert!(!unpinned.is_empty() && unpinned.len() < all.len(), "seed {seed}: both kinds of rows");
        // The single-order view: not found.
        for (cov, tpl) in &all {
            let found = order(&conn, &ctx, &Hash32(cov.clone().try_into().unwrap())).unwrap();
            assert_eq!(found.is_some(), tpl[..] != [9u8; 32], "seed {seed} order {}", hex::encode(cov));
        }
        // The orders list, every page of every filter.
        let f = OrderFilter::default();
        let listed = orders(&conn, &ctx, &f, 10_000, None).unwrap().items;
        assert_eq!(listed.len(), all.len() - unpinned.len(), "seed {seed}");
        for status in ["active", "open", "partial", "filled", "cancelled"] {
            let f = OrderFilter { status: Some(status.into()), ..OrderFilter::default() };
            for limit in [1usize, 500] {
                let page = orders(&conn, &ctx, &f, limit, None).unwrap();
                assert!(page.items.iter().all(|o| !unpinned.contains(&o.covenant_id)), "seed {seed} {status}");
            }
        }
        // The books: an unpinned live order that the book would list otherwise is left out.
        let live = fillable_now(1_000, Some(100));
        for token in [1u8, 2, 3] {
            let t = Hash32(tok(token).try_into().unwrap());
            for side in [1i64, 2] {
                would_list += rows(
                    &conn,
                    &format!(
                        "SELECT o.covenant_id {LIVE_FROM} LEFT JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx \
                         WHERE {BOOK_WHERE} AND {CUSTODY_OK} AND {live} AND o.template_id = (SELECT id FROM ids WHERE h = x'{}')",
                        hex::encode(&[9u8; 32])
                    ),
                    &[SqlValue::Blob(tok(token)), SqlValue::Integer(side)],
                )
                .len();
            }
            let b = book(&conn, &ctx, &t, 1_000, false).unwrap();
            for side in [&b.asks, &b.bids] {
                let BookSide::Orders(v) = side else { unreachable!() };
                assert!(v.iter().all(|o| !unpinned.contains(&o.covenant_id)), "seed {seed} token {token}");
            }
        }
    }
    assert!(would_list > 0, "the stores have unpinned orders the book's other conditions admit");
}

/// A store indexed by a build that carried an order kind this build does not have: its rows keep the kind's name (here a
/// `*KronD0` build of a KRON kind) and its template hash, which this build neither pins nor lists as cancel-only. Every read
/// opens such a row without error and leaves it out: the single-order view answers none, no list or book shows it.
#[test]
fn an_order_of_a_kind_this_build_does_not_have_is_in_no_read() {
    const D0_ASK: &str = "695a79e1084c24786b72dceeaceead79f26c8cb98f838ebe4d0805b896a6ce8a";
    let conn = store(7, 200);
    let ctx = ctx();
    let d0 = intern(&conn, &hex::decode(D0_ASK).unwrap()).unwrap();
    let moved = conn
        .execute("UPDATE orders SET contract = 'KobAskKronD0', template_id = ?1 WHERE contract = 'KobAskKron'", params![d0])
        .unwrap();
    assert!(moved > 0);
    let covs: Vec<Vec<u8>> = conn
        .prepare("SELECT covenant_id FROM orders WHERE contract = 'KobAskKronD0'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for cov in &covs {
        assert!(order(&conn, &ctx, &Hash32(cov.clone().try_into().unwrap())).unwrap().is_none(), "{}", hex::encode(cov));
    }
    let listed = orders(&conn, &ctx, &OrderFilter::default(), 10_000, None).unwrap().items;
    assert!(listed.iter().all(|o| !covs.iter().any(|c| hex::encode(c) == o.covenant_id)));
    for token in [1u8, 2, 3] {
        let b = book(&conn, &ctx, &Hash32(tok(token).try_into().unwrap()), 1_000, false).unwrap();
        for side in [&b.asks, &b.bids] {
            let BookSide::Orders(v) = side else { unreachable!() };
            assert!(v.iter().all(|o| !covs.iter().any(|c| hex::encode(c) == o.covenant_id)));
        }
    }
}

/// Rows of `sql` with every column as a value.
fn rows(conn: &Connection, sql: &str, args: &[SqlValue]) -> Vec<Vec<SqlValue>> {
    let mut st = conn.prepare(sql).unwrap();
    let n = st.column_count();
    st.query_map(params_from_iter(args.iter()), |r| (0..n).map(|i| r.get::<_, SqlValue>(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn sorted(mut v: Vec<Vec<SqlValue>>) -> Vec<String> {
    let mut s: Vec<String> = v.drain(..).map(|r| format!("{r:?}")).collect();
    s.sort();
    s
}

const OLD_FROM: &str = "FROM orders o JOIN order_state s ON s.order_id = o.id";

#[test]
fn the_books_counts_and_live_orders_read_from_the_live_set_are_the_same_rows() {
    for seed in [4u64, 5, 6] {
        let conn = store(seed, 400);
        let live = fillable_now(1_000, Some(100));
        for token in [1u8, 2, 3] {
            for side in [1i64, 2] {
                let args3 = [SqlValue::Blob(tok(token)), SqlValue::Integer(side), SqlValue::Integer(5)];
                // The per-order book (ordered, limited) and the levels' rows.
                for (sel, tail) in [
                    (
                        "SELECT o.covenant_id, o.price, s.remaining_amount, u.state",
                        " ORDER BY o.price, o.genesis_block, o.covenant_id LIMIT ?3",
                    ),
                    ("SELECT o.price, COALESCE(o.scale, 1), s.remaining_amount, s.amount_exact", ""),
                ] {
                    let q = |from: &str| {
                        format!(
                            "{sel} {from} LEFT JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx \
                             WHERE {BOOK_WHERE} AND {CUSTODY_OK} AND {live}{tail}"
                        )
                    };
                    let args = if tail.is_empty() { &args3[..2] } else { &args3[..] };
                    let (old, new) = (rows(&conn, &q(OLD_FROM), args), rows(&conn, &q(LIVE_FROM), args));
                    assert_eq!(sorted(old.clone()), sorted(new.clone()), "seed {seed} token {token} side {side}");
                    if !tail.is_empty() {
                        assert_eq!(format!("{old:?}"), format!("{new:?}"), "order: seed {seed} token {token} side {side}");
                    }
                }
            }
            // The reads themselves run on it.
            let t = Hash32(tok(token).try_into().unwrap());
            book(&conn, &ctx(), &t, 20, true).unwrap();
            book(&conn, &ctx(), &t, 20, false).unwrap();
            crate::indexer::market::stats(&conn, &ctx(), &t, None).unwrap();
        }
        // The token list's counts.
        let counts = |from: &str| {
            format!(
                "SELECT tk.h, o.side, COUNT(*) {from} JOIN ids tk ON tk.id = o.token_id WHERE o.listed = 1 AND o.in_book = 1 \
                 AND s.status IN ('open','partial') \
                 AND s.state_known = 1 AND {NOT_FROZEN} AND {HAS_AMOUNT} AND {CUSTODY_OK} \
                 GROUP BY o.token_id, o.side"
            )
        };
        assert_eq!(sorted(rows(&conn, &counts(OLD_FROM), &[])), sorted(rows(&conn, &counts(LIVE_FROM), &[])));
        // The matcher's live orders (listed and not), in the book's order.
        for listed in [0i64, 1] {
            let old = format!(
                "SELECT o.covenant_id, u.txid, u.idx FROM orders o JOIN order_state s ON s.order_id = o.id \
                 JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx \
                 WHERE o.listed = ?1 AND s.state_known = 1 AND u.spent_block IS NULL AND u.state IS NOT NULL AND {} \
                 ORDER BY o.genesis_block, o.covenant_id",
                pinned_template()
            );
            let new = super::super::book::live_orders_sql().replacen("SELECT ", "SELECT o.covenant_id, u.txid, u.idx, ", 1);
            let new: Vec<Vec<SqlValue>> =
                rows(&conn, &new, &[SqlValue::Integer(listed)]).into_iter().map(|r| r[..3].to_vec()).collect();
            let old = rows(&conn, &old, &[SqlValue::Integer(listed)]);
            assert!(!old.is_empty());
            assert_eq!(format!("{old:?}"), format!("{new:?}"), "seed {seed} listed {listed}");
        }
    }
}

#[test]
fn the_holdings_pages_are_the_same_through_the_live_indexes() {
    let conn = store(9, 600);
    let ctx = ctx();
    for owner in [None, Some(vec![1u8; 32]), Some(vec![2u8; 32])] {
        for token in [None, Some(Hash32(tok(1).try_into().unwrap()))] {
            if owner.is_none() && token.is_none() {
                continue;
            }
            for spent in [false, true] {
                for limit in [1usize, 4, 100] {
                    let f = HoldingFilter { owner: owner.clone(), token, include_spent: spent };
                    let mut cursor = None;
                    let mut seen = vec![];
                    loop {
                        let p = holdings(&conn, &ctx, &f, limit, cursor.clone()).unwrap();
                        seen.extend(p.items.iter().map(|h| (h.txid.clone(), h.index)));
                        match p.next_cursor {
                            Some(c) => cursor = parse_holding_cursor(&c),
                            None => break,
                        }
                    }
                    // The oracle: every matching row, oldest first.
                    let mut sql = "SELECT txid, idx FROM token_holdings_named WHERE 1".to_string();
                    let mut args = vec![];
                    if let Some(o) = &owner {
                        args.push(SqlValue::Blob(o.clone()));
                        sql.push_str(&format!(" AND owner_id = (SELECT id FROM ids WHERE h = ?{})", args.len()));
                    }
                    if let Some(t) = &token {
                        args.push(SqlValue::Blob(t.0.to_vec()));
                        sql.push_str(&format!(" AND token_id = (SELECT id FROM ids WHERE h = ?{})", args.len()));
                    }
                    if !spent {
                        sql.push_str(" AND spent_block IS NULL");
                    }
                    sql.push_str(" ORDER BY created_block, txid, idx");
                    let want: Vec<(String, i64)> = rows(&conn, &sql, &args)
                        .into_iter()
                        .map(|r| match (&r[0], &r[1]) {
                            (SqlValue::Blob(t), SqlValue::Integer(i)) => (hex::encode(t), *i),
                            _ => unreachable!(),
                        })
                        .collect();
                    assert!(!want.is_empty());
                    assert_eq!(seen, want, "{f:?} limit {limit}");
                }
            }
        }
    }
}

#[test]
fn the_kept_counters_follow_inserts_replacements_and_deletes() {
    let conn = store(10, 300);
    let check = |conn: &Connection| {
        let kept = counters(conn).unwrap();
        let counted = counted(conn, kept.last_block_seq, kept.last_block_daa).unwrap();
        assert_eq!(serde_json::to_value(&kept).unwrap(), serde_json::to_value(&counted).unwrap());
    };
    check(&conn);
    // A refresh replaces the state row with another status. A revert deletes orders, states,
    // events and rejects.
    conn.execute("UPDATE order_state SET status = 'filled' WHERE rowid % 3 = 0", []).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO order_state (order_id, status, filled_amount, amount_exact, state_known, last_block, last_daa) \
         SELECT order_id, 'killed', 0, 0, 1, 1, 1 FROM order_state WHERE rowid % 5 = 0",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind) SELECT id, 3, 1, 1, x'00', 0, \
         CASE WHEN rowid % 2 = 0 THEN 'fill' ELSE 'cancel' END FROM orders",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO rejects (block_seq, txid, reason) VALUES (3, x'00', 'x'), (4, x'01', 'y')", []).unwrap();
    conn.execute("UPDATE orders SET listed = 1 - listed WHERE rowid % 4 = 0", []).unwrap();
    check(&conn);
    conn.execute("DELETE FROM order_events WHERE rowid % 3 = 0", []).unwrap();
    conn.execute("DELETE FROM rejects WHERE block_seq = 3", []).unwrap();
    conn.execute("DELETE FROM order_state WHERE rowid % 7 = 0", []).unwrap();
    conn.execute("DELETE FROM orders WHERE rowid % 6 = 0", []).unwrap();
    check(&conn);
    // A database whose counters were never counted counts them once at start-up.
    conn.execute_batch("DELETE FROM counters; DELETE FROM meta WHERE k = 'counters';").unwrap();
    assert!(kept_counters(&conn).unwrap().is_none());
    check(&conn);
    assert!(crate::indexer::db::backfill_counters(&conn).unwrap());
    assert!(!crate::indexer::db::backfill_counters(&conn).unwrap());
    assert!(kept_counters(&conn).unwrap().is_some());
    check(&conn);
}

/// A page of `GET /v1/orders` with no filter is read in index order, whatever one block holds.
///
/// The store is large, and its newest genesis block holds most of the orders (a bulk import, a
/// rebase, a burst). The page is read in index order and stops at its end, so the plan has no
/// sort, the page and the next ones are the newest orders in order, and a page costs
/// milliseconds. With only a plain `(genesis_block)` index, SQLite would fetch and sort every
/// order of that block.
#[test]
fn the_unfiltered_orders_list_reads_a_page_in_index_order_whatever_one_block_holds() {
    let conn = open_memory("testnet-10").unwrap();
    let pinned = TemplateId::from_name("KobAsk").map(kob_protocol::artifacts::pinned_hash).unwrap().to_vec();
    conn.execute_batch("BEGIN").unwrap();
    let mut st = conn
        .prepare(
            "INSERT INTO orders (covenant_id, contract, template_id, family, side, maker_id, token_id, price, in_book, genesis_state, \
             genesis_block, genesis_daa, listed, origin) VALUES (?1,'KobAsk',?2,1,1,?3,?4,5,1,x'00',?5,?5,1,'chain')",
        )
        .unwrap();
    let pinned_id = intern(&conn, &pinned).unwrap();
    // The 50 makers and 7 tokens of the rows, interned once.
    let makers: Vec<i64> = (0..50u8).map(|m| intern(&conn, &[m; 32]).unwrap()).collect();
    let tokens: Vec<i64> = (0..7u8).map(|t| intern(&conn, &[t; 32]).unwrap()).collect();
    let mut s2 = conn
        .prepare(
            "INSERT INTO order_state (order_id, status, filled_amount, state_known, last_block, last_daa) \
             VALUES ((SELECT id FROM orders WHERE covenant_id = ?1),'filled',0,1,1,1)",
        )
        .unwrap();
    let n = 240_000i64;
    for i in 0..n {
        let mut cov = vec![0u8; 32];
        cov[..8].copy_from_slice(&(i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes());
        // 200,000 orders in the newest block (1,000,000), the rest spread over older ones.
        let block = if i < 200_000 { 1_000_000 } else { 1_000 + (i - 200_000) / 3 };
        st.execute(params![cov, pinned_id, makers[(i % 50) as usize], tokens[(i % 7) as usize], block]).unwrap();
        s2.execute(params![cov]).unwrap();
    }
    drop(st);
    drop(s2);
    conn.execute_batch("COMMIT").unwrap();

    let sql = format!("{ORDER_SELECT} WHERE {} ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT 51", pinned_template());
    let mut p = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let plan: Vec<String> = p.query_map([], |r| r.get::<_, String>(3)).unwrap().map(|x| x.unwrap()).collect();
    assert!(plan.iter().any(|l| l.contains("orders_genesis_page")), "{plan:?}");
    assert!(!plan.iter().any(|l| l.contains("TEMP B-TREE")), "no sort of a block: {plan:?}");

    let f = OrderFilter::default();
    let t = std::time::Instant::now();
    let first = orders(&conn, &ctx(), &f, 50, None).unwrap();
    let took = t.elapsed();
    assert_eq!(first.items.len(), 50);
    assert!(took < std::time::Duration::from_secs(2), "a page took {took:?}");
    println!("unfiltered page of a 240,000-order store with 200,000 orders in one block: {took:?}");
    // The newest block, covenant ids descending. The cursor continues exactly there.
    let ids: Vec<&str> = first.items.iter().map(|o| o.covenant_id.as_str()).collect();
    assert!(ids.windows(2).all(|w| w[0] > w[1]), "descending by covenant id inside one block");
    assert!(first.items.iter().all(|o| o.genesis.block_seq == 1_000_000));
    let second = orders(&conn, &ctx(), &f, 50, first.next_cursor.as_deref().and_then(parse_order_cursor)).unwrap();
    assert!(second.items[0].covenant_id.as_str() < ids[49]);
    // The same rows as the reference query.
    let old = old_orders(&conn, &ctx(), &f, 50, None);
    assert_eq!(serde_json::to_value(&first).unwrap(), serde_json::to_value(&old).unwrap());
}

/// The single-order view carries the newest [`MAX_VIEW_CHILDREN`] child orders, oldest first, and their number when there are
/// more. `order_exists` finds exactly the orders the view finds.
#[test]
fn an_order_view_bounds_its_children() {
    let conn = store(4, 50);
    let ctx = ctx();
    let parent: Vec<u8> = conn
        .query_row(
            "SELECT o.covenant_id FROM orders o JOIN ids t ON t.id = o.template_id WHERE t.h != ?1 LIMIT 1",
            [vec![9u8; 32]],
            |r| r.get(0),
        )
        .unwrap();
    let parent = Hash32(parent.try_into().unwrap());
    let tpl: Vec<u8> = kob_protocol::artifacts::pinned_hash(TemplateId::KobAsk).to_vec();
    let n = MAX_VIEW_CHILDREN + 30;
    for i in 0..n {
        conn.execute(
            "INSERT INTO orders (covenant_id, contract, template_id, family, side, in_book, genesis_state, genesis_block, genesis_daa, listed, parent) \
             VALUES (?1, 'KobAsk', ?2, 1, 1, 1, x'00', ?3, 1, 1, ?4)",
            params![vec![(i % 256) as u8, (i / 256) as u8, 0xcc], intern(&conn, &tpl).unwrap(), 100 + i as i64, parent.0.to_vec()],
        )
        .unwrap();
    }
    let v = order(&conn, &ctx, &parent).unwrap().unwrap();
    let kids = v.children.unwrap();
    assert_eq!((kids.len(), v.children_total), (MAX_VIEW_CHILDREN, Some(n as i64)));
    let newest: Vec<String> = (n - MAX_VIEW_CHILDREN..n).map(|i| hex::encode(&[(i % 256) as u8, (i / 256) as u8, 0xcc])).collect();
    assert_eq!(kids, newest, "the newest, oldest first");
    // Every other view (no child here) carries no total.
    let all: Vec<Vec<u8>> = conn
        .prepare("SELECT covenant_id FROM orders WHERE length(covenant_id) = 32")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    for cov in all {
        let cov = Hash32(cov.try_into().unwrap());
        assert_eq!(order_exists(&conn, &cov).unwrap(), order(&conn, &ctx, &cov).unwrap().is_some());
        if cov != parent {
            let v = order(&conn, &ctx, &cov).unwrap();
            assert!(v.is_none_or(|v| v.children_total.is_none()));
        }
    }
    assert!(!order_exists(&conn, &Hash32([0xfe; 32])).unwrap());
}

/// Every placement on a token asks its proven extension commitment (finding R2C-M4). For a KRON token the
/// seek for its oldest KCC-20 holding found none and read every holding of it, inside the
/// follower's write transaction. Now the work does not grow with the token's holdings.
#[test]
fn the_proven_extension_of_a_kron_token_does_not_read_its_holdings() {
    use rusqlite::StatementStatus::VmStep;
    let conn = open_memory("testnet-10").unwrap();
    let token = tok(9);
    let owner = vec![4u8; 32];
    intern(&conn, &token).unwrap();
    intern(&conn, &owner).unwrap();
    crate::testkit::named_holdings_writable(&conn);
    let seed = |from: u32, n: u32| {
        let tx = conn.unchecked_transaction().unwrap();
        for i in from..from + n {
            let mut txid = vec![0xabu8; 32];
            txid[..4].copy_from_slice(&i.to_le_bytes());
            tx.execute(
                "INSERT INTO token_holdings_named (txid, idx, token_id, program, family, owner_id, owner_kind, amount, value, state, \
                 role, created_block, created_daa) VALUES (?1,0,(SELECT id FROM ids WHERE h = ?2),'KronToken2433',2,\
                 (SELECT id FROM ids WHERE h = ?3),3,5,1,x'08','owned',?4,1)",
                params![txid, token, owner, i64::from(i)],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    };
    let steps = || {
        for sql in [FIRST_HOLDING_FAMILY, FIRST_KCC20_HOLDING] {
            conn.prepare_cached(sql).unwrap().reset_status(VmStep);
        }
        assert_eq!(proven_extension(&conn, &token).unwrap(), None);
        [FIRST_HOLDING_FAMILY, FIRST_KCC20_HOLDING].iter().map(|sql| conn.prepare_cached(sql).unwrap().get_status(VmStep)).sum::<i32>()
    };
    seed(0, 10);
    let few = steps();
    seed(10, 5_000);
    let many = steps();
    assert!(many <= few + 10, "{few} steps with 10 holdings, {many} with 5010");
}

/// The order view's children and live strays are read in the order of an index that holds only them, so a page
/// stops at its end: no sort of every child, and no read of every token UTXO the order ever had (finding R3C2-1). Both counts stop at
/// `VIEW_COUNT_MAX`.
#[test]
fn an_order_view_reads_its_children_and_strays_by_index() {
    let conn = store(4, 50);
    let plan = |sql: &str| -> String {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params![vec![0u8; 32], 101], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .join("; ")
    };
    let pinned = pinned_template();
    let kids = plan(&format!(
        "SELECT o.covenant_id FROM orders o WHERE o.parent = ?1 AND {pinned} ORDER BY o.genesis_block DESC, o.covenant_id DESC LIMIT ?2"
    ));
    assert!(kids.contains("orders_parent_page") && !kids.contains("TEMP B-TREE"), "{kids}");
    let strays = plan(&format!(
        "SELECT {TOKEN_UTXO_COLUMNS} {TOKEN_UTXO_FROM} WHERE t.order_id = (SELECT id FROM orders WHERE covenant_id = ?1) AND t.role = 'stray' AND t.spent_block IS NULL \
         ORDER BY t.created_block, t.txid, t.idx LIMIT ?2"
    ));
    assert!(strays.contains("token_utxos_strays_live") && !strays.contains("TEMP B-TREE"), "{strays}");
    assert!(!conn.prepare("SELECT 1 FROM sqlite_master WHERE name = 'orders_parent'").unwrap().exists([]).unwrap(), "replaced");
}

/// A store with tokens 1 and 2, an order of each (token `n` is order `n`) and the scripts of the
/// Schnorr keys `0xa1..` (id 1) and `0xb2..` (id 2).
fn payer_store() -> Connection {
    let conn = open_memory("testnet-10").unwrap();
    for t in [1u8, 2] {
        intern(&conn, &tok(t)).unwrap();
        conn.execute(
            "INSERT INTO orders (covenant_id, contract, template_id, family, side, maker_id, token_id, scale, in_book, genesis_state, genesis_block, genesis_daa, listed) \
             VALUES (?1, 'KobAsk', (SELECT id FROM ids WHERE h = ?1), 1, 1, NULL, (SELECT id FROM ids WHERE h = ?1), 100, 1, x'00', 1, 1, 1)",
            [tok(t)],
        )
        .unwrap();
    }
    for (id, k) in [(1i64, 0xa1u8), (2, 0xb2)] {
        conn.execute("INSERT INTO scripts (id, spk) VALUES (?1, ?2)", params![id, payer_script(&[k; 32]).unwrap()]).unwrap();
    }
    conn
}

/// A fill of order `token` in block `seq`, funded by script `script`.
fn payer_fill(conn: &Connection, token: u8, seq: i64, side: i64, script: Option<i64>) -> i64 {
    conn.prepare_cached(
        "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, amount, price, executor_id) \
         VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), ?2, ?2, ?2, randomblob(32), 0, 'fill', (SELECT id FROM ids WHERE h = ?1), ?3, 10, 250, ?4)",
    )
    .unwrap()
    .execute(params![tok(token), seq, side, script])
    .unwrap();
    conn.last_insert_rowid()
}

/// Every page of a payer read, following the cursors.
fn payer_pages(conn: &Connection, key: u8, token: Option<u8>, side: Option<i64>, limit: usize) -> (Vec<EventView>, usize) {
    let (mut all, mut before, mut pages) = (vec![], None, 0);
    let token = token.map(|t| Hash32(tok(t).try_into().unwrap()));
    loop {
        let p = fills_by_payer(conn, &ctx(), &payer_script(&[key; 32]).unwrap(), token.as_ref(), side, before, limit).unwrap();
        pages += 1;
        assert!(p.items.len() <= limit);
        all.extend(p.items);
        match p.next_cursor {
            Some(c) => before = Some(parse_payer_cursor(&c).unwrap()),
            None => return (all, pages),
        }
    }
}

/// A payer read lists exactly the fills that key funded, newest block first (ties by event id),
/// with each filter, across every page, and each item names its payer. Other payers' fills, fills
/// with no recorded payer, an unknown key and an unknown token give nothing.
#[test]
fn a_payer_read_lists_the_fills_that_key_funded() {
    let conn = payer_store();
    let mut rng = Rng(7);
    let mut mine: Vec<(i64, i64, u8, i64)> = vec![]; // (block, id, token, side)
    for i in 0..300i64 {
        // blocks go up, with ties; every tenth row lands in an older block after newer ones
        let seq = if i % 10 == 9 { 1 + rng.below(i as u64 / 4 + 1) as i64 } else { i / 3 + 1 };
        let (token, side) = (rng.pick(&[1u8, 2]), rng.pick(&[1i64, 2]));
        let script = rng.pick(&[Some(1i64), Some(2), None]);
        let id = payer_fill(&conn, token, seq, side, script);
        if script == Some(1) {
            mine.push((seq, id, token, side));
        }
    }
    // an event that is not a fill is never listed, whatever its payer column holds
    conn.execute(
        "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side, executor_id) \
         VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), 500, 500, 500, randomblob(32), 0, 'create', (SELECT id FROM ids WHERE h = ?1), 1, 1)",
        [tok(1)],
    )
    .unwrap();
    mine.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
    for (token, side) in [(None, None), (Some(1u8), None), (None, Some(2i64)), (Some(2), Some(1))] {
        let want: Vec<i64> = mine
            .iter()
            .filter(|m| token.is_none_or(|t| m.2 == t) && side.is_none_or(|s| m.3 == s))
            .map(|m| m.1)
            .collect();
        for limit in [1, 7, 500] {
            let (got, _) = payer_pages(&conn, 0xa1, token, side, limit);
            assert_eq!(got.iter().map(|e| e.id).collect::<Vec<_>>(), want, "token {token:?} side {side:?} limit {limit}");
            assert!(got.iter().all(|e| e.kind == "fill" && e.payer.as_deref() == Some(&hex::encode(&[0xa1; 32])[..])));
        }
    }
    let none = |key: &[u8], token: Option<&Hash32>| fills_by_payer(&conn, &ctx(), &payer_script(key).unwrap(), token, None, None, 50).unwrap();
    let p = none(&[0xc3; 32], None);
    assert!(p.items.is_empty() && p.next_cursor.is_none(), "a key the store never recorded");
    let p = none(&[0xa1; 32], Some(&Hash32([9; 32])));
    assert!(p.items.is_empty() && p.next_cursor.is_none(), "a token the store does not know");
    // the ECDSA script of the same bytes is another payer
    assert!(none(&[0x02; 33], None).items.is_empty());
    // the plain fills read names the payer of each fill, and none where it is not recorded
    let all = fills(&conn, &ctx(), None, None, None, 500).unwrap();
    assert_eq!(all.items.len(), 300);
    let payers: std::collections::BTreeSet<Option<String>> = all.items.iter().map(|e| e.payer.clone()).collect();
    assert_eq!(payers, [None, Some(hex::encode(&[0xa1; 32])), Some(hex::encode(&[0xb2; 32]))].into_iter().collect());
}

/// The payer read is one range of `order_events_executor` in page order: no other payer's fill, no
/// sort, and the cursor bounds the range. With a filter, a page reads at most `PAYER_SCAN_MAX` of
/// the payer's fills: past that it is short and carries the cursor, and the next page goes on.
#[test]
fn a_payer_read_walks_one_index_range_and_stops_at_its_cap() {
    let conn = payer_store();
    for (sql, args) in [(PAYER_SCAN, vec![1i64, 51]), (PAYER_SCAN_FROM, vec![1, 51, 9, 9])] {
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params_from_iter(args), |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(plan.iter().any(|l| l.contains("order_events_executor")), "{plan:?}");
        assert!(!plan.iter().any(|l| l.contains("TEMP B-TREE")), "no sort: {plan:?}");
        if sql == PAYER_SCAN_FROM {
            assert!(plan.iter().any(|l| l.contains("block_seq<?")), "the cursor bounds the range: {plan:?}");
        }
    }
    // the payer's one fill of token 2 is behind PAYER_SCAN_MAX + 5 newer fills of token 1
    conn.execute_batch("BEGIN").unwrap();
    let old = payer_fill(&conn, 2, 1, 1, Some(1));
    for i in 0..PAYER_SCAN_MAX as i64 + 5 {
        payer_fill(&conn, 1, 2 + i / 4, 1, Some(1));
    }
    conn.execute_batch("COMMIT").unwrap();
    let script = payer_script(&[0xa1; 32]).unwrap();
    let t2 = Hash32(tok(2).try_into().unwrap());
    let first = fills_by_payer(&conn, &ctx(), &script, Some(&t2), None, None, 50).unwrap();
    assert!(first.items.is_empty(), "the cap is reached first");
    let cursor = parse_payer_cursor(&first.next_cursor.expect("a short page carries the cursor")).unwrap();
    let second = fills_by_payer(&conn, &ctx(), &script, Some(&t2), None, Some(cursor), 50).unwrap();
    assert_eq!((second.items.iter().map(|e| e.id).collect::<Vec<_>>(), second.next_cursor), (vec![old], None));
    let (all, pages) = payer_pages(&conn, 0xa1, None, None, 200);
    assert_eq!((all.len(), pages), (PAYER_SCAN_MAX + 6, (PAYER_SCAN_MAX + 6).div_ceil(200)));
}

/// The payer cursor is `<block_seq>:<id>` of the last fill of a page, and the next page holds what
/// is below it in that order whether that fill is still stored or not: when a reorg or the lean
/// pruning removes the cursor's fill between two pages (here with import events of block 0 among the
/// ids), the pages still list every other fill exactly once.
#[test]
fn a_payer_cursor_survives_the_removal_of_its_fill() {
    for limit in 1..=4 {
        let conn = payer_store();
        let mut kept = vec![];
        for i in 0..12i64 {
            if i % 3 == 0 {
                conn.execute(
                    "INSERT INTO order_events (order_id, block_seq, daa, ts, txid, tx_pos, kind, token_id, side) \
                     VALUES ((SELECT id FROM orders WHERE covenant_id = ?1), 0, 0, 0, randomblob(32), 0, 'create', (SELECT id FROM ids WHERE h = ?1), 1)",
                    [tok(1)],
                )
                .unwrap();
            }
            let seq = 10 + i / 2;
            kept.push((seq, payer_fill(&conn, 1, seq, 1, Some(1))));
        }
        let script = payer_script(&[0xa1; 32]).unwrap();
        let (mut got, mut before) = (vec![], None);
        loop {
            let p = fills_by_payer(&conn, &ctx(), &script, None, None, before, limit).unwrap();
            got.extend(p.items.iter().map(|e| e.id));
            let Some(c) = p.next_cursor else { break };
            let (seq, id) = parse_payer_cursor(&c).unwrap();
            assert_eq!(c, format!("{seq}:{id}"));
            assert_eq!(p.items.last().map(|e| (e.block_seq, e.id)), Some((seq, id)));
            // the cursor's fill is gone before the next page is read
            conn.execute("DELETE FROM order_events WHERE id = ?1", [id]).unwrap();
            kept.retain(|k| k.1 != id);
            got.retain(|g| *g != id);
            before = Some((seq, id));
        }
        kept.sort_by(|a, b| b.cmp(a));
        assert_eq!(got, kept.iter().map(|k| k.1).collect::<Vec<_>>(), "limit {limit}");
    }
    assert_eq!(parse_payer_cursor("12"), None, "a bare id is not a payer cursor");
    assert_eq!(parse_payer_cursor("x:1"), None);
}
