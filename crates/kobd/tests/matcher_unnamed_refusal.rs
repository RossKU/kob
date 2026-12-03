//! Tests that a refusal that names no order (the pre-simulation fails the transaction, not an input
//! of it) costs the other orders of the tick at most the attempts that search for the order it
//! comes from. The engine leaves out half of the plan's fills at a time, a smaller plan that passes
//! is the batch, and the fills left out are planned in the next batches. The tick does not give up
//! the lowest-priority fills one by one until its attempts run out.

#[path = "matcher_common/mod.rs"]
mod common;

use std::collections::BTreeMap;

use common::pair::*;
use common::*;
use kob_protocol::state::PairState;
use kob_protocol::tx::{SignedTx, BLOCK_COMPUTE_LIMIT, BLOCK_STORAGE_LIMIT, BLOCK_TRANSIENT_LIMIT};
use kob_protocol::verify::{validate_signed, Validation};
use kobd::matcher::book::{outpoint, Clock, CovId, ListedOrder};
use kobd::matcher::chain;
use kobd::matcher::engine::{tick_with, TickInput, TickReport};
use kobd::matcher::family::Families;

/// Ten crossed books (tokens 0x60..0x69), a bid and an ask of 5 whole each.
fn ten_books(v: &mut Vec<ListedOrder>) {
    for k in 0..10u32 {
        let t = [0x60 + k as u8; 32];
        v.push(l_bid_of(400 + 2 * k, t, T8, 6, P260, 5 * WHOLE));
        v.push(l_ask_of(401 + 2 * k, t, T8, 7, P250, 5 * WHOLE));
    }
}

fn filled(r: &TickReport, id: u32) -> i64 {
    amount_in(r, cid(id))
}

fn ten_filled(r: &TickReport) -> usize {
    (0..20u32).filter(|i| filled(r, 400 + i) > 0).count()
}

/// A validator that refuses every transaction spending `op`, with a message that names no input.
fn refuse(op: ([u8; 32], u32)) -> impl Fn(&SignedTx) -> Result<Validation, String> {
    move |signed: &SignedTx| {
        if signed.tx.inputs.iter().any(|i| (i.transaction_id, i.index) == op) {
            return Err("engine: the transaction is refused".into());
        }
        validate_signed(signed).map_err(|e| e.to_string())
    }
}

#[test]
fn a_refusal_that_names_no_order_leaves_the_other_books_their_fills() {
    // a crossed book of token C whose ask the validator refuses, next to ten books
    let mut v = vec![l_bid_of(300, [0x5c; 32], T8, 6, P260, 5 * WHOLE), l_ask_of(301, [0x5c; 32], T8, 7, P250, 5 * WHOLE)];
    ten_books(&mut v);
    let b = book(v);
    let op = outpoint(&b.orders.iter().find(|o| o.id() == cid(301)).unwrap().order.utxo);
    let r = tick_with(&input(&b), &cfg(), &Families::default(), &signer(), &refuse(op));
    assert_eq!(ten_filled(&r), 20, "every order of the ten books is filled; anomalies {:?}", r.anomalies);
    assert_eq!(filled(&r, 301), 0);
    // the search costs a few attempts, not one attempt per order of the tick
    assert!(r.anomalies.len() <= 12, "{} refusals", r.anomalies.len());
}

#[test]
fn without_refusals_the_eleven_books_fill() {
    let mut v = vec![l_bid_of(300, [0x5c; 32], T8, 6, P260, 5 * WHOLE), l_ask_of(301, [0x5c; 32], T8, 7, P250, 5 * WHOLE)];
    ten_books(&mut v);
    let b = book(v);
    let r =
        tick_with(&input(&b), &cfg(), &Families::default(), &signer(), &|s: &SignedTx| validate_signed(s).map_err(|e| e.to_string()));
    assert_eq!(ten_filled(&r), 20);
    assert_eq!(filled(&r, 301), 5 * WHOLE);
}

