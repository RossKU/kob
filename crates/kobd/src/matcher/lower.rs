//! Lowering a [`Plan`] to a `kob_protocol::build::Batch` (either token family), and the exact
//! accounting of the built transaction.
//!
//! Nothing here constructs transactions. The batch is a builder request: `kob_protocol` lays out
//! the inputs and outputs, pays every maker exactly its all-in bound and hands the spread, the
//! tips and the keeper tips of the updates to the change output of the operator.

use std::collections::BTreeMap;

use kob_protocol::build::{Batch, BatchUpdate, BidDelivery, Leg, PairEntryMerge, SellFirstEntry};
use kob_protocol::state::*;
use kob_protocol::tx::{FeeOptions, KeyUtxo, OrderUtxo};

use super::book::{CovId, ListedOrder};
use super::candidate::{PairRole, Side};
use super::planner::Plan;

/// Everything lowering needs besides the plan.
pub struct LowerCtx<'a> {
    /// The orders of the plan by covenant id.
    pub by_id: &'a BTreeMap<CovId, ListedOrder>,
    /// The operator's P2PK funding. The change output returns it with the spread and tips.
    pub funding: Vec<KeyUtxo>,
    /// Operator key: change and the taker of the batch.
    pub operator: [u8; 32],
    /// Fee rate in sompi per gram.
    pub fee_rate: u64,
    /// KAS carrier on the operator's token outputs. The reference planner leaves the operator none,
    /// and the field is kept for builders that do.
    pub token_carrier: u64,
    /// KAS carrier on the operator's token output of a kept surplus
    /// (`InventoryPolicy::keep_carrier`, `Batch::keep_carrier`).
    pub keep_carrier: u64,
    /// Measured compute budgets (role -> at least this budget) that replace a short table budget.
    /// Empty means the table alone.
    ///
    /// The table is the maximum measured over every shape the planner builds
    /// (`kob-protocol/tests/budget_table.rs`). When the engine validation still reports
    /// `ExceededCommittedScriptUnits` (a shape the generator misses), the engine measures the
    /// inputs of the transaction ([`measured_floors`]) and retries once with the budgets they need.
    pub budget_floor: BTreeMap<String, u16>,
    /// Offer mode-2 bids their top-up ([`bid_delivery`]). Off: every mode-2 fill is a new receive
    /// UTXO (form 1), the rebuild after a refused top-up.
    pub topups: bool,
}

/// Whether a mode-2 order's `topupTip` covers the measured extra fee of a top-up at `fee_rate`
/// (`data/topup_extra.json`, measured at the floor rate). The tip is the only reason to top up.
pub fn topup_pays(s: &AnyState, fee_rate: u64) -> bool {
    let (Some(d), Some(p)) = (s.delivery(), super::candidate::token_program(s)) else { return false };
    let Some(extra) = kob_protocol::budget::topup_extra(p) else { return false };
    let extra = (extra as u128 * fee_rate as u128).div_ceil(kob_protocol::tx::MIN_FEE_RATE as u128);
    d.mode == MODE_TOPUP && d.topup_tip.max(0) as u128 >= extra
}

/// The delivery inputs of a KAS-book bid's fill of `n`: a mode-1 order's bought-custody, and a
/// mode-2 order's receive UTXO when its tip pays the top-up. The builder still uses form 1 where
/// layout rules 3 to 6 forbid the top-up.
pub fn bid_delivery(o: &ListedOrder, n: i64, cx: &LowerCtx) -> Option<BidDelivery> {
    let d = o.order.state.delivery()?;
    let custody = o.bought_custody.clone().filter(|_| d.mode == MODE_ACCUMULATE && d.bought > 0);
    let receive = (cx.topups && topup_pays(&o.order.state, cx.fee_rate)).then(|| super::book::topup_receive(o, n).cloned()).flatten();
    (custody.is_some() || receive.is_some()).then_some(BidDelivery { custody, receive, form: None })
}

