//! Operator maintenance: merging and selling the operator's own token UTXOs.
//!
//! The job is described in `docs/ops/executor.md`, "Maintenance".
//!
//! The operator can come to hold token UTXOs of its own key. A route delivers every base unit of B
//! it buys, but tokens may still reach the operator's key. The matcher's opt-in surplus-inventory
//! policy (`PlannerConfig::inventory`) also accumulates pair surpluses there on purpose. Each
//! holding has a KAS carrier on it. The carrier is `EngineConfig::token_carrier` (10 KAS by
//! default), or `InventoryPolicy::keep_carrier` (2 KAS by default) for a kept surplus. Left alone,
//! the holdings pile up and lock carriers for a few cents of tokens. They also get in the way of
//! the bank's top-ups.
//!
//! There are two jobs:
//!
//! - **Sell** (opt-in, `--dust-sell`; off by default, since its floor comes from a book anyone
//!   can post into) runs when the token is not held as surplus inventory, because the owner sells
//!   `inventory` tokens off-matcher. It also needs a bid that is left after the matcher's tick,
//!   of which the operator holds at least one minimum fill. The bid must pay at least
//!   `sell_floor_bps` (90 % by default) of what the book's resting asks charge for the same
//!   amount. With no such asks there is no sale, unless the floor is 0. Selling into the bid must
//!   also pay more than the fee. The token UTXOs (as many as the program takes) are sold into the
//!   best such bid as a taker. The rest comes back as one token UTXO. Its carrier comes out of
//!   the sold UTXOs' carriers and the proceeds alone, lowered to what they pay after the fee (or
//!   no sale), never out of the operator's funding, as a merge's does.
//! - **Merge** runs otherwise, when the operator holds at least `min_utxos` token UTXOs of one
//!   token. As many as the program takes become one. A listed inventory token's merge goes on
//!   `keep_carrier`. The other carriers return to the funding pool. The merged carrier comes out of
//!   the merged carriers alone, lowered to what they pay after the fee (or no merge), never out of
//!   the operator's funding.
//!
//! Both are bounded per tick (`max_jobs`). They are built with the `kob_protocol` builders (a taker
//! `Batch`, `SendTokens`), signed with the hot key and validated in the script engine before
//! submission, like every matcher and keeper transaction.
//!
//! KRON tokens held by address presence need a P2PK input of the operator. Those jobs take the
//! smallest funding UTXO, and its change returns it. KCC-20 jobs pay their fee from the carriers
//! they free.

use std::collections::{BTreeMap, BTreeSet};

use kob_protocol::artifacts::TemplateId;
use kob_protocol::build::{build_with, Action, Batch, BidDelivery, Leg, SendTokens, TokenRecipient, TokenRef};
use kob_protocol::state::AnyState;
use kob_protocol::tx::{finalize, BuiltTx, FeeOptions, FinalizeOptions, KeyUtxo, OrderUtxo, SignedTx, TokenUtxo};
use kob_protocol::verify::{validate_signed, Validation};
use serde::{Deserialize, Serialize};

use crate::matcher::book::{book_key, outpoint, Clock, CovId, ListedOrder, Outpoint};
use crate::matcher::candidate::{candidates_of, CandCtx, Side};
use crate::matcher::family::token_limits;
use crate::matcher::lower::budgets;
use crate::matcher::wallet::Signer;

