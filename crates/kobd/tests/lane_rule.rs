//! The lane rule (R9-K, `docs/spec/indexer-lanes.md`): KOB state is created only by native-lane transactions, and a
//! transaction on any other lane (a KIP-21 user lane) can only end what the index tracks.
//!
//! - An order of a template that does not pin the native lane (a retired one) spent on a user lane is closed with the
//!   reason `spent_on_other_lane`, the spending transaction and what the spend left under the order's covenant id (its
//!   remainder, with the state the processor proves from its script).
//! - A user-lane spend of an order of a pinned template, or of a custody without its order, cannot exist on chain: it
//!   changes nothing.
//! - A holding spent on a user lane is marked spent by that transaction; tokens received there are not shown, and a
//!   later native transfer of them (to oneself) brings them back into view.

mod common;

use common::*;
use kob_protocol::artifacts::{token_template, TemplateId};
use kob_protocol::build::*;
use kob_protocol::family::Family;
use kob_protocol::state::*;
use kob_protocol::tx::*;
use kobd::hex::{Hash32, HexBytes};
use kobd::indexer::reads::{self, HoldingFilter, HoldingView};
use kobd::rpc::types::Tx;
use kobd::testkit::*;

/// The user lane every test transaction here goes on: namespace `02 00 00 07`.
const LANE: [u8; 4] = [2, 0, 0, 7];

/// Includes `w` in a block as a transaction on [`LANE`] and lets the indexer follow.
async fn push_wire_on_lane(c: &Ctx, mut w: Tx) {
    let mut sub = [0u8; 20];
    sub[..4].copy_from_slice(&LANE);
    w.subnetwork_id = Some(HexBytes(sub.to_vec()));
    c.w.include_with(&c.hs.node, &[], vec![w]);
    c.hs.sync().await;
}

/// Includes `t` in a block as a transaction on [`LANE`] and lets the indexer follow.
async fn push_on_lane(c: &Ctx, t: &SignedTx) {
    c.w.note_daa(&[t], c.hs.node.tip_daa() + 1);
    push_wire_on_lane(c, wire_tx(&t.tx)).await;
}

/// Moves the order `cov` to a retired `KobAsk` template, as a store carried over a template change holds an order
/// placed before it. Such a template does not pin the native lane.
fn retire(c: &Ctx, cov: &Hash32) {
    let r = kob_protocol::retired::retired().iter().find(|r| r.kind == TemplateId::KobAsk).expect("a retired KobAsk");
    let g = c.hs.ingest.lock().unwrap();
    g.conn().execute("INSERT OR IGNORE INTO ids (h) VALUES (?1)", [&r.hash[..]]).unwrap();
    g.conn()
        .execute("UPDATE orders SET template_id = (SELECT id FROM ids WHERE h = ?1) WHERE covenant_id = ?2", [&r.hash[..], &cov.0[..]])
        .unwrap();
}

/// An ask of 10 whole tokens placed on the native lane, and a fill of 4 of them, not included.
async fn ask_and_fill(c: &Ctx) -> (SignedTx, Hash32, AskState, SignedTx) {
    let a = ask(MAKER_A, P250);
    let create = c.w.create_tx(AnyState::KobAsk(a.clone()), CARRIER, MAKER_A, 10 * WHOLE);
    c.push(&[&create]).await;
    let cov = c.w.cov(&create, 0);
    assert_eq!(c.hs.status(&cov), "open");
    let custody = c.w.token_at(&create, 1, Kcc20State::custody(10 * WHOLE, cov.0, EXT));
    let leg = Leg::Ask { order: c.w.order(&create, 0, a.clone()), custody, amount: 4 * WHOLE, t: None };
    let fill = c.w.sign(&Action::Batch(batch(&c.w, c.daa(), vec![leg])));
    (create, cov, a, fill)
}

/// Whether the custody of the ask placed by `create` (its output 1) is live in the store.
fn custody_live(c: &Ctx, create: &SignedTx) -> bool {
    c.hs.query::<i64>("SELECT COUNT(*) FROM token_utxos WHERE txid = ?1 AND idx = 1 AND spent_block IS NULL", [&create.tx.id[..]]) == 1
}