/// The typed state of an order UTXO.
///
/// The KRON kinds carry the states of their KCC-20 counterparts. The builders derive the family
/// from the token program of the leg.
fn typed<S>(o: &OrderUtxo<AnyState>, f: impl Fn(&AnyState) -> Option<S>) -> Result<OrderUtxo<S>, String> {
    let base = o.state.clone().into_family(kob_protocol::family::Family::Kcc20);
    Ok(OrderUtxo { utxo: o.utxo.clone(), state: f(&base).ok_or("order kind does not match its candidate")? })
}

/// Builds the `Batch` request of a plan (either family: the builders follow the token programs of
/// the legs).
///
/// Leg `i` is `plan.fills[i]`, so the `evidence` index of a triggered fill or of an update is the
/// position of the evidence fill in the plan.
pub fn lower_batch(plan: &Plan, cx: &LowerCtx) -> Result<Batch, String> {
    let get = |id: &CovId| cx.by_id.get(id).ok_or_else(|| format!("order {} is no longer listed", kob_protocol::json::to_hex(id)));
    let mut legs = vec![];
    for f in &plan.fills {
        let o = get(&f.cand.id)?;
        let amount = f.amount;
        let evidence = f.evidence;
        // The auction time the fill is priced at (§3.3, `Fill::t`). None means the lock time.
        let t = f.t.and_then(|x| i64::try_from(x).ok());
        let custody = || o.custody.clone().ok_or_else(|| "ask-side order without custody".to_string());
        let leg = match &o.base_state() {
            AnyState::KobAsk(_) => Leg::Ask {
                order: typed(&o.order, |s| if let AnyState::KobAsk(x) = s { Some(x.clone()) } else { None })?,
                custody: custody()?,
                amount,
                t,
            },
            // the state as it is on chain (an unbound curve's fill binds it to its custody's token)
            AnyState::KobCurveAsk(_) => Leg::CurveAsk {
                order: typed(&o.order, |s| if let AnyState::KobCurveAsk(x) = s { Some(x.clone()) } else { None })?,
                custody: custody()?,
                amount,
            },
            AnyState::KobBid(_) => Leg::Bid {
                order: typed(&o.order, |s| if let AnyState::KobBid(x) = s { Some(x.clone()) } else { None })?,
                amount,
                t,
                delivery: bid_delivery(o, amount, cx),
            },
            AnyState::KobCondAsk(_) => {
                let merge = match f.cand.merge {
                    Some(e) => {
                        let eo = get(&e)?;
                        Some(typed(&eo.order, |s| if let AnyState::KobIfdBid(x) = s { Some(x.clone()) } else { None })?)
                    }
                    None => None,
                };
                Leg::CondAsk {
                    order: typed(&o.order, |s| if let AnyState::KobCondAsk(x) = s { Some(x.clone()) } else { None })?,
                    custody: custody()?,
                    amount,
                    leg: f.cand.leg,
                    evidence,
                    t,
                    merge,
                }
            }
            AnyState::KobCondBid(_) => {
                let merge = match f.cand.merge {
                    Some(e) => {
                        let eo = get(&e)?;
                        Some(SellFirstEntry {
                            entry: typed(&eo.order, |s| if let AnyState::KobIfdAsk(x) = s { Some(x.clone()) } else { None })?,
                            custody: eo.custody.clone(),
                        })
                    }
                    None => None,
                };
                Leg::CondBid {
                    order: typed(&o.order, |s| if let AnyState::KobCondBid(x) = s { Some(x.clone()) } else { None })?,
                    amount,
                    leg: f.cand.leg,
                    evidence,
                    t,
                    delivery: if merge.is_some() { None } else { bid_delivery(o, amount, cx) },
                    merge,
                }
            }
            AnyState::KobIfdBid(_) => Leg::IfdBid {
                order: typed(&o.order, |s| if let AnyState::KobIfdBid(x) = s { Some(x.clone()) } else { None })?,
                amount,
                evidence,
                t,
            },
            AnyState::KobIfdAsk(_) => Leg::IfdAsk {
                order: typed(&o.order, |s| if let AnyState::KobIfdAsk(x) = s { Some(x.clone()) } else { None })?,
                custody: custody()?,
                amount,
                evidence,
                t,
            },
            AnyState::KobPair(_) => Leg::Pair {
                order: typed(&o.order, |s| if let AnyState::KobPair(x) = s { Some(x.clone()) } else { None })?,
                custody: custody()?,
                amount,
                t,
                // A pair order is never topped up here (layout rule 3 is the bid builder's only):
                // mode 2 delivers a new receive UTXO.
                bought_custody: o.bought_custody.clone(),
                receive: None,
                form: None,
            },
            AnyState::KobCondPair(_) => {
                let merge = match f.cand.merge {
                    Some(e) => {
                        let eo = get(&e)?;
                        let tk = eo.order.state.pair_tokens().ok_or("the merged entry is not a pair entry")?;
                        Some(PairEntryMerge {
                            entry: typed(&eo.order, |s| if let AnyState::KobIfdPair(x) = s { Some(x.clone()) } else { None })?,
                            a_custody: eo.custody_of(&tk.a.cov_id).cloned(),
                            b_custody: eo.custody_of(&tk.b.cov_id).cloned(),
                        })
                    }
                    None => None,
                };
                Leg::CondPair {
                    order: typed(&o.order, |s| if let AnyState::KobCondPair(x) = s { Some(x.clone()) } else { None })?,
                    custody: custody()?,
                    amount,
                    leg: f.cand.leg,
                    evidence,
                    evidence_b: f.evidence_b,
                    t,
                    merge,
                    bought_custody: o.bought_custody.clone(),
                    receive: None,
                    form: None,
                }
            }
            AnyState::KobIfdPair(s) => {
                let tk = s.tokens();
                Leg::IfdPair {
                    order: typed(&o.order, |s| if let AnyState::KobIfdPair(x) = s { Some(x.clone()) } else { None })?,
                    a_custody: if s.is_buy_first() { None } else { o.custody_of(&tk.a.cov_id).cloned() },
                    b_custody: o.custody_of(&tk.b.cov_id).cloned(),
                    amount,
                    evidence,
                    evidence_b: f.evidence_b,
                    t,
                }
            }
            _ => return Err("not an order kind of either family".into()),
        };
        legs.push(leg);
    }
    let mut updates = vec![];
    for u in &plan.updates {
        let o = get(&u.id)?;
        if super::book::outpoint(&o.order.utxo) != u.outpoint {
            return Err(format!("order {} moved since it was planned", kob_protocol::json::to_hex(&u.id)));
        }
        updates.push(BatchUpdate { order: o.order.clone(), evidence: u.evidence, evidence_b: u.evidence_b, take: Some(u.take) });
    }
    Ok(Batch {
        lock_time: plan.lock_time,
        legs,
        updates,
        taker_tokens: vec![],
        taker: Some(cx.operator),
        taker_token_carrier: cx.token_carrier,
        // The surpluses the plan keeps as the operator's inventory (`PlannerConfig::inventory`)
        // stay with the taker.
        keep_surplus: plan.kept.iter().map(|k| k.token).collect(),
        keep_carrier: (!plan.kept.is_empty()).then_some(cx.keep_carrier),
        receivers: vec![],
        payments: vec![],
        funding: cx.funding.clone(),
        change: Some(cx.operator),
        records: vec![],
        fee: FeeOptions::rate(cx.fee_rate),
    })
}