/// Maintenance settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MaintenanceConfig {
    /// Run the maintenance jobs at all (on by default).
    pub enabled: bool,
    /// Merge the operator's token UTXOs of one token.
    pub merge: bool,
    /// Sell the operator's tokens into the book (at least a bid's minimum fill) when that pays
    /// more than the fee. Off by default (`--dust-sell` turns it on): a third-party operator must
    /// be safe by default, and the sale's price floor comes from a book anyone can post into
    /// (the residual of the floor, `docs/ops/executor.md`). Off, the holdings are only merged.
    pub sell: bool,
    /// Smallest number of token UTXOs of one token worth a merge.
    pub min_utxos: usize,
    /// Most maintenance transactions per tick.
    pub max_jobs: usize,
    /// Smallest profit (proceeds − fee, sompi) of a sale.
    pub min_sell_profit: i64,
    /// The price floor of a sale, in basis points of what the book's resting asks of the token
    /// charge for the same amount.
    ///
    /// The asks are taken cheapest first, as many as it takes. The bid must pay at least this
    /// share of that price. With too few asks to price the amount nothing is sold, and the UTXOs
    /// are merged instead. The default is 9,000 (90 %). 0 means no floor: any bid that pays the
    /// fee.
    pub sell_floor_bps: u32,
    /// The lowest fee rate, sompi per gram.
    pub fee_rate: u64,
    /// The tick's fee rates (`crate::fee`, set by the runner).
    ///
    /// Every job is housekeeping and goes at the low rate, held to the total cap. A sale is lowered
    /// to the highest rate it still pays, not below `fee_rate`. The default (the floor everywhere,
    /// no cap) builds every job at `fee_rate`.
    pub fees: crate::fee::FeeRates,
    /// KAS carrier on the token UTXO a job leaves (the merged one, a sale's remainder).
    pub token_carrier: u64,
    /// `t = DAA − margin` of a sale's lock time (the matcher's margin).
    pub safety_margin: u64,
    /// Validate each signed job in the script engine before it is returned.
    pub validate: bool,
    /// The matcher's surplus-inventory policy (`PlannerConfig::inventory`).
    ///
    /// A token it lists is accumulated inventory that the owner sells off-matcher. So it is never
    /// sold here, whether or not the sell switch is on. It is only merged.
    pub inventory: crate::matcher::planner::InventoryPolicy,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        MaintenanceConfig {
            enabled: true,
            merge: true,
            // Opt-in (--dust-sell): any price floor taken from the book can be posted into.
            sell: false,
            min_utxos: 2,
            max_jobs: 2,
            min_sell_profit: 0,
            sell_floor_bps: 9_000,
            fee_rate: 100,
            fees: crate::fee::FeeRates::default(),
            token_carrier: 1_000_000_000,
            safety_margin: 5,
            validate: true,
            inventory: crate::matcher::planner::InventoryPolicy::default(),
        }
    }
}

/// Kind of maintenance job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MaintKind {
    /// Sell the operator's tokens into the best bid.
    Sell,
    /// Merge the operator's token UTXOs of one token into one.
    Merge,
}

impl MaintKind {
    /// The lowercase name: `sell` or `merge`.
    pub fn name(self) -> &'static str {
        match self {
            MaintKind::Sell => "sell",
            MaintKind::Merge => "merge",
        }
    }
}

/// An operator token UTXO and the program of its token (the indexer's proven holding).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnToken {
    /// The token's program.
    pub program: TemplateId,
    /// The UTXO and its state.
    pub token: TokenUtxo,
}

/// Snapshot the maintenance jobs work on.
pub struct MaintenanceInput {
    /// The operator's key-owned token UTXOs (accepted).
    pub tokens: Vec<OwnToken>,
    /// The book (the bids a sale may fill).
    pub orders: Vec<ListedOrder>,
    /// The clock of the tick.
    pub clock: Clock,
    /// The operator's P2PK funding left after the tick's other transactions.
    pub funding: Vec<KeyUtxo>,
    /// Orders spent by pending transactions or backed off.
    pub excluded: BTreeSet<CovId>,
    /// Outpoints spent by pending transactions.
    pub excluded_outpoints: BTreeSet<Outpoint>,
}

/// A signed, validated maintenance transaction.
#[derive(Clone, Debug)]
pub struct MaintJob {
    /// The kind of job.
    pub kind: MaintKind,
    /// The covenant id of the token.
    pub token: [u8; 32],
    /// The bid a sale fills.
    pub order: Option<CovId>,
    /// The builder request the transaction was made from.
    pub action: Action,
    /// The unsigned transaction.
    pub built: BuiltTx,
    /// The signed transaction.
    pub signed: SignedTx,
    /// The engine's verdict, or `None` when validation is off.
    pub validation: Option<Validation>,
    /// The operator's KAS after the job less before, its token carriers counted on both sides.
    ///
    /// For a sale that is its proceeds less the fee. For a merge it is −fee.
    pub profit: i64,
    /// Carrier KAS the job moves from the operator's token UTXOs to its funding (the change).
    pub released: i64,
    /// The outpoints the transaction spends.
    pub spends: BTreeSet<Outpoint>,
}