/// A taker fills 4 of the 10 whole tokens of an ask of a retired template through a user-lane transaction: a real
/// trade at the maker's price, which anyone can make. The index closes the order (it creates no state from a user
/// lane), with the reason, the spending transaction and the remainder: 6 whole tokens under the same covenant id, the
/// state proven from the remainder's script. The closed row makes nobody sign anything: a closed order is in no book
/// and no matcher plans it.
#[tokio::test]
async fn an_order_of_a_retired_template_filled_on_a_user_lane_is_closed_with_its_remainder() {
    let c = Ctx::new();
    let (_, cov, a, fill) = ask_and_fill(&c).await;
    retire(&c, &cov);
    push_on_lane(&c, &fill).await;

    assert_eq!(c.hs.status(&cov), "closed", "no state is followed past a user lane");
    let a6 = AskState { amount_left: 6 * WHOLE, ..a };
    let oi = find_cov(&fill, &cov).unwrap();
    let v = view(&c, &cov);
    assert!(v.current.is_none() && v.custody.as_ref().is_none_or(|cv| cv.utxo.is_none()), "nothing live is shown");
    let end = v.lane_end.clone().expect("the lane end on the view");
    assert_eq!(end["reason"], "spent_on_other_lane");
    assert_eq!(end["lane"], "02000007");
    assert_eq!(end["txid"], Hash32(fill.tx.id).to_hex());
    let rem = &end["remainder"][0];
    assert_eq!(rem["index"], oi);
    assert_eq!(rem["amount_left"], (6 * WHOLE).to_string());
    let state_hex = rem["state"].as_str().expect("the remainder's state, proven from its script");
    assert_eq!(state_hex, kobd::hex::encode(&AnyState::KobAsk(a6).encode()));
}

/// Every entry of a pinned template refuses a user lane, and a custody whose borrowing is disabled is released only
/// next to an input of its order's covenant. So a user-lane fill of a pinned order, and a user-lane spend of a custody
/// without its order, are made up by the node that serves them: neither closes the order, unlists it or ends its
/// custody.
#[tokio::test]
async fn a_user_lane_spend_that_cannot_exist_changes_no_order() {
    let c = Ctx::new();
    let (create, cov, _, fill) = ask_and_fill(&c).await;
    let ignored = kobd::indexer::processor::impossible_other_lane_total();
    push_on_lane(&c, &fill).await;
    assert_eq!(c.hs.status(&cov), "open", "a pinned order is not spent on a user lane");
    assert!(kobd::indexer::processor::impossible_other_lane_total() > ignored, "the ignored spend is counted for /v1/health");
    assert!(custody_live(&c, &create));

    // the custody alone, without the order's output, on an order whose template does not pin the lane
    retire(&c, &cov);
    let mut w = wire_tx(&fill.tx);
    w.inputs.retain(|i| !(i.previous_outpoint.transaction_id == Hash32(create.tx.id) && i.previous_outpoint.index == 0));
    assert!(w.inputs.iter().any(|i| i.previous_outpoint.transaction_id == Hash32(create.tx.id)), "the custody input stays");
    w.verbose_data.transaction_id.0[0] ^= 1;
    push_wire_on_lane(&c, w).await;
    assert_eq!(c.hs.status(&cov), "open", "a custody is not spent without its order");
    assert!(custody_live(&c, &create));
    assert!(view(&c, &cov).lane_end.is_none());
}

fn holdings(c: &Ctx, key: u8, spent: bool) -> Vec<HoldingView> {
    let g = c.hs.ingest.lock().unwrap();
    let ctx = reads::ReadCtx { node_daa: Some(c.daa()), settle_depth_daa: 100, now_unix: None };
    let f = HoldingFilter { owner: Some(pk(key).to_vec()), token: None, include_spent: spent };
    reads::holdings(g.conn(), &ctx, &f, 100, None).unwrap().items
}