static BUDGET_SLACK_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many builds had to be retried with more compute budget than the table gives.
///
/// The retry budget is the measured budgets of [`measured_floors`] for the matcher, and one unit of
/// slack for a keeper job. The table is generated exact over every builder shape in its largest
/// batch context (`kob-protocol/tests/budget_table.rs`), so this counter is a logged safety net
/// only. It stays 0 in every test, and a non-zero value in production is a shape the generator
/// does not cover yet.
pub fn budget_slack_retries() -> u64 {
    BUDGET_SLACK_RETRIES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Records one safety-net retry (see [`budget_slack_retries`]).
pub(crate) fn note_budget_slack(what: &str, error: &str) {
    BUDGET_SLACK_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tracing::warn!(
        what,
        error,
        "compute budget table short for this shape (report it: kob-protocol's budget generator misses it); retrying with more budget"
    );
}

/// The budgets the inputs of a built transaction need when the table gives one of them too little.
///
/// The transaction is signed and run in the script engine without enforcing budgets. Every role
/// with an input whose measured script units exceed the budget it commits gets the budget that
/// covers them, the largest over its inputs. The script units of an input do not depend on the
/// budgets committed around it, so a rebuild with these budgets passes. The result is empty when
/// every input fits its budget.
pub fn measured_floors(
    built: &kob_protocol::tx::BuiltTx,
    signer: &dyn super::wallet::Signer,
) -> Result<BTreeMap<String, u16>, String> {
    use kob_protocol::tx::{finalize, FinalizeOptions};
    let sigs = signer.sign(built)?;
    let signed = finalize(built, &sigs, FinalizeOptions::default()).map_err(|e| e.to_string())?;
    let (tx, entries) = signed.tx.to_tx().map_err(|e| e.to_string())?;
    let units = kob_protocol::verify::measure_units(&tx, &entries).map_err(|e| e.to_string())?;
    let mut out: BTreeMap<String, u16> = BTreeMap::new();
    for ((role, u), inp) in built.roles.iter().zip(units).zip(&tx.inputs) {
        let need = kob_protocol::budget::budget_for_units(u);
        if need > inp.compute_commit.compute_budget().unwrap_or(0) {
            let e = out.entry(role.clone()).or_insert(0);
            *e = (*e).max(need);
        }
    }
    Ok(out)
}

/// Compute-budget lookup: the committed table, and for a role the table has not measured (an
/// unusual branch combination) the largest budget measured for the same template entry and token
/// program plus one unit. The engine validation before submission checks the result.
pub fn budgets(role: &str) -> kob_protocol::Result<u16> {
    if let Ok(b) = kob_protocol::budget::lookup(role) {
        return Ok(b);
    }
    let table = kob_protocol::budget::table();
    let (lhs, program) = match role.split_once('@') {
        Some((l, p)) => (l, Some(p)),
        None => (role, None),
    };
    let parts: Vec<&str> = lhs.split('.').collect();
    let prefix = if program.is_some() {
        parts.iter().take(2).copied().collect::<Vec<_>>().join(".")
    } else {
        parts.iter().take(3).copied().collect::<Vec<_>>().join(".")
    };
    table
        .iter()
        .filter(|(k, _)| {
            let (kl, kp) = match k.split_once('@') {
                Some((l, p)) => (l, Some(p)),
                None => (k.as_str(), None),
            };
            kp == program && (kl == prefix || kl.starts_with(&format!("{prefix}.")))
        })
        .map(|(_, v)| *v)
        .max()
        .map(|v| v.saturating_add(1))
        .ok_or_else(|| kob_protocol::Error::MissingBudget(role.to_string()))
}

/// `(need, have)` of a builder's "insufficient funds" refusal.
///
/// Lowering reports `kob_protocol::Error::InsufficientFunds` as text. The refusal means the funding
/// of the batch did not cover its outputs and fee.
pub fn insufficient_funds(err: &str) -> Option<(u64, u64)> {
    const NEED: &str = "insufficient funds: need ";
    let num = |s: &str| -> Option<u64> { s.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok() };
    let rest = &err[err.find(NEED)? + NEED.len()..];
    let need = num(rest)?;
    let have = num(&rest[rest.find("have ")? + "have ".len()..])?;
    Some((need, have))
}

/// The storage mass of a transaction that the builder refused for its total storage mass.
///
/// The builder's error reads `the transaction's storage mass <m> exceeds the block limit ...` when
/// no output is dust on its own but the outputs add up (`kob_protocol::tx`). Fewer or smaller legs
/// fit.
pub fn storage_overrun(err: &str) -> Option<u64> {
    const MASS: &str = "the transaction's storage mass ";
    let rest = &err[err.find(MASS)? + MASS.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !rest[digits.len()..].starts_with(" exceeds the block limit") {
        return None;
    }
    digits.parse().ok()
}

/// The exact economics of a built transaction for the operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accounting {
    /// Network fee paid.
    pub fee: u64,
    /// Operator change output value (0 when none).
    pub change: u64,
    /// Σ operator funding inputs.
    pub funding: u64,
    /// `change − funding`: the operator's KAS profit.
    pub profit: i64,
    /// Size of the built transaction in bytes.
    pub bytes: u64,
}

/// KAS the operator puts on and takes back from its own token UTXOs in a batch, as the plan predicts it.
///
/// The result is (Σ its token inputs, the carriers of its net token outputs), with one output per
/// token of which it receives some. The gate does not use it: it reads the built transaction
/// ([`operator_token_kas_built`]).
pub fn operator_token_kas(plan: &Plan, batch: &Batch) -> (u64, u64) {
    // Per token: base units released into the batch (asks, pair sales) minus base units delivered
    // (bids, pair receipts).
    let mut net: BTreeMap<[u8; 32], i128> = BTreeMap::new();
    for f in &plan.fills {
        let q = f.amount as i128;
        match (&f.cand.pair, f.cand.side) {
            (Some(x), _) if x.role != PairRole::Surplus => {
                let i = &x.info;
                *net.entry(i.s_market().token).or_default() += i.sell_qty(f.amount).unwrap_or(0) as i128;
                *net.entry(i.t_market().token).or_default() -= i.buy_qty(f.amount).unwrap_or(0) as i128;
            }
            (Some(_), _) => {}
            (None, Side::Ask) => *net.entry(f.cand.book.token).or_default() += q,
            (None, Side::Bid) => *net.entry(f.cand.book.token).or_default() -= q,
        }
    }
    for t in &batch.taker_tokens {
        if let Some(c) = t.utxo.covenant_id {
            *net.entry(c).or_default() += t.state.amount() as i128;
        }
    }
    // A token a pair ask buys: its surplus goes to the delivery of that ask (a minimum) and there
    // is no operator output, unless the plan keeps it as inventory (`Batch::keep_surplus`).
    for f in &plan.fills {
        if let Some(x) = &f.cand.pair {
            if x.role != PairRole::Surplus && !x.info.buy_exact() && !batch.keep_surplus.contains(&x.info.t_market().token) {
                net.remove(&x.info.t_market().token);
            }
        }
    }
    let kin = batch.taker_tokens.iter().map(|t| t.utxo.amount).sum();
    // One output per token it receives. A kept token's carries `keep_carrier` (when set), and every
    // other carries `taker_token_carrier`.
    let kout = net
        .iter()
        .filter(|(_, v)| **v > 0)
        .map(|(t, _)| match batch.keep_carrier {
            Some(c) if batch.keep_surplus.contains(t) => c,
            _ => batch.taker_token_carrier,
        })
        .sum();
    (kin, kout)
}

/// [`operator_token_kas`] read from the BUILT transaction: the KAS of the transaction's inputs at the
/// outpoints of the operator's token UTXOs, and of the token outputs the builder names as the taker's
/// (`BuiltTx::taker_token_outputs`, one per token of which the operator receives a net amount). So the gate judges the
/// transaction that is signed: a token output the plan did not foresee (a surplus no fill of the plan takes) is counted
/// at its carrier, and one the plan foresaw but the builder did not make counts nothing.
pub fn operator_token_kas_built(batch: &Batch, built: &kob_protocol::tx::BuiltTx) -> (u64, u64) {
    let own: std::collections::BTreeSet<([u8; 32], u32)> =
        batch.taker_tokens.iter().map(|t| (t.utxo.transaction_id, t.utxo.index)).collect();
    let kin = built.tx.inputs.iter().filter(|i| own.contains(&(i.transaction_id, i.index))).map(|i| i.utxo.amount).sum();
    let kout = built.taker_token_outputs.iter().filter_map(|j| built.tx.outputs.get(*j as usize)).map(|o| o.value).sum();
    (kin, kout)
}

/// Accounting of a built plan: `profit = change + own token carrier out − funding − own token
/// carriers in`.
pub fn accounting(lowered: &super::family::Lowered, funding: &[KeyUtxo]) -> Accounting {
    let built = &lowered.built;
    let change = built.fee.change_output.map(|i| built.tx.outputs[i as usize].value).unwrap_or(0);
    let f: u64 = funding.iter().map(|k| k.utxo.amount).sum();
    let profit = change as i64 + lowered.operator_token_kas_out as i64 - f as i64 - lowered.operator_token_kas_in as i64;
    Accounting { fee: built.fee.fee, change, funding: f, profit, bytes: built.fee.mass.size }
}