/// Result of a maintenance tick.
#[derive(Debug, Default)]
pub struct MaintReport {
    /// The jobs built, in token order.
    pub jobs: Vec<MaintJob>,
    /// (token, why) of the jobs not built.
    pub skipped: Vec<([u8; 32], String)>,
}

/// One token's holdings, grouped for a job: same covenant id, program and extension.
///
/// KCC-20 transfers keep the extension.
type Group = ([u8; 32], TemplateId, [u8; 32]);

fn build_sign(
    action: &Action,
    signer: &dyn Signer,
    validate: bool,
    max_tx_fee: u64,
) -> Result<(BuiltTx, SignedTx, Option<Validation>), String> {
    let built = build_with(action, &budgets).map_err(|e| e.to_string())?;
    // A maintenance job is paid from the operator's coins and its change is the operator's: nothing
    // is signed above the fee bound (finding R8FX2-1).
    crate::fee::check_fee_bound(&built, max_tx_fee, true)?;
    let sigs = signer.sign(&built)?;
    let signed = finalize(&built, &sigs, FinalizeOptions::default()).map_err(|e| e.to_string())?;
    let v = if validate { Some(validate_signed(&signed).map_err(|e| format!("engine rejected: {e}"))?) } else { None };
    Ok((built, signed, v))
}

/// `a` at its fee rate (`crate::fee`): the low rate, held to the total cap.
///
/// With `profit` (a sale: the operator's KAS of the built job) the rate is lowered to the highest
/// one that keeps `min_sell_profit`, at least the floor. The rate is priced from an unsigned build
/// at the floor and checked with one at the rate found (none while the low rate is the floor). A
/// job that does not build or pay there goes at the floor.
fn priced(mut a: Action, cfg: &MaintenanceConfig, profit: impl Fn(&BuiltTx) -> Option<i64>) -> Action {
    let floor = cfg.fees.floor_of(cfg.fee_rate);
    let want = cfg.fees.rate(crate::fee::Urgency::Low, cfg.fee_rate);
    crate::fee::set_rate(&mut a, floor);
    if want <= floor {
        return a;
    }
    let Ok(built) = build_with(&a, &budgets) else { return a };
    let rate = cfg.fees.priced(want, floor, built.fee.fee, profit(&built), cfg.min_sell_profit);
    if rate <= floor {
        return a;
    }
    let mut b = a.clone();
    crate::fee::set_rate(&mut b, rate);
    match build_with(&b, &budgets) {
        Ok(built)
            if profit(&built).is_none_or(|p| p >= cfg.min_sell_profit)
                && (cfg.fees.max_tx_fee == 0 || built.fee.fee <= cfg.fees.max_tx_fee) =>
        {
            b
        }
        _ => a,
    }
}

/// The operator's KAS balance change of a built job.
///
/// It is the change and token carrier outputs to the operator, less its funding and token inputs.
fn operator_kas(built: &BuiltTx, funding: &[KeyUtxo], tokens: &[TokenUtxo], carrier_out: u64) -> i64 {
    let change = built.fee.change_output.map(|i| built.tx.outputs[i as usize].value).unwrap_or(0);
    let fin: u64 = funding.iter().map(|k| k.utxo.amount).sum();
    let tin: u64 = tokens.iter().map(|t| t.utxo.amount).sum();
    change as i64 + carrier_out as i64 - fin as i64 - tin as i64
}

