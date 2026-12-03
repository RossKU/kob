//! Tests in the script engine that the maker's `cancel` of a mode-1 bid may continue the bid in
//! place and still move its bought-custody, and that the bid then cannot be filled or refunded.
//!
//! `KobBid.cancel` checks only the maker's signature, and KCC-20 owner scheme 0x04 asks only that
//! the bid's covenant input be in the transaction. So a sweep-shaped spend that continues the bid
//! under the same script (same `bought`) may also spend its bought-custody and send it to the maker
//! with a stray. Every fill and the refund of a bid with `bought > 0` need a UTXO of exactly
//! `bought` units owned by the bid, so the continuation is stuck until such a UTXO exists again.
//! This is why the private-key frame counts the bought amount of a continuing own bid as a custody
//! (`web/src/kob/decode.ts`, `outputSideHoldings`; the web side of the same transaction is
//! `web/src/signer/frame-bought-sweep.test.ts`).
//!
//! Run: cargo test -p kob-tests --test bid_custody_swept -- --nocapture

#[path = "../../../kob-protocol/tests/common/mod.rs"]
mod fx;

use fx::pair::tutxo;
use fx::*;
use kaspa_consensus_core::tx::{Transaction, UtxoEntry};
use kob_protocol::artifacts::TemplateId;
use kob_protocol::build::{build, Action, Batch, BidDelivery, Leg, RefundOrder, SweepOrder};
use kob_protocol::state::{AnyState, BidState, MODE_ACCUMULATE};
use kob_protocol::tx::{finalize, sighash, sign_digest, sign_locally, Arg, BuiltTx, FinalizeOptions, OrderUtxo, SigPlan, TokenUtxo};
use kob_protocol::verify::execute;

const T: TemplateId = TemplateId::Kcc20Ref;
/// The bid's covenant id.
const W: [u8; 32] = [0xa1; 32];
/// What the bid has bought: its bought-custody holds exactly this.
const BOUGHT: i64 = 4 * WHOLE;

/// The maker's mode-1 bid holding `bought` in its bought-custody.
fn bid_with(bought: i64) -> BidState {
    BidState { mode: MODE_ACCUMULATE, bought, ..bid(MAKER_A, P245, T) }
}

fn order_of(s: &BidState) -> OrderUtxo<AnyState> {
    order(70, s.escrow(10 * WHOLE, 1).unwrap() as u64, W, 1_000, AnyState::KobBid(s.clone()))
}

/// A UTXO of `amount` units of the bid's token owned by the bid (scheme 0x04, no borrowing).
fn owned_by_bid(tag: u8, amount: i64) -> TokenUtxo {
    tutxo(T, TOKEN_COV, tag, amount, W, true)
}

fn signed(built: &BuiltTx) -> (Transaction, Vec<UtxoEntry>) {
    let sigs = sign_locally(built, &keys()).unwrap();
    finalize(built, &sigs, FinalizeOptions { tighten_budgets: false }).unwrap().tx.to_tx().unwrap()
}

/// `built` with its order input (input 0) spending `real` instead of the state it was built for,
/// every output under the old script moved to `real`'s, and every signature made again.
fn as_order(built: &BuiltTx, real: &BidState) -> (Transaction, Vec<UtxoEntry>) {
    let (mut tx, mut entries) = signed(built);
    let real = AnyState::KobBid(real.clone());
    let old = entries[0].script_public_key.clone();
    entries[0].script_public_key = real.spk();
    for o in tx.outputs.iter_mut().filter(|o| o.script_public_key == old) {
        o.script_public_key = real.spk();
    }
    let mut plans = built.plans.clone();
    let SigPlan::Entry { state, .. } = &mut plans[0] else { panic!("input 0 is the order's entry") };
    *state = real.encode();
    let keys = keys();
    for (i, p) in plans.iter().enumerate() {
        let sig = p.signer().map(|k| sign_digest(&keys[&k], &sighash(&tx, &entries, i)).unwrap());
        tx.inputs[i].signature_script = p.sigscript(sig.as_deref()).unwrap();
    }
    (tx, entries)
}