/// An engine refusal that names an input is put on the order whose UTXO that input spends, found by its
/// outpoint. The builder may put the legs in another order than the plan's fills (a bid that ends with a refund of its
/// own goes first), so the input's index is no fill index; before, the quarantine could land on the other order.
#[test]
fn a_refusal_naming_an_input_quarantines_the_order_that_input_spends() {
    // a bid that the fill ends with a refund (2 KAS more escrow than the fill uses) and the ask it crosses
    let mut b0 = l_bid_of(300, [0x5c; 32], T8, 6, P260, 5 * WHOLE);
    b0.order.utxo.amount += 200_000_000;
    let a0 = l_ask_of(301, [0x5c; 32], T8, 7, P250, 5 * WHOLE);
    let b = book(vec![b0, a0]);
    let named = std::sync::Mutex::new(None);
    let refuse_first = |signed: &SignedTx| -> Result<Validation, String> {
        let mut g = named.lock().unwrap();
        if g.is_none() {
            let i = &signed.tx.inputs[0];
            *g = Some((i.transaction_id, i.index));
            return Err("engine: input 0: the covenant refuses it".into());
        }
        validate_signed(signed).map_err(|e| e.to_string())
    };
    let r = tick_with(&input(&b), &cfg(), &Families::default(), &signer(), &refuse_first);
    let op = named.lock().unwrap().expect("a transaction was validated");
    let owner = b.orders.iter().find(|o| outpoint(&o.order.utxo) == op).map(|o| o.id());
    assert!(owner.is_some(), "input 0 spends an order UTXO");
    let q: Vec<_> = r.quarantined.iter().map(|(id, _)| *id).collect();
    assert_eq!(q, vec![owner.unwrap()], "the quarantine lands on the order input 0 spends; {:?}", r.anomalies);
}

/// A `KobPair` of the 8 / 8 program whose order UTXO, custody and delivery carrier hold 0.2 KAS
/// each. Two such orders that net with a partial fill are each within the block's storage limit
/// alone, but not together (669,108 of 500,000).
fn small_pair(id: u32, s: PairState) -> ListedOrder {
    let carrier = KAS / 5;
    let mut s = PairState { delivery_carrier: carrier as i64, ..s };
    if !s.is_ask() {
        s.custody = s.bid_escrow(s.amount_left, 4).expect("escrow");
    }
    let mut o = l_pair(id, T8, T8, s.clone(), 1_000);
    o.order.utxo.amount = 5 * carrier + s.tip_kas(s.amount_left).expect("tip") as u64;
    o.custody.as_mut().expect("a pair order has a custody").utxo.amount = carrier;
    o
}

/// Runs `ticks` ticks over the book. Each prepared transaction is applied and accepted before the
/// next tick.
fn run_ticks(orders: Vec<ListedOrder>, ticks: usize) -> Vec<TickReport> {
    let mut by_id: BTreeMap<CovId, ListedOrder> = orders.into_iter().map(|o| (o.id(), o)).collect();
    let mut fund = funding(50 * KAS);
    let mut out = vec![];
    for k in 0..ticks {
        let daa = NOW + 5 + k as u64;
        let inp = TickInput {
            orders: by_id.values().cloned().collect(),
            clock: Clock { daa, utc: UTC },
            funding: vec![fund.clone()],
            excluded: Default::default(),
        };
        let r =
            tick_with(&inp, &cfg(), &Families::default(), &signer(), &|s: &SignedTx| validate_signed(s).map_err(|e| e.to_string()));
        for p in &r.prepared {
            let m = p.signed.fee.mass;
            assert!(m.storage <= BLOCK_STORAGE_LIMIT, "storage {} over the block limit", m.storage);
            assert!(m.compute <= BLOCK_COMPUTE_LIMIT && m.transient <= BLOCK_TRANSIENT_LIMIT, "{m:?}");
            assert!(p.validation.is_some(), "every prepared transaction passed the engine");
            if let (_, Some(f)) = chain::apply(&mut by_id, &p.plan, &p.lowered.built, pk(MATCHER)) {
                fund = f;
            }
        }
        fund.utxo.block_daa_score = daa;
        for o in by_id.values_mut() {
            for u in std::iter::once(&mut o.order.utxo).chain(o.custody.as_mut().map(|c| &mut c.utxo)) {
                if u.block_daa_score == chain::UNACCEPTED_DAA {
                    u.block_daa_score = daa;
                }
            }
        }
        out.push(r);
    }
    out
}

fn storage_refusals(r: &TickReport) -> usize {
    r.anomalies.iter().filter(|(_, _, why)| why.contains("storage mass") && why.contains("exceeds the block limit")).count()
}