/// The best bid of the book that a sale of the operator's tokens of `g` may fill.
///
/// It returns the bid, how many base units to sell and what it pays. The bid is a plain, accepted,
/// live `KobBid` of the token's market (program and extension), not excluded, whose quantity rules
/// (its minimum fill unless the fill ends it, FOK) accept a fill of at most `held` base units. The
/// highest all-in price per base unit wins, then age, then id.
fn best_bid(inp: &MaintenanceInput, g: &Group, held: i64, t: i64) -> Option<(ListedOrder, i64, i64)> {
    let (token, program, ext) = *g;
    let tpl = kob_protocol::artifacts::token_template(program).hash;
    let mine: Vec<&ListedOrder> = inp
        .orders
        .iter()
        .filter(|o| book_key(o).is_some_and(|k| k.token == token && k.template == tpl && k.extension == ext))
        .collect();
    let by_id: BTreeMap<CovId, ListedOrder> = mine.iter().map(|o| (o.id(), (*o).clone())).collect();
    let none = BTreeSet::new();
    let cx = CandCtx {
        t,
        utc: inp.clock.utc,
        excluded: &inp.excluded,
        by_id: &by_id,
        unaccepted: &none,
        pair_ticks: None,
        fill_mass: crate::matcher::candidate::MASS_LIMIT,
    };
    let mut best: Option<(i128, i128, u64, CovId, usize, i64, i64)> = None;
    for c in candidates_of(&mine, &cx) {
        if c.side != Side::Bid || !c.is_plain() || c.trigger.is_some() {
            continue;
        }
        let o = mine[c.order];
        if inp.excluded_outpoints.contains(&outpoint(&o.order.utxo)) {
            continue;
        }
        // a bid holding bought tokens is filled only with its exact bought-custody
        if o.order.state.bought_custody().is_some() != o.bought_custody.is_some() {
            continue;
        }
        let mut n = held.min(c.cap);
        if let Some((_, hi)) = c.fok {
            n = n.min(hi);
        }
        if n > c.part_cap && !c.ends(n) {
            // A partial fill that would leave the bid a KIP-9 dust continuation: take its largest
            // partial fill instead.
            n = c.part_cap;
        }
        if n <= 0 || !c.quantity_ok(n) {
            continue;
        }
        let (pn, pd) = c.per_base();
        let better = match best {
            None => true,
            Some((bn, bd, age, id, ..)) => (pn * bd, std::cmp::Reverse((c.age, c.id))) > (bn * pd, std::cmp::Reverse((age, id))),
        };
        if better {
            best = Some((pn, pd, c.age, c.id, c.order, n, c.value(n).unwrap_or(0)));
        }
    }
    best.map(|(_, _, _, _, k, n, pays)| (mine[k].clone(), n, pays))
}

