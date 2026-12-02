//! An order the database recorded under a template this build does not pin is never listed nor
//! offered to the matcher or the keepers (`docs/spec/template-retirement.md`).
//!
//! A database carried over a template change (the TN10 soak keeps its indexer databases across
//! builds) can hold live orders of an older template under today's contract name; when that
//! template had today's state layout, the state decodes as today's kind. Every fill, kill or refund
//! planned from today's template would spend a script that does not hash to the order's output:
//! such an order is unknown to this build, like an order of any other template it does not pin. No
//! read returns it: not the matcher's and keepers' live orders, not the public book, its counts and
//! stats, not `/v1/orders`, and not `/v1/orders/{id}` (not found: the web wallet then resolves the
//! order from its own placement record and marks it `old-template`). The one exception is an order
//! under a RETIRED template of the cancel-only table (`kob_protocol::retired`): `/v1/orders/{id}`
//! serves it, marked `cancel_only`, for its maker's cancel; it is still listed nowhere.

mod common;

use common::*;
use kob_protocol::state::*;
use kobd::hex::Hash32;
use kobd::indexer::book::{listed_orders, unlisted_orders};
use kobd::indexer::market;
use kobd::indexer::reads::{self, OrderFilter, ReadCtx};
use kobd::testkit::*;

/// The database of an older build: the order recorded under another template hash (same layout, other code).
fn record_under_another_template(c: &Ctx, cov: &Hash32) -> [u8; 32] {
    let other = [0x5a; 32];
    let g = c.hs.ingest.lock().unwrap();
    kobd::indexer::ids::intern(g.conn(), &other).unwrap();
    g.conn()
        .execute(
            "UPDATE orders SET template_id = (SELECT id FROM ids WHERE h = ?1) WHERE covenant_id = ?2",
            rusqlite::params![&other[..], &cov.0[..]],
        )
        .unwrap();
    other
}

fn read_ctx(c: &Ctx) -> ReadCtx {
    ReadCtx { node_daa: Some(c.daa()), settle_depth_daa: 100, now_unix: None }
}

/// Where the order is seen: (the matcher's book, the keepers' unlisted orders, the public book, `/v1/orders` of its token,
/// `/v1/orders/{id}`, the token's open asks in the stats).
fn seen(c: &Ctx, cov: &Hash32) -> (bool, bool, bool, bool, bool, i64) {
    let g = c.hs.ingest.lock().unwrap();
    let conn = g.conn();
    let ctx = read_ctx(c);
    let has = |v: Vec<kobd::matcher::book::ListedOrder>| v.iter().any(|o| o.id() == cov.0);
    let book = reads::book(conn, &ctx, &Hash32(TOKEN_COV), 50, false).unwrap();
    let in_book = match book.asks {
        reads::BookSide::Orders(v) => v.iter().any(|o| o.covenant_id == cov.to_hex()),
        reads::BookSide::Levels(_) => unreachable!("not aggregated"),
    };
    let f = OrderFilter { maker: None, token: Some(Hash32(TOKEN_COV)), status: None };
    let listed = reads::orders(conn, &ctx, &f, 100, None).unwrap().items.iter().any(|o| o.covenant_id == cov.to_hex());
    let one = reads::order(conn, &ctx, cov).unwrap().is_some();
    let stats = market::stats(conn, &ctx, &Hash32(TOKEN_COV), None).unwrap();
    (has(listed_orders(conn).unwrap()), has(unlisted_orders(conn).unwrap()), in_book, listed, one, stats.open_asks)
}