/// A transfer of `amount` from `input` (owned by `sender`) to `to`, change back to the sender; not included.
fn send_tx(c: &Ctx, input: TokenUtxo, sender: u8, to: u8, amount: i64) -> (SignedTx, TokenUtxo, TokenUtxo) {
    let total = input.state.amount();
    let req = SendTokens {
        token: TokenRef { covenant_id: TOKEN_COV, program: T3 },
        tokens: vec![input],
        recipients: vec![TokenRecipient { pubkey: pk(to), amount, carrier: CARRIER }],
        token_change: Some(pk(sender)),
        token_change_carrier: CARRIER,
        funding: vec![c.w.coin(sender, 100)],
        records: vec![],
        change: None,
        fee: FeeOptions::default(),
    };
    let tx = c.w.sign(&Action::SendTokens(req));
    // the DAA its block will have (the next one), for the UTXOs taken from it
    c.w.note_daa(&[&tx], c.hs.node.tip_daa() + 1);
    let tpl = token_template(T3);
    let at = |st: &TokenState| {
        let spk = spk_to_string(&st.spk_with(tpl));
        tx.tx.outputs.iter().position(|o| o.script_public_key == spk).expect("output of the state")
    };
    let got = TokenState::user(Family::Kcc20, amount, pk(to), EXT);
    let change = TokenState::user(Family::Kcc20, total - amount, pk(sender), EXT);
    let (gi, ci) = (at(&got), at(&change));
    let (g, ch) = (c.w.token_at(&tx, gi, got), c.w.token_at(&tx, ci, change));
    (tx, g, ch)
}

/// A holding spent on a user lane is marked spent by that transaction; what the transaction sends is not shown (not
/// the recipient's tokens, not the sender's change); a later native transfer of the received tokens to oneself shows
/// them again, proven from that native transaction.
#[tokio::test]
async fn a_holding_spent_on_a_user_lane_ends_and_tokens_received_there_return_with_a_native_transfer() {
    let c = Ctx::new();
    let tok = c.w.token_for(Family::Kcc20, TAKER, 1_000);
    let (tx1, got, _) = send_tx(&c, tok, TAKER, MAKER_A, 300);
    c.push(&[&tx1]).await;
    assert_eq!(holdings(&c, MAKER_A, false).len(), 1);

    let (tx2, to_b, _) = send_tx(&c, got, MAKER_A, MAKER_B, 100);
    push_on_lane(&c, &tx2).await;
    assert!(holdings(&c, MAKER_A, false).is_empty(), "the 300 are spent, the change of 200 is not shown");
    let spent = holdings(&c, MAKER_A, true);
    assert_eq!(spent.len(), 1);
    assert_eq!(spent[0].spent_txid.as_deref(), Some(Hash32(tx2.tx.id).to_hex().as_str()), "spent by the user-lane transaction");
    assert!(holdings(&c, MAKER_B, true).is_empty(), "tokens received on a user lane are not shown");

    // MAKER_B moves them to itself on the native lane: proven from that transaction, they are shown again
    let (tx3, _, _) = send_tx(&c, to_b, MAKER_B, MAKER_B, 40);
    c.push(&[&tx3]).await;
    let b: Vec<String> = holdings(&c, MAKER_B, false).iter().map(|v| v.amount.clone()).collect();
    assert_eq!(b.len(), 2, "{b:?}");
    assert!(b.contains(&"40".to_string()) && b.contains(&"60".to_string()), "{b:?}");
}

/// A store rebuilt from its record log under the lane rule comes out identical: the user-lane transaction is logged as
/// such (record-log format 6, `TxRecord::lane`), so the replay ignores the fill of a pinned order again instead of
/// reading it as a native fill. (A log an earlier build wrote holds no lane: its records replay as they were read then.)
#[tokio::test]
async fn a_store_rebuilt_from_its_record_log_reads_a_user_lane_spend_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let (log, _) = kobd::indexer::recordlog::RecordLog::open(dir.path(), 1 << 20, 0).unwrap();
    let c = Ctx::with(Harness::new(conn(), Some(log)));
    let (_, cov, _, fill) = ask_and_fill(&c).await;
    push_on_lane(&c, &fill).await;
    assert_eq!(c.hs.status(&cov), "open");
    let live = c.hs.snapshot();
    drop(c);
    let fresh = kobd::indexer::db::open_memory("testnet-10").unwrap();
    let mut ing = kobd::indexer::ingest::Ingest::new(fresh, processor(), None).with_config(wide_window());
    let logged = kobd::indexer::recordlog::read_all(dir.path()).unwrap();
    ing.init_cursor(&kobd::indexer::ingest::Cursor { hash: logged.records[0].1.start, daa: 0 }).unwrap();
    ing.replay(logged.records).unwrap();
    assert_eq!(snapshot(ing.conn()), live);
}