/// What the book's resting plain asks of the token's market charge for `n` base units.
///
/// It is the quote per base unit (sompi over base units) of the ask that completes `n` when the
/// cheapest are taken first, each up to what it can deliver now. It is `None` when the asks hold
/// less than `n`.
///
/// This is the reference of a sale's price floor ([`MaintenanceConfig::sell_floor_bps`]). A holding
/// is never sold below what buying the same amount back from the book would cost, less the
/// floor's margin. So a low bid alone cannot take it. An ask posted to lower the reference must
/// itself offer the whole amount at that price: an ask counts only for the part a buyer of the
/// rest of `n` can take from it (its minimum fill, FOK range and dust bound), so an
/// all-or-nothing ask larger than `n` counts for nothing (finding D-1). It must also
/// take fills of many sizes (not FOK; from its minimum fill to its whole rest a range of at least
/// `n /` [`SMALL_BUYER_DIV`]): an all-or-nothing ask of exactly `n`, or a stack of all-or-nothing
/// asks, offers itself to buyers of exactly its size only, which is the poster's own sale (finding R2D-1).
/// The range is what one fill may take (its `maxFill` and dust bound), not its whole rest: an ask
/// of 1.5·n that takes fills of exactly n only is the same sale (finding R3D-1).
///
/// The ask must also have been open to every buyer at the quote it now offers for at least
/// [`ASK_REFERENCE_AGE`] DAA: `TouchSrc::exposed_since` (the latest of its UTXO's DAA score plus
/// its TWAP `interval`, its custody's DAA score and its `activeFrom`, as the covenants measure a
/// stop's evidence) that long before the clock (finding R4D-1). This is what the floor rests on, field
/// by field:
/// - `activeFrom`, TWAP / DCA `interval`: no fill is valid before them, so the minute starts there.
/// - decay or auction (`slope != 0`): the quote falls, so today's price was not on offer a minute
///   ago. Such an ask has no exposure start and never counts, even resting at its `priceEnd`.
/// - a fill, an amend, a merge or a sweep that spends the order: the next state is a new UTXO, so
///   the minute starts again, whatever the order's history; a fill never moves the quote of a
///   non-decaying ask. A newer custody counts from its own DAA score.
/// - `minFill`, `maxFill`, FOK / all-or-nothing, the KIP-9 dust bound: the fill-range rule above.
/// - expiry (soft expiry, the IOC / FOK kill time, the UTC deadline): an ask past it is no
///   candidate; one not yet past it was live for the whole minute, since these only end it.
/// - stop / if-done arming, booked exits, curves, pair orders: only plain `KobAsk`s of the
///   token's own KAS market count. KRON asks are the same states and the same rule.
/// - unaccepted (mempool) asks: no DAA score, so no exposure.
///
/// What is left is real: an ask that buyers of many sizes could take at the low price for a
/// minute sets the floor at that price. Its poster risks that someone buys it there first
/// (`docs/ops/executor.md`, "The sale's price floor").
fn ask_reference(inp: &MaintenanceInput, g: &Group, n: i64, t: i64) -> Option<(i128, i128)> {
    let (token, program, ext) = *g;
    let tpl = kob_protocol::artifacts::token_template(program).hash;
    let mine: Vec<&ListedOrder> = inp
        .orders
        .iter()
        .filter(|o| book_key(o).is_some_and(|k| k.token == token && k.template == tpl && k.extension == ext))
        .collect();
    let by_id: BTreeMap<CovId, ListedOrder> = mine.iter().map(|o| (o.id(), (*o).clone())).collect();
    let none = BTreeSet::new();
    let cx = CandCtx {
        t,
        utc: inp.clock.utc,
        excluded: &inp.excluded,
        by_id: &by_id,
        unaccepted: &none,
        pair_ticks: None,
        fill_mass: crate::matcher::candidate::MASS_LIMIT,
    };
    let mut asks: Vec<_> = candidates_of(&mine, &cx)
        .into_iter()
        .filter(|c| c.side == Side::Ask && c.is_plain() && c.trigger.is_none() && c.cap > 0)
        .filter(|c| !inp.excluded_outpoints.contains(&outpoint(&mine[c.order].order.utxo)))
        // Open to buyers at this quote for the whole age: a decaying or unaccepted ask has no
        // exposure start and never counts (finding R4D-1).
        .filter(|c| c.touch.is_some_and(|x| x.exposed_since.saturating_add(ASK_REFERENCE_AGE as i64) <= inp.clock.daa as i64))
        .map(|c| (c.quote_frac(), c))
        .collect();
    asks.sort_by(|((a, sa), _), ((b, sb), _)| (a * sb).cmp(&(b * sa)));
    let small = (n / SMALL_BUYER_DIV).max(1);
    let mut got: i64 = 0;
    for ((q, s), c) in asks {
        // Buyers of many sizes can take from it: one fill of it ranges over at least half of n,
        // from its minimum fill to the most one fill takes (a partial one, or the ending one).
        let one_fill = if c.rest_from <= c.cap { c.cap } else { c.cap.min(c.part_cap) };
        if c.fok.is_some() || one_fill.saturating_sub(c.min_fill) < small {
            continue;
        }
        // The most of what is still needed a buyer can take from this ask in one fill.
        let mut x = c.cap.min(n - got);
        if let Some((_, hi)) = c.fok {
            x = x.min(hi);
        }
        if x > c.part_cap && !c.ends(x) {
            x = c.part_cap;
        }
        if x <= 0 || !c.quantity_ok(x) {
            continue;
        }
        got += x;
        if got >= n {
            return Some((q, s));
        }
    }
    None
}

/// A sale's reference counts only asks whose fill sizes range over at least `n / SMALL_BUYER_DIV`
/// ([`ask_reference`]).
pub const SMALL_BUYER_DIV: i64 = 2;

/// A sale's reference counts only asks open to buyers at their quote for at least this many DAA,
/// about one minute at 10 blocks a second ([`ask_reference`]; findings R3D-1, R4D-1).
pub const ASK_REFERENCE_AGE: u64 = 600;