fn engine_ok(tx: &Transaction, entries: &[UtxoEntry]) -> bool {
    execute(tx, entries, false).unwrap().iter().all(|x| x.is_ok())
}

/// The maker's sweep of its bid W (`bought = BOUGHT`) in place, which spends W's real
/// bought-custody and a 1-unit UTXO an attacker sent to W's id, and sends both to the maker.
fn sweep_moving_the_custody() -> (Transaction, Vec<UtxoEntry>) {
    // The builder refuses to sweep the bought-custody, so the spend is built for a bid of another
    // `bought` (whose custody these UTXOs are not) and then made a spend of W.
    let decoy = bid_with(BOUGHT + 1);
    let req = SweepOrder {
        order: order_of(&decoy),
        strays: vec![owned_by_bid(72, BOUGHT), owned_by_bid(76, 1)],
        foreign: vec![],
        funding: vec![key_utxo(3, MAKER_A, 10 * KAS)],
        change: None,
        token_carrier: None,
        lock_time: 0,
        records: vec![],
        fee: fee(),
    };
    let real = SweepOrder { order: order_of(&bid_with(BOUGHT)), ..req.clone() };
    let e = build(&Action::SweepOrder(real)).expect_err("the builder never sweeps the bought-custody").to_string();
    assert!(e.contains("bought-custody"), "{e}");
    as_order(&build(&Action::SweepOrder(req)).unwrap(), &bid_with(BOUGHT))
}

/// A refund of W after its expiry, built for a bid holding `custody`'s amount and spent as W.
fn refund_with(custody: TokenUtxo) -> (Transaction, Vec<UtxoEntry>) {
    let s = bid_with(custody.state.amount());
    let r = RefundOrder {
        order: order_of(&s),
        custody: None,
        prefund: None,
        bought_custody: Some(custody),
        foreign: vec![],
        lock_time: EXPIRY as u64,
        funding: vec![key_utxo(4, KEEPER, 5 * KAS)],
        change: Some(pk(KEEPER)),
        fee: fee(),
    };
    as_order(&build(&Action::RefundOrder(r)).unwrap(), &bid_with(BOUGHT))
}

/// A sale of one whole token into W, built for a bid holding `custody`'s amount and spent as W.
fn fill_with(custody: Option<TokenUtxo>, bought: i64) -> Result<(Transaction, Vec<UtxoEntry>), String> {
    let b = Batch {
        lock_time: NOW,
        legs: vec![Leg::Bid {
            order: OrderUtxo { utxo: order_of(&bid_with(bought)).utxo, state: bid_with(bought) },
            amount: WHOLE,
            t: None,
            delivery: Some(BidDelivery { custody, receive: None, form: None }),
        }],
        updates: vec![],
        taker_tokens: vec![tutxo(T, TOKEN_COV, 80, WHOLE, pk(TAKER), false)],
        taker: Some(pk(TAKER)),
        taker_token_carrier: taker_carrier(),
        keep_surplus: vec![],
        keep_carrier: None,
        receivers: vec![],
        payments: vec![],
        funding: vec![key_utxo(12, TAKER, 1_000 * KAS)],
        change: Some(pk(TAKER)),
        records: vec![],
        fee: fee(),
    };
    let built = build(&Action::Batch(b)).map_err(|e| e.to_string())?;
    Ok(as_order(&built, &bid_with(BOUGHT)))
}

