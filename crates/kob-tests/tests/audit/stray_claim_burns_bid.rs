//! Tests in the script engine that the maker's cancel of an ask may also spend the maker's own
//! resting bid, unsigned, and turn the bid's whole price into fee.
//!
//! A SIGHASH_ALL signature commits to every outpoint and every output, and to the script and the
//! amount of its own input only (rusty-kaspa `consensus/core/src/hashing/sighash.rs`,
//! `previous_outputs_hash` and `calc_schnorr_signature_hash`). So the wallet signs one transaction
//! for two worlds that share every outpoint and every output:
//! - the claimed one: the cancel of ask O with its custody C and a UTXO the app calls a zero-unit
//!   stray of O, worth a few KAS;
//! - the real one: the UTXO at that outpoint is the wallet's resting bid B. `KobBid.fill` needs no
//!   signature and pins the delivery and the refund of the remainder, not the price it pays for the
//!   tokens. The delivery is C's tokens on their way back to the wallet, and the price is fee.
//!
//! This is why the private-key frame admits an unsigned input next to a signed order only as that
//! order's custody or bought-custody, of exactly the state the order names and with a token amount
//! above zero (`web/src/signer/shapes.ts`, `unsignedNotAdmitted`; the web side of the same
//! transaction is `web/src/signer/frame-stray-claim.test.ts`).
//!
//! Run: cargo test -p kob-tests --test stray_claim_burns_bid -- --nocapture

#[path = "../../../kob-protocol/tests/common/mod.rs"]
mod fx;

use fx::*;
use kaspa_consensus_core::tx::{Transaction, TransactionId, TransactionInput, TransactionOutpoint, UtxoEntry};
use kaspa_consensus_core::Hash;
use kob_protocol::artifacts::{token_template, TemplateId};
use kob_protocol::build::{build, Action, CancelOrder};
use kob_protocol::state::{AnyState, AskState, BidState, Kcc20State, TokenState};
use kob_protocol::tx::{finalize, sighash, sign_digest, sign_locally, Arg, FinalizeOptions, SigPlan, Witness};
use kob_protocol::verify::execute;

/// The wallet W: maker of the ask O and of the bid B.
const W: u8 = MAKER_A;
/// The covenant ids of O and B.
const O: u8 = 0xa2;
const B: u8 = 0xb2;
/// O's custody, in base units: the delivery that ends B.
const Y: i64 = 7 * WHOLE;
/// The KAS the app claims for the stray.
const V: u64 = 20_000_000;
/// What the claimed transaction pays in fee beyond the honest cancel.
const EXTRA_FEE: u64 = 1_000_000;

fn bid_b() -> BidState {
    bid(W, P245, TemplateId::Kcc20Ref)
}

/// B's escrow: the price of Y at B's rate and one delivery carrier, nothing more.
fn escrow() -> u64 {
    bid_b().escrow(Y, 1).unwrap() as u64
}

/// The price B pays for Y: floor(Y * (price + tip) / scale).
fn all_in() -> u64 {
    let b = bid_b();
    ((Y as i128) * ((b.price + b.tip) as i128) / (b.scale as i128)) as u64
}

struct Worlds {
    real: Transaction,
    real_entries: Vec<UtxoEntry>,
    claimed: Transaction,
    claimed_entries: Vec<UtxoEntry>,
}

fn sum_in(e: &[UtxoEntry]) -> u64 {
    e.iter().map(|x| x.amount).sum()
}
fn sum_out(tx: &Transaction) -> u64 {
    tx.outputs.iter().map(|o| o.value).sum()
}