/// The sale of `tokens` (one group) into `bid` for `amount` base units, the operator as taker.
///
/// The bid pays the operator's change. The unsold rest comes back as one token UTXO on `carrier`.
#[allow(clippy::too_many_arguments)]
fn sell_action(
    bid: &ListedOrder,
    amount: i64,
    tokens: &[TokenUtxo],
    funding: &[KeyUtxo],
    operator: [u8; 32],
    lock: u64,
    carrier: u64,
    cfg: &MaintenanceConfig,
) -> Result<Action, String> {
    let base = bid.order.state.clone().into_family(kob_protocol::family::Family::Kcc20);
    let AnyState::KobBid(s) = base else { return Err("not a plain bid".into()) };
    Ok(Action::Batch(Batch {
        lock_time: lock,
        // a mode-1 bid that already bought is filled through its bought-custody
        legs: vec![Leg::Bid {
            order: OrderUtxo { utxo: bid.order.utxo.clone(), state: s },
            amount,
            t: None,
            delivery: bid.bought_custody.clone().map(|c| BidDelivery { custody: Some(c), ..Default::default() }),
        }],
        updates: vec![],
        taker_tokens: tokens.to_vec(),
        taker: Some(operator),
        taker_token_carrier: carrier,
        keep_surplus: vec![],
        keep_carrier: None,
        receivers: vec![],
        payments: vec![],
        funding: funding.to_vec(),
        change: Some(operator),
        records: vec![],
        fee: FeeOptions::rate(cfg.fee_rate),
    }))
}

/// The merge of `tokens` (one group, `amount` base units in all) into one token UTXO of the
/// operator.
fn merge_action(
    g: &Group,
    tokens: &[TokenUtxo],
    amount: i64,
    funding: &[KeyUtxo],
    operator: [u8; 32],
    carrier: u64,
    cfg: &MaintenanceConfig,
) -> Action {
    Action::SendTokens(SendTokens {
        token: TokenRef { covenant_id: g.0, program: g.1 },
        tokens: tokens.to_vec(),
        recipients: vec![TokenRecipient { pubkey: operator, amount, carrier }],
        token_change: None,
        token_change_carrier: 0,
        funding: funding.to_vec(),
        change: Some(operator),
        records: vec![],
        fee: FeeOptions::rate(cfg.fee_rate),
    })
}

/// The carrier of a merge's token UTXO: `want`, lowered so the merged inputs' own carriers
/// (`carriers_in`) pay it and the fee (`fee_at(carrier)`, an unsigned build).
///
/// The operator's funding never adds to it: a KRON merge's funding input is only the presence, and
/// its change returns it whole. So a junk token sent to the operator never gets a carrier out of
/// the operator's KAS. An error when the carriers cannot pay a carrier of at least
/// `COVENANT_OUTPUT_MIN` and the fee.
fn merge_carrier(want: u64, carriers_in: i64, fee_at: impl Fn(u64) -> Result<u64, String>) -> Result<u64, String> {
    let have = u64::try_from(carriers_in).unwrap_or(0);
    let short = || format!("the inputs' carriers ({have} sompi) cannot pay the merged carrier and the fee");
    // The fee at a carrier the inputs surely pay (an unfunded build fails when they do not).
    let mut carrier = want.min(have / 2);
    for _ in 0..3 {
        if carrier < kob_protocol::tx::COVENANT_OUTPUT_MIN {
            return Err(short());
        }
        let fee = fee_at(carrier)?;
        let fit = want.min(have.saturating_sub(fee));
        if fit == carrier {
            return Ok(carrier);
        }
        carrier = fit;
    }
    // Settled at the last carrier tried only if it pays.
    match fee_at(carrier) {
        Ok(fee) if carrier >= kob_protocol::tx::COVENANT_OUTPUT_MIN && carrier.saturating_add(fee) <= have => Ok(carrier),
        _ => Err(short()),
    }
}

