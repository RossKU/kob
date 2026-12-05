//! The payer of a fill through the real write path, as `GET /v1/fills?payer=` reads it: a wallet's
//! direct take (the wallet's key is the taker and its own coin funds the transaction, as the web
//! builds a take) has the wallet as payer, whether it buys from an ask or sells its own tokens into
//! a bid (a token input of the wallet's then sits in the transaction too); an executor's match of
//! two makers' orders has the executor as payer. The makers are never the payer.

mod common;

use common::*;
use kob_protocol::build::*;
use kob_protocol::state::*;
use kob_protocol::tx::SignedTx;
use kobd::indexer::reads::{self, EventView, ReadCtx};
use kobd::testkit::*;

/// The fills key `key` paid for, newest first.
fn paid_by(c: &Ctx, key: u8) -> Vec<EventView> {
    let ctx = ReadCtx { node_daa: None, settle_depth_daa: 100, now_unix: None };
    let g = c.hs.ingest.lock().unwrap();
    reads::fills_by_payer(g.conn(), &ctx, &reads::payer_script(&pk(key)).unwrap(), None, None, None, 50).unwrap().items
}

/// (transaction, side) of each fill.
fn fills_of(v: &[EventView]) -> Vec<(String, i64)> {
    v.iter().map(|e| (e.txid.clone(), e.side.unwrap())).collect()
}

fn txid(t: &SignedTx) -> String {
    kobd::hex::encode(&t.tx.id)
}

#[tokio::test]
async fn a_wallets_take_is_paid_by_the_wallet_and_a_match_by_the_executor() {
    let c = Ctx::new();
    let (a, b) = (ask(MAKER_A, P250), bid(MAKER_B, P260));
    let create_a = c.w.create_tx(AnyState::KobAsk(a.clone()), CARRIER, MAKER_A, 10 * WHOLE);
    let create_b = c.w.create_tx(AnyState::KobBid(b.clone()), b.escrow(10 * WHOLE, 3).unwrap() as u64, MAKER_B, 0);
    c.push(&[&create_a, &create_b]).await;
    let (cov_a, cov_b) = (c.w.cov(&create_a, 0), c.w.cov(&create_b, 0));

    // 1. the wallet (TAKER) buys 4 whole tokens from the ask, funded by its own coin
    let custody = c.w.token_at(&create_a, 1, Kcc20State::custody(10 * WHOLE, cov_a.0, EXT));
    let leg = Leg::Ask { order: c.w.order(&create_a, 0, a.clone()), custody, amount: 4 * WHOLE, t: None };
    let take = c.w.sign(&Action::Batch(batch(&c.w, c.daa(), vec![leg])));
    c.push(&[&take]).await;

    // 2. the wallet sells 2 whole tokens of its own into the bid: its token input is spent with its coin
    let mut req = batch(
        &c.w,
        c.daa(),
        vec![Leg::Bid { order: c.w.order(&create_b, 0, b.clone()), amount: 2 * WHOLE, t: None, delivery: None }],
    );
    req.taker_tokens = vec![c.w.token(TAKER, 2 * WHOLE)];
    let sale = c.w.sign(&Action::Batch(req));
    c.push(&[&sale]).await;
    let tokens_in = sale.tx.inputs.iter().filter(|i| i.utxo.covenant_id == Some(TOKEN_COV)).count();
    assert_eq!(tokens_in, 1, "the wallet's token input is in the transaction");

    // 3. an executor (MATCHER) crosses what is left of the two makers' orders with its own coin
    let a6 = AskState { amount_left: 6 * WHOLE, ..a.clone() };
    let custody = c.w.token_at(&take, find_custody(&take, &cov_a, 6 * WHOLE).unwrap(), Kcc20State::custody(6 * WHOLE, cov_a.0, EXT));
    let legs = vec![
        Leg::Ask { order: c.w.order(&take, find_cov(&take, &cov_a).unwrap(), a6), custody, amount: 2 * WHOLE, t: None },
        Leg::Bid { order: c.w.order(&sale, find_cov(&sale, &cov_b).unwrap(), b.clone()), amount: 2 * WHOLE, t: None, delivery: None },
    ];
    let mut req = batch(&c.w, c.daa(), legs);
    req.taker = Some(pk(MATCHER));
    req.change = Some(pk(MATCHER));
    req.funding = vec![c.w.coin(MATCHER, 1000)];
    let matched = c.w.sign(&Action::Batch(req));
    c.push(&[&matched]).await;
    assert_eq!(c.hs.query::<i64>("SELECT COUNT(*) FROM order_events WHERE kind = 'fill'", []), 4);

    // the wallet paid for its two takes, newest first; the executor for both fills of its match
    let wallet = paid_by(&c, TAKER);
    assert_eq!(fills_of(&wallet), [(txid(&sale), 2), (txid(&take), 1)]);
    assert!(wallet.iter().all(|e| e.payer.as_deref() == Some(&kobd::hex::encode(&pk(TAKER))[..])));
    let executor = paid_by(&c, MATCHER);
    let mut sides: Vec<(String, i64)> = fills_of(&executor);
    sides.sort();
    assert_eq!(sides, [(txid(&matched), 1), (txid(&matched), 2)]);
    assert!(executor.iter().all(|e| e.payer.as_deref() == Some(&kobd::hex::encode(&pk(MATCHER))[..])));
    // the makers funded none of them
    assert!(paid_by(&c, MAKER_A).is_empty() && paid_by(&c, MAKER_B).is_empty());
}
