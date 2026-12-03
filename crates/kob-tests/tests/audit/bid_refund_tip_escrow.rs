//! Tests in the script engine that a bid placed with `expiryDaa = 0` is refunded at once by anyone,
//! who keeps up to its `refundTip` of the escrow.
//!
//! `KobBid.refund` is due at the earlier of the expiry and 90 days idle, and its only value rule is
//! `outputs[self].value + refundTip >= inputs[self].value`. The protocol's check of a new order
//! bounds neither. So a refund tip of nearly the whole escrow hands the escrow to the first
//! refunder, with no signature of the maker. This is why the private-key frame caps the refund tip
//! of every order it signs (`web/src/signer/terms.ts`; the web side is
//! `web/src/signer/frame-terms.test.ts`).
//!
//! Run: cargo test -p kob-tests --test bid_refund_tip_escrow -- --nocapture

#[path = "../../../kob-protocol/tests/common/mod.rs"]
mod fx;

use fx::*;
use kob_protocol::artifacts::TemplateId;
use kob_protocol::build::{build, check_new_order, Action, RefundOrder};
use kob_protocol::script::p2pk_spk;
use kob_protocol::state::{AnyState, BidState};
use kob_protocol::tx::{finalize, sign_locally, FinalizeOptions};
use kob_protocol::verify::execute;

const T: TemplateId = TemplateId::Kcc20Ref;
/// The bid's covenant id.
const W: [u8; 32] = [0xa1; 32];
/// What the maker gets back: 0.2 KAS.
const LEFT: i64 = 20_000_000;
/// The DAA score of the bid's UTXO, and of the refund.
const PLACED: u64 = 1_000;

#[test]
fn a_bid_with_expiry_0_is_refunded_at_once_and_the_refunder_keeps_the_tip() {
    let base = bid(MAKER_A, P245, T);
    let value = base.escrow(10 * WHOLE, 1).unwrap();
    let s = BidState { expiry_daa: 0, refund_tip: value - LEFT, ..base };
    let state = AnyState::KobBid(s);
    check_new_order(&state).expect("the protocol accepts the placement");
    let r = RefundOrder {
        order: order(70, value as u64, W, PLACED, state),
        custody: None,
        prefund: None,
        bought_custody: None,
        foreign: vec![],
        lock_time: PLACED,
        funding: vec![key_utxo(4, KEEPER, 5 * KAS)],
        change: Some(pk(KEEPER)),
        fee: fee(),
    };
    let built = build(&Action::RefundOrder(r)).unwrap();
    let sigs = sign_locally(&built, &keys()).unwrap();
    let (tx, entries) = finalize(&built, &sigs, FinalizeOptions { tighten_budgets: false }).unwrap().tx.to_tx().unwrap();
    let results = execute(&tx, &entries, false).unwrap();
    assert!(results.iter().all(|x| x.is_ok()), "the refund at the bid's own DAA score is valid: {results:?}");
    // the maker's output at the order's index holds what is left, and the refunder's change the tip
    assert!(built.sign.iter().all(|x| x.pubkey != pk(MAKER_A)), "the maker signs nothing");
    assert_eq!(tx.outputs[0].value as i64, LEFT);
    assert_eq!(tx.outputs[0].script_public_key, p2pk_spk(&pk(MAKER_A)));
    let keeper: i64 = tx.outputs.iter().filter(|o| o.script_public_key == p2pk_spk(&pk(KEEPER))).map(|o| o.value as i64).sum();
    assert!(keeper > value - LEFT, "the refunder keeps the tip: {keeper}");
}