/// The honest cancel of O (inputs O, C; outputs Y to W and the change) reordered as C, X, O with
/// the change first, where X is B spent by `fill(Y, 0, 0, 0, 0)` in the real world and a zero-unit
/// stray of O in the claimed one. B is at input 1, so its delivery is output 1: the Y that C sends
/// back to W. Both worlds share every outpoint and output, and O is signed by `o_signer` over the
/// real one.
fn worlds(o_signer: u8) -> Worlds {
    let t3 = TemplateId::Kcc20Ref;
    let tpl = token_template(t3);
    let ask_o = AskState { amount_left: Y, ..ask(W, P250, t3) };
    let cancel = CancelOrder {
        retired: None,
        prefund: None,
        order: order(10, carrier(), cov(O), 1_000, AnyState::KobAsk(ask_o)),
        custody: Some(custody(11, Y / WHOLE, cov(O), 1_000)),
        foreign: vec![],
        strays: vec![],
        tokens: vec![],
        funding: vec![],
        change: None,
        replace: None,
        lock_time: 0,
        records: vec![],
        fee: fee(),
    };
    let built = build(&Action::CancelOrder(cancel)).unwrap();
    let sigs = sign_locally(&built, &keys()).unwrap();
    let (honest, honest_entries) = finalize(&built, &sigs, FinalizeOptions { tighten_budgets: false }).unwrap().tx.to_tx().unwrap();
    assert_eq!((honest.inputs.len(), honest.outputs.len()), (2, 2));
    let ys = TokenState::Kcc20(Kcc20State {
        amount: Y,
        owner: pk(W),
        owner_scheme: 0,
        borrow_scheme: 0,
        borrow_guard: [0; 32],
        extension_commitment: EXT,
    });
    assert_eq!(honest.outputs[0].script_public_key, ys.spk_with(tpl), "the honest cancel returns Y to W, plain");
    assert!(honest.outputs[0].value >= bid_b().delivery_carrier as u64, "that output carries B's delivery carrier");

    let b = AnyState::KobBid(bid_b());
    let fill = SigPlan::Entry {
        template: TemplateId::KobBid,
        state: b.encode(),
        entry: "fill".into(),
        args: vec![Arg::Bytes(Y.to_le_bytes().to_vec()), Arg::Int(0), Arg::Int(0), Arg::Int(0), Arg::Int(0)],
    };
    let outpoint = TransactionOutpoint { transaction_id: TransactionId::from_bytes([0x3b; 32]), index: 3 };
    let mut real = honest.clone();
    real.inputs = vec![
        honest.inputs[1].clone(),
        TransactionInput::new_with_compute_budget(outpoint, fill.sigscript(None).unwrap(), 0, 400),
        honest.inputs[0].clone(),
    ];
    let real_entries = vec![
        honest_entries[1].clone(),
        UtxoEntry::new(escrow(), b.spk(), 1_000, false, Some(Hash::from_bytes(cov(B)))),
        honest_entries[0].clone(),
    ];
    let mut token_out = honest.outputs[0].clone();
    token_out.covenant.as_mut().unwrap().authorizing_input = 0;
    let mut change = honest.outputs[1].clone();
    // the claimed fee is the honest one and a little more for the extra input
    change.value += V - EXTRA_FEE;
    real.outputs = vec![change, token_out];

    // the claimed world: input 1 a zero-unit stray of O, a delegator of the token after C
    let mut claimed = real.clone();
    let mut claimed_entries = real_entries.clone();
    let stray = Kcc20State::custody(0, cov(O), EXT);
    claimed_entries[1] =
        UtxoEntry::new(V, TokenState::Kcc20(stray.clone()).spk_with(tpl), 1_000, false, Some(Hash::from_bytes(TOKEN_COV)));
    claimed.inputs[1].signature_script =
        SigPlan::TokenDelegator { template: t3, state: stray, witness: Witness::CovenantId }.sigscript(None).unwrap();

    let o_sig = sign_digest(&sk(o_signer), &sighash(&real, &real_entries, 2)).unwrap();
    real.inputs[2].signature_script = built.plans[0].sigscript(Some(&o_sig)).unwrap();
    claimed.inputs[2].signature_script = real.inputs[2].signature_script.clone();
    Worlds { real, real_entries, claimed, claimed_entries }
}

/// The real transaction is valid on chain, O's signature holds in it although it was asked for
/// the claimed one, and B's price is the fee.
#[test]
fn a_cancel_may_spend_the_wallets_own_bid_claimed_as_a_zero_unit_stray_and_burn_its_price() {
    let w = worlds(W);
    // The digest O's signature commits to is the same in both worlds: the scripts and the amounts
    // of the inputs it does not sign are not in it.
    assert_eq!(sighash(&w.real, &w.real_entries, 2), sighash(&w.claimed, &w.claimed_entries, 2));
    assert_ne!(w.real_entries[1].amount, w.claimed_entries[1].amount);
    assert_ne!(w.real_entries[1].script_public_key, w.claimed_entries[1].script_public_key);
    // the claimed world is valid too: what the frame's own engine run sees
    let r = execute(&w.claimed, &w.claimed_entries, false).unwrap();
    assert!(r.iter().all(|x| x.is_ok()), "the claimed cancel with a zero-unit stray is valid: {r:?}");
    // The budgets are not what this shows, so they are not enforced.
    let r = execute(&w.real, &w.real_entries, false).unwrap();
    assert!(r.iter().all(|x| x.is_ok()), "the cancel with B filled by O's custody is valid on chain: {r:?}");
    let claimed_fee = sum_in(&w.claimed_entries) - sum_out(&w.claimed);
    let real_fee = sum_in(&w.real_entries) - sum_out(&w.real);
    assert_eq!(real_fee - claimed_fee, escrow() - V);
    assert!(real_fee >= all_in(), "B's price {} is in the fee {real_fee}", all_in());
    // no output holds B's escrow: the outputs are those of the honest cancel
    assert!(w.real.outputs.iter().all(|o| o.value < all_in()));
    // control: O's cancel needs W's signature
    let r = execute(&worlds(MAKER_B).real, &w.real_entries, false).unwrap();
    assert!(r[2].is_err(), "only W's key cancels O: {r:?}");
}