#[tokio::test]
async fn an_order_of_an_unpinned_template_with_todays_layout_is_never_offered() {
    let c = Ctx::new();
    let ia = IfdAskState { min_fill: 3 * WHOLE, ..ifd_ask(MAKER_A) };
    let create = c.w.create_tx(AnyState::KobIfdAsk(ia.clone()), ia.escrow(CARRIER as i64).unwrap() as u64, MAKER_A, 10 * WHOLE);
    c.push(&[&create]).await;
    let cov = c.w.cov(&create, 0);
    let offered = |c: &Ctx| {
        let g = c.hs.ingest.lock().unwrap();
        let ids = |v: Vec<kobd::matcher::book::ListedOrder>| v.iter().any(|o| o.id() == cov.0);
        (ids(listed_orders(g.conn()).unwrap()), ids(unlisted_orders(g.conn()).unwrap()))
    };
    assert_eq!(offered(&c), (true, false), "an entry of today's template is in the matcher's book");
    let todays = kob_protocol::artifacts::template(kob_protocol::artifacts::TemplateId::KobIfdAsk).hash;
    assert_eq!(view(&c, &cov).template_hash, kobd::hex::encode(&todays), "the view names today's template");

    record_under_another_template(&c, &cov);
    assert_eq!(c.hs.tip_state(&cov), Some(AnyState::KobIfdAsk(ia)), "the state still reads (the store keeps the row)");
    assert_eq!(offered(&c), (false, false), "neither listed nor offered to the keepers");
    let g = c.hs.ingest.lock().unwrap();
    assert!(reads::order(g.conn(), &read_ctx(&c), &cov).unwrap().is_none(), "the single-order view does not know it");
}

#[tokio::test]
async fn a_resting_ask_of_an_unpinned_template_leaves_every_book_list_and_count() {
    let c = Ctx::new();
    let a = ask(MAKER_A, 250_000_000);
    let create = c.w.create_tx(AnyState::KobAsk(a), CARRIER, MAKER_A, 10 * WHOLE);
    c.push(&[&create]).await;
    let cov = c.w.cov(&create, 0);
    assert_eq!(seen(&c, &cov), (true, false, true, true, true, 1), "today's template: listed everywhere");

    record_under_another_template(&c, &cov);
    assert_eq!(c.hs.status(&cov), "open", "still live on chain (its maker cancels it with the release it was placed with)");
    assert_eq!(seen(&c, &cov), (false, false, false, false, false, 0), "another template: listed nowhere, not found by id");
}

/// The database of an older build: the order (state `s`) created under the retired template `r`.
///
/// Both what an older build stored change: the template the order is recorded under, and the
/// script of its UTXO, which that template's script hashed to. The indexer reads a spend of a
/// tracked output against the stored script (finding K-H1), so a retired cancel only matches it.
fn record_under(c: &Ctx, cov: &Hash32, r: &kob_protocol::retired::RetiredTemplate, s: &AnyState) {
    let spk = kobd::script::p2sh_spk(&r.redeem(&r.encode_state(s).unwrap()).unwrap());
    let g = c.hs.ingest.lock().unwrap();
    kobd::indexer::ids::intern(g.conn(), &r.hash).unwrap();
    g.conn()
        .execute(
            "UPDATE orders SET template_id = (SELECT id FROM ids WHERE h = ?1) WHERE covenant_id = ?2",
            rusqlite::params![&r.hash[..], &cov.0[..]],
        )
        .unwrap();
    let n = g
        .conn()
        .execute(
            "UPDATE order_utxos SET spk = ?1 WHERE spent_block IS NULL AND order_id = (SELECT id FROM orders WHERE covenant_id = ?2)",
            rusqlite::params![&spk, &cov.0[..]],
        )
        .unwrap();
    assert_eq!(n, 1, "the order's one unspent UTXO");
}