/// Plans, builds, signs and validates the maintenance jobs of a snapshot.
///
/// Per token (by covenant id) it builds a sale when one pays, else a merge, at most `max_jobs` in
/// all. The result is deterministic.
pub fn tick(inp: &MaintenanceInput, cfg: &MaintenanceConfig, signer: &dyn Signer) -> MaintReport {
    let mut report = MaintReport::default();
    if !cfg.enabled || (!cfg.merge && !cfg.sell) {
        return report;
    }
    let operator = signer.pubkey();
    let t = inp.clock.lock_time(cfg.safety_margin);
    let mut groups: BTreeMap<Group, Vec<TokenUtxo>> = BTreeMap::new();
    for o in &inp.tokens {
        let s = &o.token.state;
        if !s.is_user() || !s.is_plain() || s.owner() != operator || s.amount() <= 0 || o.token.utxo.covenant_id.is_none() {
            continue;
        }
        if inp.excluded_outpoints.contains(&outpoint(&o.token.utxo)) || o.program.family() != s.family() {
            continue;
        }
        let g = (o.token.utxo.covenant_id.unwrap_or_default(), o.program, s.extension());
        groups.entry(g).or_default().push(o.token.clone());
    }
    // The smallest funding UTXO first (a KRON job only needs its presence; its change returns it).
    let mut pool: Vec<KeyUtxo> =
        inp.funding.iter().filter(|k| !inp.excluded_outpoints.contains(&outpoint(&k.utxo))).cloned().collect();
    pool.sort_by(|a, b| a.utxo.amount.cmp(&b.utxo.amount).then(outpoint(&a.utxo).cmp(&outpoint(&b.utxo))));
    for (g, mut utxos) in groups {
        if report.jobs.len() >= cfg.max_jobs {
            break;
        }
        let Some(lim) = token_limits(g.1.family(), &kob_protocol::artifacts::token_template(g.1).hash) else {
            report.skipped.push((g.0, format!("unsupported token program {}", g.1.name())));
            continue;
        };
        // As many as one transaction of the program takes, the oldest first.
        utxos.sort_by(|a, b| (a.utxo.block_daa_score, outpoint(&a.utxo)).cmp(&(b.utxo.block_daa_score, outpoint(&b.utxo))));
        utxos.truncate(lim.max_in.max(1));
        // Checked: a holding of a token whose genesis is not verified may carry any amounts. If
        // their sum overflows, the group is left out.
        let Some(held) = utxos.iter().try_fold(0i64, |a, u| a.checked_add(u.state.amount())) else {
            report.skipped.push((g.0, "the holdings of this token overflow an i64: left alone".into()));
            continue;
        };
        let kron = g.1.family() == kob_protocol::family::Family::Kron;
        let funding: Vec<KeyUtxo> = if kron { pool.first().cloned().into_iter().collect() } else { vec![] };
        if kron && funding.is_empty() {
            report.skipped.push((g.0, "a KRON token job needs a P2PK input of the operator: no funding".into()));
            continue;
        }
        let carriers_in: i64 = utxos.iter().map(|u| u.utxo.amount as i64).sum();
        let mut job: Option<MaintJob> = None;
        // Surplus inventory the matcher accumulates is the owner's to sell off-matcher. It is never
        // sold here, only merged.
        let held_inventory = cfg.inventory.holds(&g.0);
        if held_inventory && cfg.sell {
            report.skipped.push((g.0, "sell: surplus inventory (the owner sells it off-matcher)".into()));
        }
        if cfg.sell && !held_inventory {
            let best = best_bid(inp, &g, held, t as i64);
            // The price floor: never below `sell_floor_bps` of what the book's asks charge for the
            // same amount.
            let floor_ok = |amount: i64, pays: i64| -> Result<(), String> {
                if cfg.sell_floor_bps == 0 {
                    return Ok(());
                }
                let Some((q, s)) = ask_reference(inp, &g, amount, t as i64) else {
                    return Err(format!("sell: no resting asks for {amount} base units to price the sale against"));
                };
                // pays / amount >= floor × q / s.
                if pays as i128 * s * 10_000 < cfg.sell_floor_bps as i128 * q * amount as i128 {
                    return Err(format!(
                        "sell: the best bid pays {pays} sompi for {amount} base units, below {} bps of the asks' price",
                        cfg.sell_floor_bps
                    ));
                }
                Ok(())
            };
            let best = match best {
                Some((bid, amount, pays)) => match floor_ok(amount, pays) {
                    Ok(()) => Some((bid, amount, pays)),
                    Err(why) => {
                        report.skipped.push((g.0, why));
                        None
                    }
                },
                None => None,
            };
            if let Some((bid, amount, pays)) = best {
                let rest = held > 0 && held - amount > 0;
                let sale = |carrier: u64| {
                    sell_action(&bid, amount, &utxos, &funding, operator, t, carrier, cfg)
                        .map(|a| priced(a, cfg, |b| Some(operator_kas(b, &funding, &utxos, if rest { carrier } else { 0 }))))
                };
                // The rest's carrier comes out of the sold inputs' carriers and the proceeds, after
                // the fee, as a merge's does (`merge_carrier`): never out of the operator's funding.
                let carrier = if rest {
                    merge_carrier(cfg.token_carrier, carriers_in.saturating_add(pays), |c| {
                        build_with(&sale(c)?, &budgets).map(|b| b.fee.fee).map_err(|e| e.to_string())
                    })
                    .map_err(|why| format!("the rest's carrier: {why}"))
                } else {
                    Ok(cfg.token_carrier)
                };
                let carrier_out = match &carrier {
                    Ok(c) if rest => *c,
                    _ => 0,
                };
                match carrier.and_then(|c| {
                    let a = sale(c)?;
                    let (built, signed, v) = build_sign(&a, signer, cfg.validate, cfg.fees.max_tx_fee)?;
                    // The operator's free KAS (its funding) comes back whole: the change pays it
                    // back, whatever the bid paid.
                    let change = built.fee.change_output.map(|i| built.tx.outputs[i as usize].value).unwrap_or(0);
                    let fin: u64 = funding.iter().map(|k| k.utxo.amount).sum();
                    if rest && change < fin {
                        return Err(format!("the rest's carrier would take {} sompi of the operator's funding", fin - change));
                    }
                    Ok((a, built, signed, v))
                }) {
                    Ok((action, built, signed, validation)) => {
                        // Proceeds − fee. The carriers the sale frees are the operator's own KAS on
                        // both sides.
                        let profit = operator_kas(&built, &funding, &utxos, carrier_out);
                        if profit >= cfg.min_sell_profit {
                            let spends = built.tx.inputs.iter().map(|i| (i.transaction_id, i.index)).collect();
                            job = Some(MaintJob {
                                kind: MaintKind::Sell,
                                token: g.0,
                                order: Some(bid.id()),
                                action,
                                built,
                                signed,
                                validation,
                                profit,
                                released: carriers_in - carrier_out as i64,
                                spends,
                            });
                        } else {
                            report.skipped.push((g.0, format!("sell: the bid pays less than the fee ({profit})")));
                        }
                    }
                    Err(e) => report.skipped.push((g.0, format!("sell: {e}"))),
                }
            }
        }
        if job.is_none() && cfg.merge && utxos.len() >= cfg.min_utxos.max(2) {
            // A merge of inventory leaves it on the inventory carrier
            // (`InventoryPolicy::keep_carrier`).
            let want = if held_inventory { cfg.inventory.keep_carrier } else { cfg.token_carrier };
            let merged = merge_carrier(want, carriers_in, |c| {
                let a = priced(merge_action(&g, &utxos, held, &funding, operator, c, cfg), cfg, |_| None);
                build_with(&a, &budgets).map(|b| b.fee.fee).map_err(|e| e.to_string())
            });
            let (carrier, action) = match merged {
                Ok(c) => (c, priced(merge_action(&g, &utxos, held, &funding, operator, c, cfg), cfg, |_| None)),
                Err(why) => {
                    report.skipped.push((g.0, format!("merge: {why}")));
                    continue;
                }
            };
            match build_sign(&action, signer, cfg.validate, cfg.fees.max_tx_fee) {
                Ok((built, signed, validation)) => {
                    let profit = operator_kas(&built, &funding, &utxos, carrier);
                    let spends = built.tx.inputs.iter().map(|i| (i.transaction_id, i.index)).collect();
                    job = Some(MaintJob {
                        kind: MaintKind::Merge,
                        token: g.0,
                        order: None,
                        action,
                        built,
                        signed,
                        validation,
                        profit,
                        released: carriers_in - carrier as i64,
                        spends,
                    });
                }
                Err(e) => report.skipped.push((g.0, format!("merge: {e}"))),
            }
        }
        if let Some(j) = job {
            // A funding UTXO a job spends is gone for the next one. Its change is not accepted yet.
            pool.retain(|k| !j.spends.contains(&outpoint(&k.utxo)));
            report.jobs.push(j);
        }
    }
    report
}