/// The best crossing of a book is two orders that each fit the block's storage limit alone but
/// not together, so no transaction can hold both. The search for one order to blame finds that
/// neither plans alone. The bid is still matched against the next ask in the first tick, and the
/// two orders do not sit out the tick (`engine::Apart`).
#[test]
fn two_fills_over_the_storage_limit_together_do_not_hold_back_other_crossings() {
    let best_ask = small_pair(300, pask(1, T8, T8, 5 * WHOLE, RATE, PTIP));
    let next_ask = small_pair(301, pask(2, T8, T8, 3 * WHOLE, RATE * 21 / 20, PTIP));
    let bid = small_pair(400, pbid(20, T8, T8, 3 * WHOLE, RATE * 11 / 10, PTIP));
    let reports = run_ticks(vec![best_ask, next_ask, bid], 3);
    let first = &reports[0];
    assert!(storage_refusals(first) >= 1, "the best crossing is over the storage limit: {:?}", first.anomalies);
    assert_eq!(amount_in(first, cid(400)), 3 * WHOLE, "the bid is filled in the first tick; skipped {:?}", first.skipped);
    assert_eq!(amount_in(first, cid(301)), 3 * WHOLE, "against the next ask");
    assert_eq!(amount_in(first, cid(300)), 0);
    // nothing crosses any more, so nothing is planned or refused again
    for r in &reports[1..] {
        assert!(r.prepared.is_empty() && storage_refusals(r) == 0, "{:?}", r.anomalies);
    }
}

/// Two orders that can never share a transaction and have no other counterparty cost a bounded
/// number of attempts each tick. That is one refusal, a plan with smaller fills that finds none,
/// and each order planned without the other. A crossed book next to them is matched.
#[test]
fn two_fills_that_never_fit_together_cost_a_bounded_number_of_attempts() {
    let mut v = vec![
        small_pair(300, pask(1, T8, T8, 5 * WHOLE, RATE, PTIP)),
        small_pair(400, pbid(20, T8, T8, 3 * WHOLE, RATE * 11 / 10, PTIP)),
    ];
    let other = l_bid_of(500, [0x5c; 32], T8, 6, P260, 5 * WHOLE);
    v.push(other);
    v.push(l_ask_of(501, [0x5c; 32], T8, 7, P250, 5 * WHOLE));
    for (k, r) in run_ticks(v, 3).iter().enumerate() {
        assert!(storage_refusals(r) <= 2, "tick {k}: {:?}", r.anomalies);
        assert_eq!(amount_in(r, cid(300)) + amount_in(r, cid(400)), 0, "tick {k}");
        if k == 0 {
            assert_eq!(amount_in(r, cid(500)), 5 * WHOLE, "the other book is matched");
        }
    }
}

/// A `KobPair` of the 8 / 8 program that fills only in full, whose order UTXO, custody and
/// delivery carrier hold 0.105 KAS each. Two such orders of 3 whole each are each within the
/// block's storage limit alone, but not together (504,929 of 500,000). Their fills keep that mass
/// at any allowance below the limit, until one of them no longer fits it alone.
fn full_only_pair(id: u32, s: PairState) -> ListedOrder {
    let carrier = 10_500_000;
    let mut s = PairState { delivery_carrier: carrier as i64, min_fill: s.amount_left, ..s };
    if !s.is_ask() {
        s.custody = s.bid_escrow(s.amount_left, 4).expect("escrow");
    }
    let mut o = l_pair(id, T8, T8, s.clone(), 1_000);
    o.order.utxo.amount = 5 * carrier + s.tip_kas(s.amount_left).expect("tip") as u64;
    o.custody.as_mut().expect("a pair order has a custody").utxo.amount = carrier;
    o
}

/// Two fills over the storage limit together by less than the least lowering, whose masses do not
/// fall with the allowance. A lowering that leaves the refused mass as it was ends the lowering,
/// so the two are planned apart within a few attempts and the bid fills against the next ask in
/// the first tick.
#[test]
fn two_fills_whose_mass_does_not_fall_are_planned_apart_after_a_few_refusals() {
    let best_ask = full_only_pair(300, pask(1, T8, T8, 3 * WHOLE, RATE, PTIP));
    let bid = full_only_pair(400, pbid(20, T8, T8, 3 * WHOLE, RATE * 11 / 10, PTIP));
    let next_ask = l_pair(301, T8, T8, pask(2, T8, T8, 3 * WHOLE, RATE * 21 / 20, PTIP), 1_000);
    let first = &run_ticks(vec![best_ask, bid, next_ask], 1)[0];
    let refusals = storage_refusals(first);
    assert!(refusals >= 1, "the best crossing is over the storage limit: {:?}", first.anomalies);
    // the first refusal, at most 3 lowerings, then each planned without the other
    assert!(first.anomalies.len() <= 4, "{} refusals: {:?}", first.anomalies.len(), first.anomalies);
    assert_eq!(amount_in(first, cid(400)), 3 * WHOLE, "the bid is filled in the first tick; skipped {:?}", first.skipped);
    assert_eq!(amount_in(first, cid(301)), 3 * WHOLE, "against the next ask");
    assert_eq!(amount_in(first, cid(300)), 0);
}