/// An order under a RETIRED template of the cancel-only table (`kob_protocol::retired`, the bid re-version's `KobBid` b995661f):
/// listed nowhere and offered to no matcher or keeper, like any template this build does not pin, but the single-order view
/// serves it, marked `cancel_only` and naming the retired template, so that its maker can find and cancel it (`kob cancel`).
#[tokio::test]
async fn an_order_of_a_retired_template_is_served_by_id_only_and_marked_cancel_only() {
    let c = Ctx::new();
    let b = bid(MAKER_A, 245_000_000);
    let value = b.escrow(10 * WHOLE, 3).unwrap() as u64;
    let create = c.w.create_tx(AnyState::KobBid(b.clone()), value, MAKER_A, 0);
    c.push(&[&create]).await;
    let cov = c.w.cov(&create, 0);
    assert!(reads::order(c.hs.ingest.lock().unwrap().conn(), &read_ctx(&c), &cov).unwrap().unwrap().cancel_only.is_none());
    let retired = kob_protocol::retired::retired().iter().find(|r| r.label() == "KobBid b995661f").unwrap();
    record_under(&c, &cov, retired, &AnyState::KobBid(b));
    let offered = |c: &Ctx| {
        let g = c.hs.ingest.lock().unwrap();
        let ids = |v: Vec<kobd::matcher::book::ListedOrder>| v.iter().any(|o| o.id() == cov.0);
        (ids(listed_orders(g.conn()).unwrap()), ids(unlisted_orders(g.conn()).unwrap()))
    };
    assert_eq!(offered(&c), (false, false), "neither listed nor offered to the keepers");
    let g = c.hs.ingest.lock().unwrap();
    let f = OrderFilter { maker: None, token: Some(Hash32(TOKEN_COV)), status: None };
    assert!(!reads::orders(g.conn(), &read_ctx(&c), &f, 100, None).unwrap().items.iter().any(|o| o.covenant_id == cov.to_hex()));
    let v = reads::order(g.conn(), &read_ctx(&c), &cov).unwrap().expect("the single-order view serves it");
    assert_eq!(v.cancel_only, Some(true));
    assert_eq!(v.template_hash, retired.hash_hex());
    assert!(v.state_known && v.current.is_some(), "its current UTXO and state are what its maker's cancel spends");
}

/// The maker's cancel of an order under a retired template is read through its `cancel(sig)` entry: the order reads
/// `cancelled` with a `cancel` event, not `closed` by an `unknown` spend. Both a delivery-row `KobBid` (legacy span) and a KRON
/// kind of the minimum-fill row.
#[tokio::test]
async fn the_makers_cancel_of_a_retired_template_order_reads_cancelled() {
    use kob_protocol::build::{Action, CancelOrder};
    use kob_protocol::tx::FeeOptions;
    for label in ["KobBid dfcd78f1", "KobBidKron 7cb4f6ab"] {
        let c = Ctx::new();
        let r = kob_protocol::retired::retired().iter().find(|r| r.label() == label).unwrap();
        let s = match r.kind {
            kob_protocol::artifacts::TemplateId::KobBid => AnyState::KobBid(bid(MAKER_A, 245_000_000)),
            _ => kron(AnyState::KobBid(bid(MAKER_A, 245_000_000))),
        };
        let value = match &s {
            AnyState::KobBid(b) | AnyState::KobBidKron(b) => b.escrow(10 * WHOLE, 3).unwrap() as u64,
            _ => unreachable!(),
        };
        let create = c.w.create_tx(s.clone(), value, MAKER_A, 0);
        c.push(&[&create]).await;
        let cov = c.w.cov(&create, 0);
        record_under(&c, &cov, r, &s);
        let cancel = c.w.sign(&Action::CancelOrder(CancelOrder {
            retired: Some(r.hash),
            prefund: None,
            order: c.w.order(&create, 0, s),
            custody: None,
            foreign: vec![],
            strays: vec![],
            tokens: vec![],
            funding: vec![c.w.coin(MAKER_A, 10)],
            change: None,
            replace: None,
            lock_time: 0,
            records: vec![],
            fee: FeeOptions::default(),
        }));
        c.push(&[&cancel]).await;
        assert_eq!(c.hs.status(&cov), "cancelled", "{label}");
        assert_eq!(c.hs.event_kinds(&cov), ["create", "cancel"], "{label}");
    }
}
