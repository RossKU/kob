//! Tests in the script engine that a take may also fill the taker's own resting ask, with no
//! signature of its maker, and leave that ask's whole custody in another ask it fills.
//!
//! On chain anyone may fill a KobAsk (`settle` with n > 0), and the fill also authorises the
//! order's custody, because KCC-20 owner scheme 0x04 asks only that the order's covenant input be
//! in the transaction. A full fill pins the maker's payout at output i and no token output. So a
//! transaction that partly fills an ask X of key K and fully fills an ask O of the wallet W can pay
//! O's all-in from W's coins back to W and send O's custody to a token output owned by X: a stray
//! of X, which only K can cancel out. The wallet signs only its own coin. This is why the
//! private-key frame refuses an unsigned order of the wallet next to a take
//! (`web/src/signer/shapes.ts`, `ownOrderUnsigned`; the web side of the same transaction is
//! `web/src/signer/frame-own-fill.test.ts`).
//!
//! Run: cargo test -p kob-tests --test own_order_fill -- --nocapture

#[path = "../../../kob-protocol/tests/common/mod.rs"]
mod fx;

use fx::*;
use kaspa_consensus_core::tx::{Transaction, TransactionOutput, UtxoEntry};
use kob_protocol::artifacts::{token_template, TemplateId};
use kob_protocol::build::{build, Action, Batch, Leg};
use kob_protocol::script::p2pk_spk;
use kob_protocol::state::{AskState, Kcc20State, TokenState, SCHEME_COVID};
use kob_protocol::tx::{finalize, sighash, sign_digest, sign_locally, FinalizeOptions, SigPlan};
use kob_protocol::verify::execute;

/// The ask X of the attacker's key K.
const X: u8 = 0xa1;
/// The wallet's own resting ask O.
const O: u8 = 0xa2;
/// What the wallet buys from X, and O's whole custody, in base units.
const BOUGHT: i64 = 4 * WHOLE;
const HELD: i64 = 7 * WHOLE;

/// A take by the wallet (`TAKER`) of 4 whole tokens from X of `MAKER_A`, and a full fill of the
/// wallet's own ask O, built, signed and assembled as the builder makes it.
fn honest() -> (Vec<SigPlan>, Transaction, Vec<UtxoEntry>) {
    let t3 = TemplateId::Kcc20Ref;
    let own = AskState { amount_left: HELD, ..ask(TAKER, P250, t3) };
    let batch = Batch {
        lock_time: NOW,
        legs: vec![
            Leg::Ask {
                order: order(10, carrier(), cov(X), 1_000, ask(MAKER_A, P250, t3)),
                custody: custody(11, 10, cov(X), 1_000),
                amount: BOUGHT,
                t: None,
            },
            Leg::Ask {
                order: order(13, carrier(), cov(O), 1_000, own),
                custody: custody(14, 7, cov(O), 1_000),
                amount: HELD,
                t: None,
            },
        ],
        updates: vec![],
        taker_tokens: vec![],
        taker: None,
        taker_token_carrier: taker_carrier(),
        keep_surplus: vec![],
        keep_carrier: None,
        receivers: vec![],
        payments: vec![],
        funding: vec![key_utxo(12, TAKER, 1_000 * KAS)],
        change: None,
        records: vec![],
        fee: fee(),
    };
    let built = build(&Action::Batch(batch)).unwrap();
    let sigs = sign_locally(&built, &keys()).unwrap();
    let signed = finalize(&built, &sigs, FinalizeOptions { tighten_budgets: false }).unwrap();
    let (tx, entries) = signed.tx.to_tx().unwrap();
    (built.plans, tx, entries)
}