/// The engine accepts the sweep that moves the bought-custody: W continues under the same script
/// with `bought = BOUGHT`, and the custody's units reach the maker.
#[test]
fn a_sweep_in_place_may_move_the_bought_custody() {
    let (tx, entries) = sweep_moving_the_custody();
    let r = execute(&tx, &entries, false).unwrap();
    assert!(r.iter().all(|x| x.is_ok()), "the maker's cancel continues W and moves its bought-custody: {r:?}");
    assert_eq!(tx.outputs[0].script_public_key, entries[0].script_public_key, "W continues unchanged");
    assert_eq!(tx.outputs[0].covenant.unwrap().covenant_id.as_bytes(), W);
    let to_maker = maker_plain_spk(BOUGHT + 1);
    assert!(tx.outputs.iter().any(|o| o.script_public_key == to_maker), "the custody and the stray reach the maker");
    // control: the maker's signature is what lets it pass
    let (mut forged, _) = sweep_moving_the_custody();
    forged.inputs[0].signature_script = SigPlan::Entry {
        template: AnyState::KobBid(bid_with(BOUGHT)).template_id(),
        state: AnyState::KobBid(bid_with(BOUGHT)).encode(),
        entry: "cancel".into(),
        args: vec![Arg::Sig(pk(MAKER_B))],
    }
    .sigscript(Some(&sign_digest(&sk(MAKER_B), &sighash(&forged, &entries, 0)).unwrap()))
    .unwrap();
    assert!(!engine_ok(&forged, &entries), "only the maker's key signs W's cancel");
}

/// The P2SH script of a plain UTXO of `amount` units of the bid's token held by the maker.
fn maker_plain_spk(amount: i64) -> kaspa_consensus_core::tx::ScriptPublicKey {
    tutxo(T, TOKEN_COV, 0, amount, pk(MAKER_A), false).state.spk_with(kob_protocol::artifacts::token_template(T))
}

/// After that sweep nothing at W's id holds `BOUGHT`. No fill and no refund of the continuation
/// can then be built, and the engine refuses both when a 1-unit UTXO at W's id stands in for the
/// custody. A twin of the custody's exact state makes the refund pass again.
#[test]
fn the_continuation_cannot_be_filled_or_refunded_without_its_bought_custody() {
    // the builder needs the bought-custody for both
    let e = fill_with(None, BOUGHT).expect_err("no fill without the bought-custody");
    assert!(e.contains("custody"), "{e}");
    let refund = RefundOrder {
        order: order_of(&bid_with(BOUGHT)),
        custody: None,
        prefund: None,
        bought_custody: None,
        foreign: vec![],
        lock_time: EXPIRY as u64,
        funding: vec![key_utxo(4, KEEPER, 5 * KAS)],
        change: Some(pk(KEEPER)),
        fee: fee(),
    };
    let e = build(&Action::RefundOrder(refund.clone())).expect_err("no refund without the bought-custody").to_string();
    assert!(e.contains("bought-custody"), "{e}");
    let one = RefundOrder { bought_custody: Some(owned_by_bid(90, 1)), ..refund };
    assert!(build(&Action::RefundOrder(one)).is_err(), "a 1-unit UTXO is not the bought-custody");
    // the engine: a 1-unit UTXO owned by W does not stand in for the custody
    let (tx, entries) = refund_with(owned_by_bid(90, 1));
    let r = execute(&tx, &entries, false).unwrap();
    assert!(r[0].is_err(), "W's refund needs exactly BOUGHT at its id: {r:?}");
    let (tx, entries) = fill_with(Some(owned_by_bid(90, 1)), 1).unwrap();
    let r = execute(&tx, &entries, false).unwrap();
    assert!(r.iter().any(|x| x.is_err()), "W's fill needs exactly BOUGHT at its id: {r:?}");
    // control: a twin of the custody's exact state is accepted as the custody
    let (tx, entries) = refund_with(owned_by_bid(91, BOUGHT));
    assert!(engine_ok(&tx, &entries), "a UTXO of the custody's exact state refunds W");
    let (tx, entries) = fill_with(Some(owned_by_bid(91, BOUGHT)), BOUGHT).unwrap();
    assert!(engine_ok(&tx, &entries), "a UTXO of the custody's exact state fills W");
}