/// The honest take with `stray` of the wallet's tokens sent instead to a token output owned by X,
/// the leader's next states saying so, `o_payout` paid at O's output, and the wallet's coin signed
/// again by `coin_key`.
fn shaped(stray: i64, o_payout: [u8; 32], coin_key: u8) -> (Transaction, Vec<UtxoEntry>, usize) {
    let (plans, mut tx, entries) = honest();
    let tpl = token_template(TemplateId::Kcc20Ref);
    let leader = plans.iter().position(|p| matches!(p, SigPlan::TokenLeader { .. })).unwrap();
    let o = entries.iter().position(|e| e.covenant_id.map(|c| c.as_bytes()) == Some(cov(O))).unwrap();
    let SigPlan::TokenLeader { template, state, next_states, witness } = plans[leader].clone() else { unreachable!() };
    let k = next_states.iter().position(|s| s.owner == pk(TAKER)).unwrap();
    assert_eq!(next_states[k].amount, BOUGHT + HELD, "the builder gives the taker both fills");
    let mut next = next_states.clone();
    next[k].amount = BOUGHT;
    next.insert(k + 1, Kcc20State::custody(stray, cov(X), EXT));
    assert_eq!(next[k + 1].owner_scheme, SCHEME_COVID);
    // the k-th next state is the k-th output of the token group
    let group: Vec<usize> =
        (0..tx.outputs.len()).filter(|&j| tx.outputs[j].covenant.is_some_and(|c| c.authorizing_input as usize == leader)).collect();
    let to = group[k];
    tx.outputs[to].script_public_key = TokenState::Kcc20(next[k].clone()).spk_with(tpl);
    let binding = tx.outputs[to].covenant;
    tx.outputs
        .insert(to + 1, TransactionOutput::with_covenant(carrier(), TokenState::Kcc20(next[k + 1].clone()).spk_with(tpl), binding));
    let change = tx.outputs.iter().rposition(|u| u.script_public_key == p2pk_spk(&pk(TAKER)) && u.covenant.is_none()).unwrap();
    tx.outputs[change].value -= carrier();
    tx.outputs[o].script_public_key = p2pk_spk(&o_payout);
    tx.inputs[leader].signature_script = SigPlan::TokenLeader { template, state, next_states: next, witness }.sigscript(None).unwrap();
    let coin = plans.iter().position(|p| matches!(p, SigPlan::P2pk { .. })).unwrap();
    let sig = sign_digest(&sk(coin_key), &sighash(&tx, &entries, coin)).unwrap();
    tx.inputs[coin].signature_script = plans[coin].sigscript(Some(&sig)).unwrap();
    (tx, entries, o)
}

/// The take shape the private-key frame must refuse: the engine accepts it. O ends, its all-in goes
/// from the wallet's coin back to the wallet at O's own output, and its whole custody becomes a
/// stray of X. The wallet signs only its coin, never O.
#[test]
fn a_take_may_fill_the_wallets_own_ask_and_leave_its_custody_in_the_taken_ask() {
    // The budgets are not what this shows, so they are not enforced.
    let (tx, entries, o) = shaped(HELD, pk(TAKER), TAKER);
    let r = execute(&tx, &entries, false).unwrap();
    assert!(r.iter().all(|x| x.is_ok()), "the take with the wallet's ask left in X is valid on chain: {r:?}");
    assert!(tx.outputs.iter().any(|u| u.script_public_key
        == TokenState::Kcc20(Kcc20State::custody(HELD, cov(X), EXT)).spk_with(token_template(TemplateId::Kcc20Ref))));
    // controls: O pins its payout to its maker, the program conserves the amount, and the coin
    // needs the wallet's signature
    let r = execute(&shaped(HELD, pk(MAKER_A), TAKER).0, &entries, false).unwrap();
    assert!(r[o].is_err() && r.iter().enumerate().all(|(i, x)| i == o || x.is_ok()), "O's payout goes only to its maker: {r:?}");
    let (short, entries_short, _) = shaped(HELD - 1, pk(TAKER), TAKER);
    let r = execute(&short, &entries_short, false).unwrap();
    assert!(r.iter().any(|x| x.is_err()), "the token program conserves the amount: {r:?}");
    let r = execute(&shaped(HELD, pk(TAKER), MAKER_A).0, &entries, false).unwrap();
    assert!(r.iter().filter(|x| x.is_err()).count() == 1, "only the wallet's key signs its coin: {r:?}");
}
