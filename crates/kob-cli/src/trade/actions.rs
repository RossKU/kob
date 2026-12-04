//! `kob replace`, `kob cancel`, `kob refund`, `kob take` and `kob send`.
//!
//! These are actions on live orders and plain transfers. They are built like the web wallet
//! builds them (`web/src/kob/cancel.ts`, `web/src/ui/orders/amend.ts`) and like the keepers of
//! `kobd` refund.

use kob_protocol::build::{
    build, Action, AmendOrder, Batch, CancelOrder, ClaimOrder, Leg, RefundOrder, Replacement, SendTokens, TokenRecipient, TokenRef,
};
use kob_protocol::defaults::DEFAULT_ORDER_CARRIER;
use kob_protocol::json::to_hex;
use kob_protocol::script::p2pk_spk;
use kob_protocol::state::{AnyState, CondAskState, CondBidState};
use kob_protocol::tx::{BuiltTx, FeeOptions, KeyUtxo, OrderUtxo, TokenUtxo};
use serde_json::json;

use super::bound;
use super::data::{self, Live};
use super::flow::{finish, Ready};
use super::market::{self, show_id, TokenMarket};
use super::opts::{parse, Common, Parsed, COMMON_HELP};
use super::plan::{
    select_tokens, slip_for_limit, stop_worst_price, usable_token_utxos, Issue, Severity, Side, MAX_IDLE_DAA, MAX_TOKEN_INPUTS,
};
use super::show::Units;
use super::units::{self, parse_kas, parse_kas_price, parse_token_amount, TokenUnit, When};
use crate::common::Signer;
pub use kob_protocol::payment::kas_payment;

const ONE_KAS: u64 = 100_000_000;
/// The headroom added to a reported shortfall when a funding UTXO is picked.
const FUNDING_HEADROOM: u64 = 500_000;
/// The most KAS that a builder may fold into the new order of the maker instead of a change output.
const TINY_CHANGE_MAX: u64 = 5 * ONE_KAS;
/// The lock time margin of a taker, which is `now - 10 DAA` as the matchers use.
pub const LOCK_MARGIN_DAA: i64 = 10;

fn issue(code: &'static str, severity: Severity, message: impl Into<String>) -> Issue {
    Issue { code, severity, message: message.into() }
}

/// Builds with the own KAS of the order first.
///
/// On a shortfall it adds a UTXO of the signer and retries, at most 8 times. It picks the
/// smallest UTXO that covers the shortfall, else the largest (`cancel.ts` `buildWithFunding`).
fn build_with_funding(
    pool: &[KeyUtxo],
    initial: Vec<KeyUtxo>,
    make: impl Fn(Vec<KeyUtxo>) -> Action,
) -> Result<(BuiltTx, Vec<KeyUtxo>), String> {
    let mut pool: Vec<KeyUtxo> = pool.to_vec();
    pool.sort_by(|a, b| b.utxo.amount.cmp(&a.utxo.amount));
    let mut used = initial;
    for _ in 0..8 {
        match build(&make(used.clone())) {
            Ok(b) => return Ok((b, used)),
            Err(kob_protocol::Error::InsufficientFunds { need, have }) => {
                let deficit = need.saturating_sub(have) + FUNDING_HEADROOM;
                let rest: Vec<&KeyUtxo> = pool.iter().filter(|p| !used.contains(p)).collect();
                if rest.is_empty() {
                    return Err(format!(
                        "not enough KAS: {} short and no funding UTXO left",
                        units::kas((deficit - FUNDING_HEADROOM) as i128)
                    ));
                }
                let pick = rest.iter().rev().find(|p| p.utxo.amount >= deficit).copied().unwrap_or(rest[0]);
                used.push(pick.clone());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("could not fund the network fee within 8 attempts".into())
}

fn ctx(args: &[String], value_flags: &[&str], bool_flags: &[&str], usage: &str) -> Result<(Parsed, Common, Signer), i32> {
    ctx_checked(args, value_flags, bool_flags, usage, |_| Ok(()))
}

/// [`ctx`] with a check of the parsed arguments that runs before the key is read or the node is
/// asked anything; its `Err` is a usage mistake (exit 2).
fn ctx_checked(
    args: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
    usage: &str,
    check: impl Fn(&Parsed) -> Result<(), String>,
) -> Result<(Parsed, Common, Signer), i32> {
    if let Some(code) = crate::help::help_or_usage(args, &[usage, COMMON_HELP], false) {
        return Err(code);
    }
    let fail = |e: String| {
        eprintln!("error: {e}");
        2
    };
    let p = parse(args, value_flags, bool_flags).map_err(fail)?;
    check(&p).map_err(fail)?;
    let c = Common::from(&p).map_err(fail)?;
    let s = c.signer(args).map_err(fail)?;
    super::flow::check_network_first(&c).map_err(|e| {
        eprintln!("error: {e}");
        1
    })?;
    Ok((p, c, s))
}

/// Why a command stopped before signing.
///
/// `code` is the process exit code, see "Exit codes" in `REFERENCE.md`. It is 2 for a malformed
/// argument, such as an amount that does not read, and 1 for everything the command met while
/// working.
pub struct Fail {
    code: i32,
    message: String,
}

impl From<String> for Fail {
    fn from(message: String) -> Fail {
        Fail { code: 1, message }
    }
}

impl From<&str> for Fail {
    fn from(message: &str) -> Fail {
        Fail { code: 1, message: message.to_string() }
    }
}

/// A refusal with an issue code, as a placement's: the message ends in ` [CODE]`, the form tools match on
/// (`error: <message> [<CODE>]`), and `--json` carries it as an issue.
pub(crate) fn coded(code: &str, message: impl std::fmt::Display) -> String {
    format!("{message} [{code}]")
}

impl Fail {
    /// The issue code a [`coded`] message ends with.
    fn issue_code(&self) -> Option<&str> {
        let m = self.message.strip_suffix(']')?;
        let (_, code) = m.rsplit_once(" [")?;
        (!code.is_empty() && code.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')).then_some(code)
    }

    /// Prints the refusal and returns the exit code. With `--json` and an issue code, one document on stdout
    /// carries it as an issue, as a refused placement's does: `{"action", "issues": [...], "result": null}`.
    fn report(&self, c: &Common, action: &str) -> i32 {
        eprintln!("error: {}", self.message);
        if let (true, Some(code)) = (c.json, self.issue_code()) {
            let message = self.message[..self.message.len() - code.len() - 3].to_string();
            let doc = json!({"action": action, "network": c.network, "issues": [{"code": code, "severity": "error", "message": message}], "result": serde_json::Value::Null});
            println!("{}", crate::text::json(&doc));
        }
        self.code
    }
}

/// A malformed argument, with exit code 2.
fn usage(e: impl Into<String>) -> Fail {
    Fail { code: 2, message: e.into() }
}

fn cov_arg(s: &str) -> Result<[u8; 32], String> {
    kob_protocol::registry::parse_hex32(s).ok_or_else(|| format!("`{s}` is not a covenant id (64 hex)"))
}

/// The markets that an order trades, from the registry and the indexer.
///
/// They are its token, or the two tokens of a pair order.
fn markets_of(c: &Common, live: &Live) -> Result<Vec<TokenMarket>, String> {
    let (reg, idx) = data::token_lists(c.registry.as_deref(), &c.network, c.indexer.as_deref())?;
    // an unbound curve trades its custody's token
    let named = live.named();
    let toks: Vec<[u8; 32]> = match named.pair_tokens() {
        Some(p) => vec![p.a.cov_id, p.b.cov_id],
        None => vec![named.token_cov_id()],
    };
    // A token without a registry entry uses the scale of its listed orders, else the scale of
    // this order, which is the one of its base token.
    let (own_token, own_scale) = (named.token_cov_id(), named.scale());
    let order_scale = |cov: &[u8; 32]| -> Result<Option<i64>, String> {
        let listed = match c.indexer.as_deref() {
            Some(u) => data::order_scale(u, cov)?,
            None => None,
        };
        Ok(listed.or((*cov == own_token).then_some(own_scale)))
    };
    let remembered = |cov: &[u8; 32]| crate::recent::first_order_decimals(&c.network, cov);
    let declaration = |cov: &[u8; 32]| match c.indexer.as_deref() {
        Some(u) => data::declaration(u, cov),
        None => Ok(None),
    };
    let open = market::OpenToken {
        remembered: Some(&remembered),
        declaration: Some(&declaration),
        ..market::OpenToken::new(&c.network, &order_scale)
    };
    let mut ms: Vec<TokenMarket> =
        toks.iter().map(|t| market::resolve_with(&to_hex(t), &reg, &idx, Some(&open))).collect::<Result<_, _>>()?;
    // A commitment that no source names is the one that the own state of the order, read from the
    // node, carries for the token.
    for m in ms.iter_mut().filter(|m| m.ext_source == market::ExtSource::Unknown) {
        let s = &named;
        let own = s.custody_ext(m.cov).or_else(|| (s.token_cov_id() == m.cov).then(|| s.extension_commitment()).flatten());
        if let Some(e) = own {
            m.ext = e;
            m.ext_source = market::ExtSource::Order;
        }
    }
    for m in ms.iter().filter(|m| m.cov == own_token) {
        market::check_order_scale(m, own_scale)?;
    }
    // A pair order commits the scale of both its tokens: a quote token B whose decimals only the
    // indexer names must agree with the state read from the node (finding R3D-2), as A does.
    if let Some(p) = named.pair_tokens() {
        for m in ms.iter().filter(|m| m.cov == p.b.cov_id) {
            market::check_order_scale(m, p.b.scale)?;
        }
    }
    Ok(ms)
}

fn units_of(ms: &[TokenMarket]) -> Units {
    ms.iter().map(|m| (m.cov, m.unit())).collect()
}

fn order_lines(live: &Live, ms: &[TokenMarket]) -> Vec<String> {
    let s = &live.order.state;
    let mut v = vec![format!("order {} ({}), maker {}", to_hex(&live.cov), s.template_id().name(), show_id(&s.maker(), ""))];
    v.push(format!("on the order: {}", units::kas(live.order.utxo.amount as i128)));
    let bought_unit = live.bought.as_ref().and_then(|b| ms.iter().find(|m| Some(m.cov) == b.utxo.covenant_id)).or(ms.first());
    if let Some(t) = bought_unit.and_then(|m| super::delivery::text(s, &m.unit())) {
        v.push(format!("delivery: {t}"));
    }
    for c in live.custody.iter().chain(live.prefund.iter()) {
        let m = ms.iter().find(|m| Some(m.cov) == c.utxo.covenant_id);
        let u = m.map(|m| m.unit()).unwrap_or(TokenUnit { ticker: String::new(), decimals: 0 });
        v.push(format!("custody: {}", units::tokens(c.state.amount() as i128, &u)));
    }
    if !live.strays.is_empty() || live.foreign > 0 {
        v.push(format!("strays: {} of its own token(s), {} of other tokens", live.strays.len(), live.foreign));
    }
    v
}

// ---------------------------------------------------------------------------- replace

/// The help text of `kob replace`.
pub const REPLACE_USAGE: &str = "\
kob replace: amend a live order (in place where the protocol allows it, else cancel + new order in one transaction)

USAGE
  kob replace <COVENANT_ID> [--price P] [--amount AMOUNT] [--tip T] [--stop P] [--stop-limit P] [--add-kas KAS]
                            [--renew | --gtd WHEN]
  kob replace <COVENANT_ID> [...] [--take-profit P] [--exit-tip T] [--entry-stop P] [--trail-step P] [--trail-gap P]
                            [--carrier KAS] [--crossing reject|limit] [--ack-no-guards] [--abandon-strays]

  plain limit orders (KobAsk / KobBid): --price, --tip, --amount (a sell; a buy keeps its KAS budget: --add-kas tops it
  up), --renew (a fresh 90-day expiry) or --gtd WHEN (a new expiry). With --price the order trades at exactly that
  price from then on: an order stored as an auction (a limit that crossed at placement, a Dutch sell, a rising bid)
  becomes a fixed-price order at it (the screen shows the price it trades at, before and after); a TWAP / DCA with
  auction slices is refused (cancel and place). A new price that crosses the node-checked book is refused, or with
  --crossing limit fills at itself (a matcher keeps the difference); without a book it needs --ack-no-guards.
  A sell that keeps its amount, or a buy, is amended IN PLACE: same covenant id, the custody stays where it is, the
  order's own KAS pays the fee. Otherwise the order is
  cancelled and the replacement placed in the same transaction (custody, strays and any top-up tokens move to the new
  order). A cancel-replace ends the old covenant id, so it is refused while the order owns strays of other tokens or of
  another extension commitment, more strays than one transaction takes, or strays the indexer does not list: run
  `kob sweep <id>` first, or pass --abandon-strays to replace anyway (each group left behind is named, lost for ever).
  Every changed term is listed, old and new; a re-planned order
  whose price scale is not its market's is refused (cancel it and place anew).
  conditional orders (stop / take-profit / OCO): --price (the take-profit), --stop, --stop-limit, --amount, --tip, --renew,
  --gtd; always a cancel-replace, an armed stop restarts unarmed.
  trailing stops, if-done entries (IFD / IFO, stop entries) and every pair order (limits, TWAP / DCA, Dutch,
  conditionals, if-done entries; prices B per whole A): the order is re-planned from its own terms with the changes
  (--price: the limit / take-profit / entry price; --take-profit, --stop, --stop-limit, --exit-tip: the exit of an
  if-done entry; --trail-step / --trail-gap: the trail; --entry-stop: a stop entry) exactly as `kob place` plans it, and
  cancelled + replaced in one transaction. A GTC is re-placed as a fresh GTC, a dated order keeps its date, a day order
  stays a day order (--renew makes it a fresh GTC, --gtd dates it). Repeat entries and the exits they booked are not
  replaced (cancel the position instead).

  --gtd WHEN     the order's new expiry: 2026-10-20T00:00Z or 2026-10-20T00:00:30Z (UTC) or daa:N. It must be later than
                 now and than the order's activation, and at most 90 days ahead. A UTC time becomes the DAA score of the
                 earlier of the measured and the nominal 10 DAA/s, so the order ends at or before that time. It excludes
                 --renew, and a day order amended with it is no longer a day order. With no other change it amends a
                 plain limit in place: the cheapest way to keep a short-lived quote alive, so that the quotes of a market
                 maker lapse by themselves once it stops renewing them. The expiry is soft: past it, conforming matchers
                 no longer fill the order and anyone may refund it to you; no covenant can bound when a fill happens.
";

/// What the user changes in an amendment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmendInput {
    /// The limit or take-profit price.
    pub price: Option<i64>,
    /// The stop price.
    pub stop: Option<i64>,
    /// The stop-limit price.
    pub stop_limit: Option<i64>,
    /// The amount, in base units.
    pub amount: Option<i64>,
    /// The tip.
    pub tip: Option<i64>,
    /// The KAS added to a bid.
    pub add_kas: u64,
    /// Whether to renew the order with a fresh 90-day expiry.
    pub renew: bool,
    /// A new expiry (DAA score), from `--gtd`. It excludes `renew`.
    pub gtd: Option<i64>,
}

/// Checks a new expiry from `--gtd` against now and the order's activation.
///
/// It must be later than `now_daa` and than `active_from`, and at most 90 days ahead, as
/// `kob place --gtd` requires. The contracts take any expiry in an amend (the maker's `cancel`
/// signs every output), so these bounds are the wallet's.
pub fn check_gtd(expiry: i64, now_daa: i64, active_from: i64) -> Result<i64, String> {
    if expiry <= now_daa {
        return Err(format!("--gtd is not in the future (DAA {expiry}, now {now_daa}): give a later time"));
    }
    if expiry > now_daa + MAX_IDLE_DAA {
        return Err(format!(
            "--gtd is more than 90 days ahead (DAA {expiry}, at most {}): an order lives at most 90 days",
            now_daa + MAX_IDLE_DAA
        ));
    }
    if expiry <= active_from {
        return Err(format!(
            "--gtd is not after the order's activation (DAA {active_from}): the order would expire before it activates"
        ));
    }
    Ok(expiry)
}

/// The activation DAA score of a quick-amended order (0 when it has none).
fn active_from_of(s: &AnyState) -> i64 {
    match s {
        AnyState::KobAsk(x) | AnyState::KobAskKron(x) => x.active_from,
        AnyState::KobBid(x) | AnyState::KobBidKron(x) => x.active_from,
        AnyState::KobCondAsk(x) | AnyState::KobCondAskKron(x) => x.active_from,
        AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x) => x.active_from,
        _ => 0,
    }
}

/// `kob replace --price P` of a plain order (finding R9FC2-1): from then on it trades at exactly P.
///
/// An order stored as an auction (a limit that crossed at placement, a Dutch sell, a rising bid) keeps its start in
/// `price` and its limit in `price_end`, with a slope from an origin long past: changing `price` alone would leave it
/// trading at the old limit. So the amended order is a plain fixed-price order, with the schedule of a freshly placed
/// limit ([`FIXED_PRICE`](super::plan::FIXED_PRICE)): price P, no slope, no end. A not-yet-active order keeps its
/// activation; one already active has none, as a placed limit. A TWAP / DCA whose slices are auctions (`interval > 0`
/// with a slope) is refused: each slice would still run its own auction from P, so it is cancelled and placed again.
#[allow(clippy::too_many_arguments)]
fn set_fixed_price(
    price: &mut i64,
    slope: &mut i64,
    price_end: &mut i64,
    decay_step: &mut i64,
    active_from: &mut i64,
    interval: i64,
    p: i64,
    now_daa: i64,
) -> Result<Option<String>, String> {
    if interval > 0 && *slope != 0 {
        return Err("a TWAP / DCA whose slices are auctions cannot be given a new price in place: each slice would still 
                    run its own auction from it. Cancel it and place it again"
            .into());
    }
    let f = super::plan::FIXED_PRICE;
    let note = (*slope != 0).then(|| {
        "this order was an auction (its price moving towards its limit): with --price it becomes a fixed-price order that 
         trades at exactly the new price from now on"
            .to_string()
    });
    *price = p;
    (*slope, *price_end, *decay_step) = (f.slope, f.price_end, f.decay_step);
    if *active_from <= now_daa {
        *active_from = 0;
    }
    Ok(note)
}

/// The price a plain order trades at, at DAA `t` (`price_at` of its state; `utxo_daa` is its UTXO's DAA score), and
/// whether it moves (an auction or slices), for the screens (finding R9FC2-1).
pub fn trades_at(s: &AnyState, t: i64, utxo_daa: i64) -> Option<(i64, bool)> {
    match s {
        AnyState::KobAsk(x) | AnyState::KobAskKron(x) => Some((x.price_at(t, utxo_daa)?, x.slope != 0)),
        AnyState::KobBid(x) | AnyState::KobBidKron(x) => Some((x.price_at(t, utxo_daa)?, x.slope != 0)),
        _ => None,
    }
}

/// The price a plain order trades at now, before and after the replace, and its schedule when it has one: the screen
/// never shows a `price` that is not the trading price (finding R9FC2-1).
fn trade_lines(live: &Live, rep: &AnyState, now: i64, u: &TokenUnit) -> Vec<String> {
    let px = |x: i64, s: &AnyState| units::price_per_whole(x, u, s.scale(), units::KAS_DECIMALS, "KAS");
    let shown = |s: &AnyState, utxo_daa: i64| -> Option<String> {
        let (q, moves) = trades_at(s, now, utxo_daa)?;
        let limit = match s {
            AnyState::KobAsk(x) | AnyState::KobAskKron(x) if moves => Some((x.price, x.price_end)),
            AnyState::KobBid(x) | AnyState::KobBidKron(x) if moves => Some((x.price, x.price_end)),
            _ => None,
        };
        Some(match limit {
            Some((start, end)) => format!("{} now (an auction from {} to its limit {})", px(q, s), px(start, s), px(end, s)),
            None => format!("{} (a fixed price)", px(q, s)),
        })
    };
    let mut v = vec![];
    if let Some(t) = shown(&live.order.state, live.order.utxo.block_daa_score as i64) {
        v.push(format!("trades at, before: {t}"));
    }
    if let Some(t) = shown(rep, now) {
        v.push(format!("trades at, after: {t}"));
    }
    v
}

/// The crossing rule of `kob replace --price` (finding R9FC2-1): a new price that crosses the node-checked book is refused
/// (`--crossing reject`, the default) or kept as a fixed price that fills at itself, the matcher keeping the difference
/// (`--crossing limit`). An amend is never turned into an auction: its price is the one given. Without a book the
/// amend needs `--ack-no-guards`, as a placement.
#[allow(clippy::too_many_arguments)]
fn amend_crossing(
    c: &Common,
    node: &str,
    indexer: &str,
    m: &TokenMarket,
    rep: &AnyState,
    price: i64,
    now: i64,
    crossing: super::plan::Crossing,
    ack_no_guards: bool,
) -> Result<Vec<Issue>, Fail> {
    let (side, tip) = match rep {
        AnyState::KobAsk(x) | AnyState::KobAskKron(x) => (Side::Sell, x.tip),
        AnyState::KobBid(x) | AnyState::KobBidKron(x) => (Side::Buy, x.tip),
        _ => return Ok(vec![]),
    };
    let Some(v) = super::book_check::verified_book(indexer, node, &c.network, m, now, 0, false)? else {
        if ack_no_guards {
            return Ok(vec![issue(
                "GUARDS_UNAVAILABLE_ACKNOWLEDGED",
                Severity::Warning,
                "amended without the crossing check (the indexer did not answer for the book)",
            )]);
        }
        return Err(coded(
            "GUARDS_UNAVAILABLE",
            "the book could not be checked for the new price (the indexer did not answer): pass --ack-no-guards to amend without the crossing check",
        )
        .into());
    };
    let Some(t) = super::plan::crossing_touch(&v.book, side, price, tip) else { return Ok(vec![]) };
    match crossing {
        super::plan::Crossing::Limit => Ok(vec![issue(
            "MARKETABLE_LIMIT_FILLS_AT_LIMIT",
            Severity::Warning,
            format!("the new price crosses the market (best {} at {t}): it fills at your price; a matcher keeps the difference", if side == Side::Sell { "bid" } else { "ask" }),
        )]),
        _ => Err(coded(
            "MARKETABLE_REJECTED",
            format!(
                "the new price crosses the market (best {} at {t}): refused, nothing signed. Pass --crossing limit to fill at your price (a matcher keeps the difference), or cancel and place it (a crossing placement starts as an auction)",
                if side == Side::Sell { "bid" } else { "ask" }
            ),
        )
        .into()),
    }
}

/// The replacement state and the KAS that it holds (`amend.ts` `buildReplacement`).
pub fn replacement(live: &Live, i: &AmendInput, now_daa: i64, tick: i64) -> Result<(AnyState, i64, Vec<String>), String> {
    let value = live.order.utxo.amount as i64;
    let mut notes = vec![];
    let on_tick = |what: &str, p: i64| -> Result<i64, String> {
        if p <= 0 {
            return Err(format!("{what} must be greater than zero"));
        }
        if tick > 1 && p % tick != 0 {
            return Err(format!("{what} must be a multiple of the tick ({tick} sompi per token)"));
        }
        Ok(p)
    };
    if i.renew && i.gtd.is_some() {
        return Err("--renew and --gtd exclude each other".into());
    }
    if let Some(d) = i.gtd {
        check_gtd(d, now_daa, active_from_of(&live.order.state))?;
        notes.push(format!("new expiry: DAA {d}, about {} min from now at 10 DAA/s", (d - now_daa) / 600));
    }
    let expiry = |old: i64| match i.gtd {
        Some(d) => d,
        None if i.renew => now_daa + MAX_IDLE_DAA,
        None => old,
    };
    if i.renew {
        notes.push("renewed: good for another 90 days from now".to_string());
    }
    match &live.order.state {
        s @ (AnyState::KobAsk(_) | AnyState::KobAskKron(_) | AnyState::KobBid(_) | AnyState::KobBidKron(_)) => {
            if i.stop.is_some() || i.stop_limit.is_some() {
                return Err("a limit order has no stop".into());
            }
            let mut n = s.clone();
            match &mut n {
                AnyState::KobAsk(x) | AnyState::KobAskKron(x) => {
                    if i.add_kas > 0 {
                        return Err("only a buy order takes --add-kas".into());
                    }
                    if let Some(p) = i.price {
                        notes.extend(set_fixed_price(
                            &mut x.price,
                            &mut x.slope,
                            &mut x.price_end,
                            &mut x.decay_step,
                            &mut x.active_from,
                            x.interval,
                            on_tick("the price", p)?,
                            now_daa,
                        )?);
                    }
                    x.tip = i.tip.unwrap_or(x.tip);
                    if x.tip < 0 || x.tip >= x.price {
                        return Err("the tip must be at least zero and below the price".into());
                    }
                    x.amount_left = i.amount.unwrap_or(x.amount_left);
                    x.min_fill = x.min_fill.min(x.amount_left);
                    x.expiry_daa = expiry(x.expiry_daa);
                    Ok((n, value, notes))
                }
                AnyState::KobBid(x) | AnyState::KobBidKron(x) => {
                    if i.amount.is_some() {
                        return Err(
                            "a buy order keeps its KAS budget: the amount follows from the price (top it up with --add-kas)".into()
                        );
                    }
                    if let Some(p) = i.price {
                        notes.extend(set_fixed_price(
                            &mut x.price,
                            &mut x.slope,
                            &mut x.price_end,
                            &mut x.decay_step,
                            &mut x.active_from,
                            x.interval,
                            on_tick("the price", p)?,
                            now_daa,
                        )?);
                    }
                    x.tip = i.tip.unwrap_or(x.tip);
                    if x.tip < 0 {
                        return Err("the tip cannot be negative".into());
                    }
                    x.expiry_daa = expiry(x.expiry_daa);
                    let v = value + i.add_kas as i64;
                    let min = x.escrow(x.min_fill, 1).ok_or("the new terms do not fit the protocol's numbers")?;
                    if v < min {
                        return Err(format!(
                            "the escrow does not fund one minimum fill at this price: add at least {} with --add-kas",
                            units::kas((min - v) as i128)
                        ));
                    }
                    notes.push(format!(
                        "the buy order can take up to {} base units with its {} escrow",
                        x.buying_power(v),
                        units::kas(v as i128)
                    ));
                    Ok((n, v, notes))
                }
                _ => unreachable!(),
            }
        }
        s @ (AnyState::KobCondAsk(_) | AnyState::KobCondAskKron(_) | AnyState::KobCondBid(_) | AnyState::KobCondBidKron(_)) => {
            if i.add_kas > 0 {
                return Err("--add-kas applies to a plain buy order".into());
            }
            let mut n = s.clone();
            macro_rules! legs {
                ($x:ident, $side:expr) => {{
                    if $x.trail_step > 0 {
                        return Err("a trailing stop cannot be amended: cancel it and place a new one".into());
                    }
                    if $x.parent != [0; 32] {
                        return Err("an exit of a position cannot be amended on its own".into());
                    }
                    let has_tp = $x.tp_price > 0;
                    let has_stop = $x.stop_price > 0;
                    if i.price.is_some() && !has_tp {
                        return Err("this order has no take-profit leg".into());
                    }
                    if (i.stop.is_some() || i.stop_limit.is_some()) && !has_stop {
                        return Err("this order has no stop leg".into());
                    }
                    if has_tp {
                        $x.tp_price = on_tick("the take-profit", i.price.unwrap_or($x.tp_price))?;
                    }
                    if has_stop {
                        $x.stop_price = on_tick("the stop", i.stop.unwrap_or($x.stop_price))?;
                    }
                    if has_tp
                        && has_stop
                        && (if $side == Side::Sell { $x.tp_price <= $x.stop_price } else { $x.tp_price >= $x.stop_price })
                    {
                        return Err("the take-profit must be on the profit side of the stop".into());
                    }
                    if let Some(lim) = i.stop_limit {
                        if if $side == Side::Sell { lim > $x.stop_price } else { lim < $x.stop_price } {
                            return Err("the stop-limit must be on the far side of the stop".into());
                        }
                        $x.slip_bps = slip_for_limit($side, $x.stop_price, lim);
                    }
                    if has_stop && stop_worst_price($side, $x.stop_price, $x.slip_bps) <= 0 {
                        return Err("the stop is too low for its price band".into());
                    }
                    $x.tip = i.tip.unwrap_or($x.tip);
                    $x.amount_left = i.amount.unwrap_or($x.amount_left);
                    $x.min_fill = $x.min_fill.min($x.amount_left);
                    $x.expiry_daa = expiry($x.expiry_daa);
                    $x.armed = 0;
                }};
            }
            match &mut n {
                AnyState::KobCondAsk(x) | AnyState::KobCondAskKron(x) => {
                    let x: &mut CondAskState = x;
                    legs!(x, Side::Sell);
                    if x.tip < 0
                        || x.tip
                            >= (if x.tp_price > 0 { x.tp_price } else { i64::MAX }).min(if x.stop_price > 0 {
                                stop_worst_price(Side::Sell, x.stop_price, x.slip_bps)
                            } else {
                                i64::MAX
                            })
                    {
                        return Err("the tip must be at least zero and below every leg price".into());
                    }
                    Ok((n, value, notes))
                }
                AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x) => {
                    let x: &mut CondBidState = x;
                    legs!(x, Side::Buy);
                    let spend = |st: &CondBidState| st.escrow(1).map(|e| e - st.delivery_carrier);
                    let old = match &live.order.state {
                        AnyState::KobCondBid(o) | AnyState::KobCondBidKron(o) => spend(o),
                        _ => None,
                    };
                    let (Some(o), Some(nw)) = (old, spend(x)) else {
                        return Err("the new terms do not fit the protocol's numbers".into());
                    };
                    let v = value + nw - o;
                    if v <= 0 {
                        return Err("the new terms leave no KAS for the order".into());
                    }
                    Ok((n, v, notes))
                }
                _ => unreachable!(),
            }
        }
        other => Err(format!("a {} cannot be amended here: cancel it and place a new order", other.template_id().name())),
    }
}

/// Whether the amendment can be made in place (`cancel.ts` `amendsInPlace`).
pub fn amends_in_place(live: &Live, rep: &AnyState) -> bool {
    let old = &live.order.state;
    if old.template_id() != rep.template_id() || !live.strays.is_empty() || live.foreign > 0 {
        return false;
    }
    match (old, rep) {
        (AnyState::KobBid(_) | AnyState::KobBidKron(_), _) => true,
        (AnyState::KobAsk(a) | AnyState::KobAskKron(a), AnyState::KobAsk(b) | AnyState::KobAskKron(b)) => {
            live.custody.is_some() && a.amount_left == b.amount_left
        }
        _ => false,
    }
}

/// The amend or cancel-replace transaction of `live` to `rep`, holding `value`.
///
/// See `planAmendInPlace` and `planCancelReplace`.
pub fn build_replace(
    live: &Live,
    rep: &AnyState,
    value: i64,
    funding: &[KeyUtxo],
    token_utxos: &[TokenUtxo],
    markets: &[TokenMarket],
    maker: &[u8; 32],
    fee: &FeeOptions,
    token_carrier: Option<u64>,
    abandon: bool,
) -> Result<(BuiltTx, bool, Vec<String>), String> {
    let mut notes = vec![];
    if amends_in_place(live, rep) {
        let top_up = value as u64 > live.order.utxo.amount;
        let (built, used) = build_with_funding(funding, vec![], |f| {
            Action::AmendOrder(AmendOrder {
                order: live.order.clone(),
                amended: rep.clone(),
                value: (!f.is_empty() || top_up).then_some(value as u64),
                funding: f,
                change: None,
                lock_time: 0,
                deadline: live.deadline,
                records: vec![],
                fee: fee.clone(),
                // an unbound curve: its amend binds it to its custody's token
                custody: if matches!(live.order.state, AnyState::KobCurveAsk(_)) { live.custody.clone() } else { None },
            })
        })?;
        let kept = built.tx.outputs.first().map(|o| o.value).unwrap_or(0);
        let base = if used.is_empty() { live.order.utxo.amount } else { value as u64 };
        if kept + built.fee.fee < base || kept > base + TINY_CHANGE_MAX {
            return Err(format!(
                "the built amend leaves {} on the order, not about {}",
                units::kas(kept as i128),
                units::kas(base as i128)
            ));
        }
        notes.push(if matches!(rep, AnyState::KobBid(_) | AnyState::KobBidKron(_)) {
            "amended in place: the buy order keeps its id and its KAS stays on the order".to_string()
        } else {
            "amended in place: the order keeps its id and its tokens stay in custody (no token transfer)".to_string()
        });
        return Ok((built, true, notes));
    }
    // `--abandon-strays`: nothing an outsider sends stops the maker from replacing an order. The strays a cancel-replace
    // cannot take stay with the ended covenant id and are lost for ever; the plan names each group.
    let lost = |notes: &mut Vec<String>, what: String| {
        notes.push(format!("ABANDONED (--abandon-strays): {what}, owned by the ended covenant id, lost for ever"))
    };
    if live.unlisted > 0 && abandon {
        lost(&mut notes, format!("{} stray UTXO(s) the indexer counts but does not list", live.unlisted));
    } else if live.unlisted > 0 {
        return Err(format!(
            "the indexer counts {} stray UTXO(s) of this order that it does not list; a cancel-replace would leave them locked for ever: run `kob sweep {}` first, then replace (or pass --abandon-strays to lose them) [STRAYS_UNTAKEN]",
            live.unlisted,
            to_hex(&live.cov)
        ));
    }
    if live.foreign > 0 && abandon {
        lost(&mut notes, format!("{} stray UTXO(s) of other tokens", live.foreign));
    } else if live.foreign > 0 {
        return Err(format!(
            "the order's covenant id owns {} stray UTXO(s) of other tokens, which a cancel-replace would leave locked for ever: run `kob sweep {}` first (the order stays live and they come back to you), then replace (or pass --abandon-strays to lose them) [STRAYS_UNTAKEN]",
            live.foreign,
            to_hex(&live.cov)
        ));
    }
    // The tokens that the replacement must hold come from the old custody, the strays and, when
    // short, free tokens.
    let mut tokens: Vec<TokenUtxo> = vec![];
    // A mode-1 order's bought-custody goes to the maker with the cancel.
    let mut strays: Vec<TokenUtxo> = live.bought.iter().chain(live.strays.iter()).cloned().collect();
    for (token, need) in rep.custodies().into_iter().filter(|c| c.1 > 0) {
        let m = markets.iter().find(|m| m.cov == token).ok_or("unknown token of the replacement")?;
        let held: Vec<&TokenUtxo> =
            live.custody.iter().chain(live.prefund.iter()).filter(|c| c.utxo.covenant_id == Some(token)).collect();
        let ext = held.first().map(|h| h.state.extension()).unwrap_or(m.ext);
        let (same, other): (Vec<TokenUtxo>, Vec<TokenUtxo>) = strays
            .iter()
            .cloned()
            .partition(|s| s.utxo.covenant_id != Some(token) || m.family == kob_protocol::Family::Kron || s.state.extension() == ext);
        // A cancel-replace ends the old covenant id: a stray it cannot take would be locked for ever
        // (finding R8F3c-4), and one transfer moves one class of a token.
        if !other.is_empty() && abandon {
            lost(&mut notes, format!("{} token UTXO(s) of another extension commitment", other.len()));
        } else if !other.is_empty() {
            return Err(format!(
                "the order's covenant id owns {} token UTXO(s) of another extension commitment, which a cancel-replace cannot take and would leave locked for ever: run `kob sweep {}` first (the order stays live and they come back to you), then replace (or pass --abandon-strays to lose them) [STRAYS_UNTAKEN]",
                other.len(),
                to_hex(&live.cov)
            ));
        }
        strays = same;
        let slots = m.slots.0.min(MAX_TOKEN_INPUTS);
        if abandon {
            // the strays one transaction cannot also take: the largest are kept, the rest abandoned
            let room = slots.saturating_sub(held.len());
            let (mut mine, rest): (Vec<TokenUtxo>, Vec<TokenUtxo>) =
                strays.iter().cloned().partition(|s| s.utxo.covenant_id == Some(token));
            mine.sort_by_key(|s| std::cmp::Reverse(s.state.amount()));
            if mine.len() > room {
                let gone = mine.split_off(room);
                lost(
                    &mut notes,
                    format!("{} stray UTXO(s) of {} beyond the {slots} token inputs of one transaction", gone.len(), m.name()),
                );
            }
            strays = rest.into_iter().chain(mine).collect();
        }
        let have: i64 = held.iter().map(|h| h.state.amount()).sum::<i64>()
            + strays.iter().filter(|s| s.utxo.covenant_id == Some(token)).map(|s| s.state.amount()).sum::<i64>();
        let inputs = held.len() + strays.iter().filter(|s| s.utxo.covenant_id == Some(token)).count();
        if inputs > slots {
            return Err(format!(
                "the order has more stray token UTXOs than one transaction moves ({slots} inputs): sweep them first (kob sweep), or pass --abandon-strays [STRAYS_UNTAKEN]"
            ));
        }
        if need > have {
            // A top-up joins the plain custody in one output: plain holdings only.
            let usable: Vec<TokenUtxo> =
                usable_token_utxos(m, maker, token_utxos).into_iter().filter(|u| u.state.is_plain()).collect();
            let picked = select_tokens(&usable, need - have, slots - inputs, &m.name()).map_err(|e| e.message)?;
            notes.push(format!(
                "the replacement needs more tokens than the order holds: {} added",
                units::tokens(picked.iter().map(|t| t.state.amount() as i128).sum(), &m.unit())
            ));
            tokens.extend(picked);
        }
    }
    let first = live.custody.as_ref().or(live.prefund.as_ref());
    let carrier =
        token_carrier.or(first.map(|c| c.utxo.amount)).or(tokens.first().map(|t| t.utxo.amount)).unwrap_or(DEFAULT_ORDER_CARRIER);
    let needs = rep.custodies().iter().any(|c| c.1 > 0);
    let mut rep = rep.clone();
    let was_armed = match (&live.order.state, &mut rep) {
        (_, AnyState::KobCondAsk(x) | AnyState::KobCondAskKron(x)) => std::mem::replace(&mut x.armed, 0) != 0,
        (_, AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x)) => std::mem::replace(&mut x.armed, 0) != 0,
        _ => false,
    };
    let old_armed = match &live.order.state {
        AnyState::KobCondAsk(x) | AnyState::KobCondAskKron(x) => x.armed != 0,
        AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x) => x.armed != 0,
        _ => false,
    };
    if was_armed || old_armed {
        notes.push("an amended stop starts unarmed and must trigger again".into());
    }
    let (built, _) = build_with_funding(funding, vec![], |f| {
        Action::CancelOrder(CancelOrder {
            retired: None,
            order: live.order.clone(),
            custody: live.custody.clone(),
            prefund: live.prefund.clone(),
            strays: strays.clone(),
            foreign: vec![],
            tokens: tokens.clone(),
            funding: f,
            change: None,
            replace: Some(Replacement {
                order: rep.clone(),
                value: value as u64,
                token_carrier: needs.then_some(carrier),
                deadline: live.deadline,
            }),
            lock_time: 0,
            records: vec![],
            fee: fee.clone(),
        })
    })?;
    let extra = built.tx.outputs.first().map(|o| o.value as i128).unwrap_or(0) - value as i128;
    if !(0..=TINY_CHANGE_MAX as i128).contains(&extra) {
        return Err(format!("the built replacement holds {extra} sompi more than planned"));
    }
    notes.push("cancel + replace: the order gets a new covenant id".into());
    Ok((built, false, notes))
}

/// The DAA score of a `--gtd` time: a DAA score as given, a UTC time at or before it.
pub fn gtd_daa(clock: &super::plan::Clock, w: When) -> i64 {
    match w {
        When::Daa(d) => d.min(i64::MAX as u64) as i64,
        When::Unix(u) => super::plan::unix_to_daa_bound(clock, u.min(i64::MAX as u64) as i64, true),
    }
}

/// The value flags of `kob replace`.
const REPLACE_VALUE_FLAGS: &[&str] = &[
    "--price",
    "--amount",
    "--tip",
    "--stop",
    "--stop-limit",
    "--add-kas",
    "--take-profit",
    "--exit-tip",
    "--trail-step",
    "--trail-gap",
    "--entry-stop",
    "--carrier",
    "--gtd",
    "--crossing",
];

/// Runs `kob replace`.
pub fn run_replace(args: &[String]) -> i32 {
    let (p, c, signer) = match ctx(args, REPLACE_VALUE_FLAGS, &["--renew", "--ack-no-guards", "--abandon-strays"], REPLACE_USAGE) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let r = (|| -> Result<(Ready, Units), Fail> {
        let [id] = p.pos.as_slice() else { return Err(usage("give exactly one covenant id")) };
        let cov = cov_arg(id).map_err(usage)?;
        let gtd = p.get("--gtd").map(|v| units::parse_when(v, "--gtd")).transpose().map_err(usage)?;
        if gtd.is_some() && p.has("--renew") {
            return Err(usage("--renew and --gtd exclude each other"));
        }
        let node = c.need_node()?;
        let indexer = c.need_indexer()?;
        let mut live = data::live_order(indexer, node, &c.network, &cov)?;
        if gtd.is_some() || p.has("--renew") {
            // A new expiry ends a day order's wall-clock deadline: the record carries none.
            live.deadline = None;
        }
        if live.order.state.maker() != signer.pubkey {
            return Err("this order belongs to another key: only its maker can amend it".into());
        }
        let ms = markets_of(&c, &live)?;
        if super::replan::replans(&live.order.state) {
            return replan_replace(&c, &p, &signer, &live, &ms, gtd);
        }
        for k in ["--take-profit", "--exit-tip", "--trail-step", "--trail-gap", "--entry-stop", "--carrier"] {
            if p.get(k).is_some() {
                return Err(Fail::from(format!(
                    "{k} does not apply to a {} (it is amended with --price, --stop, --stop-limit, --amount, --tip, --add-kas, --renew, --gtd)",
                    live.order.state.template_id().name()
                )));
            }
        }
        let m = &ms[0];
        let u = m.unit();
        let price = |k: &str| p.get(k).map(|v| parse_kas_price(v, &u, live.order.state.scale(), k, false)).transpose().map_err(usage);
        let input = AmendInput {
            price: price("--price")?,
            stop: price("--stop")?,
            stop_limit: price("--stop-limit")?,
            amount: p.get("--amount").map(|v| parse_token_amount(v, &u, "--amount")).transpose().map_err(usage)?,
            tip: p.get("--tip").map(|v| parse_kas_price(v, &u, live.order.state.scale(), "--tip", true)).transpose().map_err(usage)?,
            add_kas: p.get("--add-kas").map(|v| parse_kas(v, "--add-kas", false)).transpose().map_err(usage)?.unwrap_or(0),
            renew: p.has("--renew"),
            gtd: None,
        };
        if input == AmendInput::default() && gtd.is_none() {
            return Err("nothing to change: give --price, --amount, --tip, --stop, --stop-limit, --add-kas, --renew or --gtd".into());
        }
        // Never below the order's own UTXO; a new expiry needs the indexer's witness to agree (finding R9FC-1)
        let health = data::indexer_health(indexer);
        let clock = data::witnessed(health.as_ref(), data::clock(node)?.at_least([live.order.utxo.block_daa_score as i64]));
        if clock.disputed && gtd.is_some() {
            return Err(coded(
                "CLOCK_DISPUTED",
                "the node's and the indexer's view of the chain's time disagree: a new expiry is not set (try again)",
            )
            .into());
        }
        let input = AmendInput { gtd: gtd.map(|w| gtd_daa(&clock, w)), ..input };
        let (rep, value, mut notes) = replacement(&live, &input, clock.daa, m.tick)?;
        let mut cross_issues = vec![];
        if let (Some(want), Some(now)) = (input.price, trades_at(&rep, clock.daa, clock.daa)) {
            // The amended order trades at exactly the price given, from now on: checked on the state itself (finding R9FC2-1).
            if now != (want, false) {
                return Err(
                    coded("AMEND_PRICE_MISMATCH", "the amended order would not trade at the price given: nothing signed").into()
                );
            }
            let crossing = match p.get("--crossing") {
                None | Some("reject") => super::plan::Crossing::Reject,
                Some("limit") => super::plan::Crossing::Limit,
                Some(_) => {
                    return Err(usage("--crossing of an amend is reject (the default) or limit; for an auction, cancel and place"))
                }
            };
            cross_issues = amend_crossing(&c, node, indexer, m, &rep, want, clock.daa, crossing, p.has("--ack-no-guards"))?;
        }
        let funding = data::funding(node, &c.network, &signer.pubkey)?;
        let token_utxos = if rep.custodies().iter().any(|x| x.1 > 0) {
            data::token_utxos(indexer, node, &c.network, m, &signer.pubkey)?
        } else {
            vec![]
        };
        let fee = c.fee_options();
        let (built, in_place, more) =
            build_replace(&live, &rep, value, &funding, &token_utxos, &ms, &signer.pubkey, &fee, None, p.has("--abandon-strays"))?;
        notes.extend(more);
        let mut lines = order_lines(&live, &ms);
        lines.push(format!("replacement: {} holding {}", rep.template_id().name(), units::kas(value as i128)));
        if let Some(a) = rep.amount_left() {
            lines.push(format!("amount: {}", units::tokens(a as i128, &u)));
        }
        // the amended legs and every value that changed
        if let Some(l) = super::place::cond_legs(&rep) {
            let px = |x: i64| units::price_per_whole(x, &u, rep.scale(), units::KAS_DECIMALS, "KAS");
            lines.extend(super::place::leg_lines(&l, &px).into_iter().map(|l| format!("  {l}")));
        }
        lines.extend(changed_lines(&live.order.state, &rep, m, None));
        lines.extend(trade_lines(&live, &rep, clock.daa, &u));
        let mut issues: Vec<Issue> = notes.into_iter().map(|n| issue("REPLACE_NOTE", Severity::Info, n)).collect();
        issues.extend(cross_issues);
        issues.extend(super::plan::min_value_issue(data::min_order_value_of(health.as_ref()), &rep, value as u64));
        issues.extend(ms.iter().filter_map(|m| m.listing_issue(true)));
        Ok((
            Ready {
                title: format!("{} {}", if in_place { "amend in place" } else { "cancel-replace" }, to_hex(&cov)),
                lines,
                issues,
                file: format!("{}.replace.json", to_hex(&cov)),
                // `current` is the order as checked on the node, before the change.
                json: json!({"order": to_hex(&cov), "inPlace": in_place, "current": live.order.state, "replacement": rep, "value": value.to_string()}),
                built,
            },
            units_of(&ms),
        ))
    })();
    match r {
        Ok((ready, units)) => finish(&c, &signer, ready, &units, "this amendment"),
        Err(e) => e.report(&c, "replace"),
    }
}

/// The KAS on every covenant UTXO of an order.
///
/// That is its delivery or exit carrier, else the carrier of its custody.
fn order_carrier(live: &Live) -> Option<u64> {
    let c = match &live.order.state {
        AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x) => Some(x.delivery_carrier),
        AnyState::KobIfdBid(x) | AnyState::KobIfdBidKron(x) => Some(x.delivery_carrier),
        AnyState::KobIfdAsk(x) | AnyState::KobIfdAskKron(x) => Some(x.exit_carrier),
        AnyState::KobPair(x) => Some(x.delivery_carrier),
        AnyState::KobCondPair(x) => Some(x.delivery_carrier),
        AnyState::KobIfdPair(x) => Some(x.delivery_carrier),
        _ => None,
    };
    c.map(|c| c as u64).or(live.custody.as_ref().map(|u| u.utxo.amount)).filter(|c| *c >= super::place::MIN_CARRIER)
}

/// `kob replace` of a trailing stop, an if-done entry or a pair order.
///
/// The order is taken as its intent with the changes, and re-planned so that the own KAS and
/// custody of the order come back. It is then cancelled and replaced in one transaction.
fn replan_replace(
    c: &Common,
    p: &Parsed,
    signer: &Signer,
    live: &Live,
    ms: &[TokenMarket],
    gtd: Option<When>,
) -> Result<(Ready, Units), Fail> {
    use super::replan::{intent_from_order, lifetime_of, replace_env, Changes};
    let node = c.need_node()?;
    if p.get("--add-kas").is_some() {
        return Err("--add-kas applies to a plain buy order; this order is re-planned from its terms".into());
    }
    let s = &live.order.state;
    let a = &ms[0];
    let b = ms.get(1);
    let ua = a.unit();
    let scale = s.scale();
    // The plan places prices at the market's scale: an order of another scale would be re-placed
    // 10^k off, so it is not re-planned.
    if scale != a.scale {
        return Err(format!(
            "the order prices at {scale} base units per whole token and the market of {} at {}: it is not re-planned (cancel it and place anew)",
            a.name(),
            a.scale
        )
        .into());
    }
    let price = |k: &str| -> Result<Option<i64>, Fail> {
        p.get(k)
            .map(|v| match b {
                Some(bm) => units::parse_pair_price(v, &ua, scale, &bm.unit(), k),
                None => parse_kas_price(v, &ua, scale, k, false),
            })
            .transpose()
            .map_err(usage)
    };
    let delta = |k: &str| -> Result<Option<i64>, Fail> {
        p.get(k)
            .map(|v| match b {
                Some(bm) => units::parse_pair_delta(v, &ua, scale, &bm.unit(), k),
                None => parse_kas_price(v, &ua, scale, k, true),
            })
            .transpose()
            .map_err(usage)
    };
    let tip = |k: &str| p.get(k).map(|v| parse_kas_price(v, &ua, scale, k, true)).transpose().map_err(usage);
    let ch = Changes {
        price: price("--price")?,
        take_profit: price("--take-profit")?,
        stop: price("--stop")?,
        stop_limit: price("--stop-limit")?,
        amount: p.get("--amount").map(|v| parse_token_amount(v, &ua, "--amount")).transpose().map_err(usage)?,
        tip: tip("--tip")?,
        exit_tip: tip("--exit-tip")?,
        trail_step: delta("--trail-step")?,
        trail_gap: delta("--trail-gap")?,
        entry_stop: price("--entry-stop")?,
        renew: p.has("--renew"),
    };
    if ch == Changes::default() && p.get("--carrier").is_none() && gtd.is_none() {
        return Err("nothing to change: give a new price, stop, amount, tip, trail, --carrier, --renew or --gtd".into());
    }
    let clock = data::indexer_witness(c.need_indexer()?, data::clock(node)?.at_least([live.order.utxo.block_daa_score as i64]));
    let expiry = s.expiry().map(|e| e.0).unwrap_or(0);
    // `--gtd` dates the replacement; the plan checks it as it checks `kob place --gtd`.
    let lifetime = match gtd {
        Some(When::Unix(u)) => super::plan::Lifetime::GtdUnix(u.min(i64::MAX as u64) as i64),
        Some(When::Daa(d)) => super::plan::Lifetime::GtdDaa(d.min(i64::MAX as u64) as i64),
        None => lifetime_of(expiry, live.genesis_daa, live.deadline, ch.renew),
    };
    let intent = intent_from_order(s, lifetime, clock.daa, &ch)?;
    // What the replacement draws on: the own KAS and custody of the order, as stand-ins, and the
    // free tokens of A and B of the maker.
    let needs = super::place::Needs { a: true, b: b.is_some() };
    let (mut env, notes) = super::place::env_of(c, a, b, needs, signer.pubkey)?;
    env.carrier = super::place::carrier_arg(p).map_err(usage)?.or(order_carrier(live));
    env.guards_acknowledged = p.has("--ack-no-guards");
    env.market_start_ack = true;
    env.delivery = super::delivery::request_of(s);
    let penv = replace_env(&env, &live.cov, s, live.order.utxo.amount);
    let plan = super::plan::plan_order(&penv, &intent);
    let Some(req) = plan.request.clone().filter(|_| plan.ok) else {
        super::flow::print_issues(&plan.issues, c.json);
        return Err("the replacement could not be planned: nothing signed".into());
    };
    let rep = req.order.clone();
    let value = req.value as i64;
    let token_carrier = (req.token_carrier > 0).then_some(req.token_carrier);
    let mut token_utxos = env.token_utxos.clone();
    if let Some(pp) = &env.pair {
        token_utxos.extend(pp.quote_utxos.iter().cloned());
    }
    let fee = c.fee_options();
    let (built, _, more) = build_replace(
        live,
        &rep,
        value,
        &env.funding,
        &token_utxos,
        ms,
        &signer.pubkey,
        &fee,
        token_carrier,
        p.has("--abandon-strays"),
    )?;
    let mut lines = order_lines(live, ms);
    lines.push(format!("replacement: {} holding {}", rep.template_id().name(), units::kas(value as i128)));
    lines.extend(changed_lines(s, &rep, a, b));
    lines.extend(super::place::plan_lines(&plan, a, b).into_iter().map(|l| format!("  {l}")));
    let mut issues: Vec<Issue> = plan.issues.iter().filter(|i| i.severity != Severity::Error).cloned().collect();
    issues.extend(notes);
    // A registry token that is not tradable is refused here, as for every amendment. Its program
    // is pending review, which is not supported.
    issues.extend(ms.iter().filter_map(|m| m.listing_issue(true)));
    issues.extend(more.into_iter().map(|n| issue("REPLACE_NOTE", Severity::Info, n)));
    let mut states = vec![serde_json::to_value(&rep).unwrap_or_default()];
    states.extend(plan.states.iter().skip(1).map(|x| serde_json::to_value(x).unwrap_or_default()));
    Ok((
        Ready {
            title: format!("cancel-replace {}", to_hex(&live.cov)),
            lines,
            issues,
            file: format!("{}.replace.json", to_hex(&live.cov)),
            json: json!({"order": to_hex(&live.cov), "inPlace": false, "current": live.order.state, "replacement": rep, "states": states, "value": value.to_string()}),
            built,
        },
        units_of(ms),
    ))
}

// ---------------------------------------------------------------------------- cancel

/// The help text of `kob cancel`.
pub const CANCEL_USAGE: &str = "\
kob cancel: the maker's cancel of live orders by covenant id (the indexer's view, every UTXO checked on the node), or from saved views

USAGE
  kob cancel <COVENANT_ID>... [--abandon-strays] [options]
  kob cancel --view <FILE>... [--abandon-strays] [options]

  The order's KAS, its custody, a collected buy's bought tokens, the strays of its own token(s) and foreign strays (other tokens sent to it) return to
  the maker in one transaction per order. The custody is the one the order's state pins (token, amount, extension
  commitment), at any outpoint of its script on the node; a view naming another one is not trusted. A cancel ends the
  order's covenant id, after which nothing can move a token it owns: when the node shows strays one transaction cannot
  take (another extension commitment, or more than the program's token inputs), the cancel is refused and says to run
  `kob sweep <id>` first (the order stays live and they come back). Fee from the released KAS, else the smallest
  sufficient KAS UTXO of the key.
  --abandon-strays  cancel anyway: each stray that cannot be taken is named in the plan, and it is lost for ever. Without
                it (with or without --yes) such a cancel is refused.
  An order under an older contract version (a retired template of this build's cancel-only table, which the indexer's
  single-order view marks `cancel_only`) is cancelled through that template's own cancel entry; nothing else is built
  for it.

  --view FILE   repeatable: a saved indexer order view (GET /v1/orders/{id}) or a page of views ({\"items\":[..]}, e.g.
                GET /v1/orders?maker=<pubkey>&status=active). It needs no indexer. Orders of other makers are skipped. The
                view must name the order's current UTXO and its proven state; the node must hold an unspent output at the
                order's script with its covenant id at that outpoint, else the view is refused as stale. The custody and
                every stray are looked up on the node the same way (a stray the node does not hold is left out). A backup
                or export file is not a view: `kob recover` reads those.
";

/// The help text of `kob sweep`.
pub const SWEEP_USAGE: &str = "\
kob sweep: return the strays of live orders to the maker; the order continues unchanged

USAGE
  kob sweep <COVENANT_ID>... [options]
  kob sweep --all [options]
  kob sweep --view <FILE>... [options]

  The maker's `cancel` entry continues the order IN PLACE: same covenant id, same script, custody untouched; strays of the
  order's own token (a cross limit: also token B) and foreign strays (tokens of other covenant ids, moved with the
  `program` the view names) go back to the maker, one output per token. Per token at most the program's token inputs and one
  extension commitment (the first stray's) per transaction: the rest is reported, run again after this one confirms. A stray
  without a proven state (or a foreign one without a program) is skipped. The order's 90-day idle window restarts with the
  sweep. An order under an older contract version is only cancelled (`kob cancel`).
  Fee: a plain ask pays from its carrier; every other kind adds the smallest sufficient plain KAS UTXO of the key.

  --all         every live order of the key's maker (the indexer's list), each read as by covenant id; orders with no
                strays are skipped
  --view FILE   repeatable: a saved indexer order view or a page of views, as for `kob cancel --view` (no indexer needed;
                orders of other makers are skipped; every UTXO is looked up on the node)
";

/// Where the orders of a sweep or cancel come from.
enum Source {
    /// A covenant id: the indexer's view of it. `true` when the person named it, `false` when --all listed it.
    Id(String, bool),
    /// A saved view: one order of a file.
    View(Box<crate::inputs::View>),
}

/// The built order of a source, or why it is skipped or refused.
type Prepared = Result<(Ready, Units), crate::order::Outcome>;

/// Runs `kob cancel`.
pub fn run_cancel(args: &[String]) -> i32 {
    run_ops(crate::order::Op::Cancel, args, CANCEL_USAGE)
}

/// Runs `kob sweep`.
pub fn run_sweep(args: &[String]) -> i32 {
    run_ops(crate::order::Op::Sweep, args, SWEEP_USAGE)
}

/// The sweep or the cancel of each order named by covenant id or by `--view` file.
fn run_ops(op: crate::order::Op, args: &[String], usage_text: &str) -> i32 {
    let sweep = op == crate::order::Op::Sweep;
    let name = if sweep { "sweep" } else { "cancel" };
    let bools: &[&str] = if sweep { &["--all"] } else { &["--abandon-strays"] };
    let (p, c, signer) = match ctx_checked(args, &["--view"], bools, usage_text, |p| {
        if p.pos.is_empty() && p.get("--view").is_none() && !p.has("--all") {
            return Err(format!("give at least one covenant id or --view FILE{}", if sweep { " (or --all)" } else { "" }));
        }
        Ok(())
    }) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let mut code = 0;
    // The ids as given, then the saved views, then (--all) the key's live orders.
    let mut sources: Vec<Source> = p.pos.iter().map(|id| Source::Id(id.clone(), true)).collect();
    for file in p.vals.get("--view").into_iter().flatten() {
        match crate::inputs::read_file(std::path::Path::new(file), &c.network) {
            Ok(parsed) if !parsed.entries.is_empty() => {
                eprintln!("error: {file}: not an indexer order view (use `kob recover` for backup and export files)");
                code = 1;
            }
            Ok(parsed) => {
                for r in &parsed.rejected {
                    eprintln!("rejected {}: {}", crate::text::clean_long(&r.source, 400), crate::text::clean_long(&r.reason, 400));
                    code = 1;
                }
                sources.extend(parsed.views.into_iter().map(|v| Source::View(Box::new(v))));
            }
            Err(e) => {
                eprintln!("error: {e}");
                code = 1;
            }
        }
    }
    if p.has("--all") {
        let listed = c.need_indexer().and_then(|ix| super::views::fetch_orders(ix, &signer.pubkey, None, false));
        match listed {
            Ok((items, cut)) => {
                sources.extend(items.iter().filter_map(|o| o["covenant_id"].as_str()).map(|id| Source::Id(id.to_string(), false)));
                // never "swept everything" from a list not read to its end
                if let Some(why) = cut {
                    eprintln!(
                        "error: the indexer's list of your live orders is incomplete ({why}): the orders it shows are swept, others may remain"
                    );
                    code = 1;
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                code = 1;
            }
        }
    }
    let abandon = !sweep && p.has("--abandon-strays");
    // An order the person named by id that is skipped is an error. From a file or from --all,
    // skipping another maker's order or an order with nothing to do is the normal case.
    for src in sources {
        let (named, r) = match src {
            Source::Id(id, named) => (named, order_of_id(&c, &signer, op, &id, abandon)),
            Source::View(v) => (false, order_of_view(&c, &signer, op, &v, None, abandon)),
        };
        let c2 = match r {
            Ok(Ok(ready)) => finish_or(&c, &signer, Ok(ready), &format!("this {name}")),
            Ok(Err(o)) => {
                eprintln!("{}: {}", o.status, o.json["reason"].as_str().unwrap_or(""));
                i32::from(o.status != "skipped" || named)
            }
            Err(e) => finish_or(&c, &signer, Err(e), ""),
        };
        if c2 != 0 {
            code = c2;
        }
    }
    code
}

/// The order of a covenant id, read from the indexer.
fn order_of_id(c: &Common, signer: &Signer, op: crate::order::Op, id: &str, abandon: bool) -> Result<Prepared, Fail> {
    let cov = cov_arg(id).map_err(usage)?;
    // A cancel needs no indexer: say how, when it cannot be asked (finding R3A-1).
    let no_indexer = |e: String| -> Fail {
        match op {
            crate::order::Op::Cancel => Fail::from(format!(
                "{e}\n  without an indexer: `kob recover --from <backup or export file> --cancel` finds and cancels the order \
                 from the node alone (a partly filled order: add --amount-left; `kob recover --help`), or `kob cancel --view \
                 FILE` with a saved view of its current UTXO"
            )),
            crate::order::Op::Sweep => Fail::from(e),
        }
    };
    let indexer = c.need_indexer().map_err(no_indexer)?;
    let v = super::http::get_ok(indexer, &format!("/v1/orders/{}", to_hex(&cov)), data::INDEXER_TIMEOUT).map_err(no_indexer)?;
    let parsed = crate::inputs::parse(&v, &format!("indexer order {}", to_hex(&cov)), &c.network)?;
    let view = parsed.views.into_iter().next().ok_or("the indexer's view of the order is not usable")?;
    order_of_view(c, signer, op, &view, Some(indexer), abandon)
}

/// The sweep or cancel of one view: shown and built, or why it is skipped or refused.
///
/// With an `indexer` the live order is read as well, which names the tokens in the plan.
fn order_of_view(
    c: &Common,
    signer: &Signer,
    op: crate::order::Op,
    view: &crate::inputs::View,
    indexer: Option<&str>,
    abandon: bool,
) -> Result<Prepared, Fail> {
    let node = c.need_node()?.to_string();
    let o = crate::order::Opts { op, node: node.clone(), network: c.network.clone(), fee: c.fee_options(), abandon_strays: abandon };
    let prepared = match crate::order::prepare(view, &o, signer.pubkey)? {
        Ok(x) => x,
        Err(out) => return Ok(Err(out)),
    };
    let cov = view.covenant_id;
    let live = indexer.and_then(|ix| data::live_order(ix, &node, &c.network, &cov).ok());
    let ms = live.as_ref().and_then(|l| markets_of(c, l).ok()).unwrap_or_default();
    let mut lines = live.as_ref().map(|l| order_lines(l, &ms)).unwrap_or_default();
    lines.push(prepared.disclosure.clone());
    let issues = prepared
        .left
        .iter()
        .map(|l| {
            issue(
                "CANCEL_LEFT_BEHIND",
                Severity::Warning,
                format!("left behind {}: {}", l["outpoint"].as_str().unwrap_or(""), l["reason"].as_str().unwrap_or("")),
            )
        })
        .collect();
    let title = format!("{} {}", if op == crate::order::Op::Sweep { "sweep" } else { "cancel" }, to_hex(&cov));
    Ok(Ok((Ready { title, lines, issues, file: prepared.name, json: prepared.info, built: prepared.built }, units_of(&ms))))
}

fn finish_or(c: &Common, signer: &Signer, r: Result<(Ready, Units), Fail>, what: &str) -> i32 {
    match r {
        Ok((ready, units)) => finish(c, signer, ready, &units, what),
        Err(e) => e.report(c, what),
    }
}

// ---------------------------------------------------------------------------- refund

/// The help text of `kob refund`.
pub const REFUND_USAGE: &str = "\
kob refund: the permissionless refund of an order that has ended (expiry, 90 days idle, an IOC / FOK's kill time)

USAGE
  kob refund <COVENANT_ID> [--no-funding] [options]

  The order's KAS and custody go back to its maker; whoever sends the refund (any key: a keeper) keeps the order's
  refundTip minus the network fee, as change to the signing key. Like the keepers, a refund first adds one KAS UTXO of
  the key (at least 1 KAS) so the tip comes back as change, and goes without it when that earns more (--no-funding: never).
  A refund never moves strays: the maker's cancel does.
";

/// Runs `kob refund`.
pub fn run_refund(args: &[String]) -> i32 {
    let (p, c, signer) = match ctx(args, &[], &["--no-funding"], REFUND_USAGE) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let r = (|| -> Result<(Ready, Units), Fail> {
        let [id] = p.pos.as_slice() else { return Err(usage("give exactly one covenant id")) };
        let cov = cov_arg(id).map_err(usage)?;
        let node = c.need_node()?;
        let indexer = c.need_indexer()?;
        let live = data::live_order(indexer, node, &c.network, &cov)?;
        let clock = data::clock(node)?.at_least([live.order.utxo.block_daa_score as i64]);
        let due = live.order.state.refund_due(live.order.utxo.block_daa_score as i64).ok_or("no refund time")?;
        if due > clock.daa {
            return Err(format!("not refundable before DAA {due} (now {}, about {} s)", clock.daa, (due - clock.daa) / 10).into());
        }
        let ms = markets_of(&c, &live).unwrap_or_default();
        let funding = data::funding(node, &c.network, &signer.pubkey)?;
        let fee = c.fee_options();
        let holding = live.order.state.custody_amount().unwrap_or(0) > 0 || live.order.state.is_pair();
        let make = |f: Vec<KeyUtxo>| RefundOrder {
            order: live.order.clone(),
            custody: if holding { live.custody.clone() } else { None },
            prefund: live.prefund.clone(),
            foreign: vec![],
            lock_time: due as u64,
            funding: f,
            change: Some(signer.pubkey),
            fee: fee.clone(),
            bought_custody: live.bought.clone(),
        };
        let earned = |b: &BuiltTx| -> i128 {
            let me = kob_protocol::tx::spk_to_string(&p2pk_spk(&signer.pubkey));
            let out: i128 =
                b.tx.outputs.iter().filter(|o| o.script_public_key == me && o.covenant.is_none()).map(|o| o.value as i128).sum();
            let inp: i128 =
                b.tx.inputs
                    .iter()
                    .zip(&b.plans)
                    .filter(|(_, pl)| matches!(pl, kob_protocol::tx::SigPlan::P2pk { pubkey } if *pubkey == signer.pubkey))
                    .map(|(i, _)| i.utxo.amount as i128)
                    .sum();
            out - inp
        };
        let seed: Option<KeyUtxo> = if p.has("--no-funding") {
            None
        } else {
            let mut f: Vec<&KeyUtxo> = funding.iter().filter(|u| u.utxo.amount >= ONE_KAS).collect();
            f.sort_by_key(|u| u.utxo.amount);
            f.first().map(|u| (*u).clone())
        };
        let with = seed.and_then(|s| build(&Action::RefundOrder(make(vec![s]))).ok());
        let without = build(&Action::RefundOrder(make(vec![])));
        let built = match (with, without) {
            (Some(a), Ok(b)) => {
                if earned(&a) >= earned(&b) {
                    a
                } else {
                    b
                }
            }
            (Some(a), Err(_)) => a,
            (None, Ok(b)) => b,
            (None, Err(e)) => return Err(format!("the protocol refused the refund: {e}").into()),
        };
        let gain = earned(&built);
        let mut lines = order_lines(&live, &ms);
        lines.push(format!("refundable since DAA {due} (now {})", clock.daa));
        lines.push(format!("the order's KAS and custody return to its maker {}", show_id(&live.order.state.maker(), "")));
        lines.push(format!(
            "refund tip: {}; you {} {} after the fee",
            units::kas(refund_tip(&live.order.state) as i128),
            if gain >= 0 { "earn" } else { "pay" },
            units::kas(gain.abs())
        ));
        let mut issues = vec![];
        if gain < 0 {
            issues.push(issue(
                "REFUND_COSTS",
                Severity::Warning,
                "the refund tip does not cover the network fee: this refund costs you KAS",
            ));
        }
        if !live.strays.is_empty() || live.foreign > 0 {
            issues.push(issue(
                "REFUND_STRAYS_STAY",
                Severity::Warning,
                "a refund does not move stray tokens sent to this order; the maker's cancel does",
            ));
        }
        Ok((
            Ready {
                title: format!("refund {}", to_hex(&cov)),
                lines,
                issues,
                file: format!("{}.refund.json", to_hex(&cov)),
                json: json!({"order": to_hex(&cov), "due": due, "earned": gain.to_string()}),
                built,
            },
            units_of(&ms),
        ))
    })();
    finish_or(&c, &signer, r, "this refund")
}

// ---------------------------------------------------------------------------- claim

/// The help text of `kob claim`.
pub const CLAIM_USAGE: &str = "\
kob claim: take what a collected buy order bought (it holds the tokens until you claim them, or it ends)

USAGE
  kob claim <COVENANT_ID> [--merge] [options]
  kob claim <COVENANT_ID> --sell --price P [--amount AMOUNT] [--tip T] [--min-fill AMOUNT] [--carrier KAS] [--end]
                          [--ack-no-guards] [options]

  Claim: the bought tokens come to you as one UTXO; the order goes on with the same id and KAS, plus one delivery
  carrier for its next custody. --merge adds your plain UTXOs of the token to it. --sell places an ask of the claimed
  tokens at P in the same transaction (--amount defaults to all of them, more takes your own UTXOs, the rest comes
  to you); --end then ends a buy order and returns its KAS. A pair order is claimed or merged, not sold. Your key pays
  the carrier and the fee from its KAS; only the maker claims.
";

/// The delivery carrier of a delivering order.
fn delivery_carrier_of(s: &AnyState) -> i64 {
    match s {
        AnyState::KobBid(x) | AnyState::KobBidKron(x) => x.delivery_carrier,
        AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x) => x.delivery_carrier,
        AnyState::KobPair(x) => x.delivery_carrier,
        AnyState::KobCondPair(x) => x.delivery_carrier,
        _ => 0,
    }
}

/// Runs `kob claim`.
pub fn run_claim(args: &[String]) -> i32 {
    let sell_only = ["--price", "--amount", "--tip", "--min-fill", "--carrier", "--end", "--ack-no-guards"];
    let (p, c, signer) = match ctx_checked(
        args,
        &["--price", "--amount", "--tip", "--min-fill", "--carrier"],
        &["--merge", "--sell", "--end", "--ack-no-guards"],
        CLAIM_USAGE,
        |p| {
            if p.has("--merge") && p.has("--sell") {
                return Err("--merge and --sell exclude each other (a sell gathers the tokens it needs)".into());
            }
            if !p.has("--sell") {
                if let Some(k) = sell_only.iter().find(|k| p.get(k).is_some() || p.has(k)) {
                    return Err(format!("{k} belongs to --sell"));
                }
            } else if p.get("--price").is_none() {
                return Err("--sell needs --price P".into());
            }
            Ok(())
        },
    ) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let r = (|| -> Result<(Ready, Units), Fail> {
        let [id] = p.pos.as_slice() else { return Err(usage("give exactly one covenant id")) };
        let cov = cov_arg(id).map_err(usage)?;
        let node = c.need_node()?;
        let indexer = c.need_indexer()?;
        let live = data::live_order(indexer, node, &c.network, &cov)?;
        let s = &live.order.state;
        if s.maker() != signer.pubkey {
            return Err("this order is not yours: only its maker claims".into());
        }
        let Some(custody) = live.bought.clone() else {
            return Err("this order holds nothing bought (it delivers each fill, or was claimed already)".into());
        };
        let ms = markets_of(&c, &live)?;
        let m = ms.iter().find(|m| Some(m.cov) == custody.utxo.covenant_id).ok_or("the bought token is not known")?.clone();
        let bought = custody.state.amount();
        let cap = m.slots.0.min(MAX_TOKEN_INPUTS).min(m.family.max_tok_in()).saturating_sub(1);
        let wallet = || -> Result<Vec<TokenUtxo>, Fail> {
            let all = data::token_utxos(indexer, node, &c.network, &m, &signer.pubkey)?;
            let mut v: Vec<TokenUtxo> =
                usable_token_utxos(&m, &signer.pubkey, &all).into_iter().filter(|u| u.state.is_plain()).collect();
            v.sort_by_key(|u| std::cmp::Reverse(u.state.amount()));
            Ok(v)
        };
        let mut lines = order_lines(&live, &ms);
        let mut issues: Vec<Issue> = vec![];
        let (mut tokens, mut place, mut plan_note) = (vec![], None, None);
        if p.has("--merge") {
            tokens = wallet()?.into_iter().take(cap).collect();
            if tokens.is_empty() {
                return Err("no plain UTXO of this token to merge: a plain claim takes the bought tokens alone".into());
            }
        } else if p.has("--sell") {
            if s.is_pair() {
                return Err("a pair order's bought tokens are claimed (or merged); place their ask with kob place".into());
            }
            let ua = m.unit();
            let price = parse_kas_price(p.get("--price").unwrap_or_default(), &ua, m.scale, "--price", false).map_err(usage)?;
            let tip = p.get("--tip").map(|v| parse_kas_price(v, &ua, m.scale, "--tip", true)).transpose().map_err(usage)?;
            let amount = match p.get("--amount") {
                Some(v) => parse_token_amount(v, &ua, "--amount").map_err(usage)?,
                None => bought,
            };
            let min_fill = p.get("--min-fill").map(|v| parse_token_amount(v, &ua, "--min-fill")).transpose().map_err(usage)?;
            if amount > bought {
                let usable = wallet()?;
                tokens = select_tokens(&usable, amount - bought, cap, &m.name()).map_err(|e| e.message)?;
            }
            // The planner draws the ask's custody from the claimed tokens: they stand in as a UTXO of the maker.
            let (mut env, notes) = super::place::env_of(&c, &m, None, super::place::Needs::default(), signer.pubkey)?;
            env.carrier = super::place::carrier_arg(&p).map_err(usage)?.or(Some(custody.utxo.amount));
            env.guards_acknowledged = p.has("--ack-no-guards");
            env.market_start_ack = true;
            let stand_in = TokenUtxo {
                utxo: kob_protocol::tx::Utxo {
                    transaction_id: [0xff; 32],
                    index: 1,
                    amount: custody.utxo.amount,
                    block_daa_score: 0,
                    covenant_id: Some(m.cov),
                },
                state: kob_protocol::state::TokenState::user(m.program, bought, signer.pubkey, m.ext),
            };
            env.token_utxos = std::iter::once(stand_in).chain(tokens.iter().cloned()).collect();
            let intent = super::plan::Intent::Limit(super::plan::LimitIntent {
                side: Side::Sell,
                amount,
                price,
                tip: tip.unwrap_or(0),
                min_fill,
                lifetime: super::plan::Lifetime::Gtc,
                active_from: None,
                crossing: super::plan::Crossing::Auction,
                max_fills: None,
            });
            let plan = super::plan::plan_order(&env, &intent);
            let Some(req) = plan.request.clone().filter(|_| plan.ok) else {
                super::flow::print_issues(&plan.issues, c.json);
                return Err("the ask could not be planned: nothing signed".into());
            };
            issues.extend(plan.issues.iter().filter(|i| i.severity != Severity::Error).cloned());
            issues.extend(notes);
            plan_note = Some(super::place::plan_lines(&plan, &m, None));
            place = Some(Replacement {
                order: req.order.clone(),
                value: req.value,
                token_carrier: (req.token_carrier > 0).then_some(req.token_carrier),
                deadline: req.deadline,
            });
        }
        let funding = data::funding(node, &c.network, &signer.pubkey)?;
        let fee = c.fee_options();
        let carrier = delivery_carrier_of(s);
        let end = p.has("--end");
        let make = |f: Vec<KeyUtxo>| ClaimOrder {
            order: live.order.clone(),
            bought_custody: custody.clone(),
            tokens: tokens.clone(),
            place: place.clone(),
            end,
            value: None,
            token_carrier: None,
            funding: f,
            change: Some(signer.pubkey),
            lock_time: 0,
            records: vec![],
            fee: fee.clone(),
        };
        let mut pool = funding.clone();
        pool.sort_by_key(|u| u.utxo.amount);
        let seed = pool.iter().find(|u| u.utxo.amount >= carrier as u64 + ONE_KAS).or(pool.last()).cloned();
        let (built, _) = build_with_funding(&funding, seed.into_iter().collect(), |f| Action::ClaimOrder(make(f)))?;
        let u = m.unit();
        lines.push(format!("claim: {} bought, held by the order, go to you as one plain UTXO", units::tokens(bought as i128, &u)));
        if !tokens.is_empty() {
            let have: i128 = tokens.iter().map(|t| t.state.amount() as i128).sum();
            lines.push(format!(
                "{} of your own {} UTXO(s) {}",
                units::tokens(have, &u),
                tokens.len(),
                if place.is_some() { "join the ask" } else { "join it" }
            ));
        }
        lines.push(if end {
            "the order ends: its KAS comes back to you".to_string()
        } else {
            format!("the order goes on with the same id (+ {} for its next custody)", units::kas(carrier as i128))
        });
        if let Some(l) = plan_note {
            lines.push("sold in the same transaction:".into());
            lines.extend(l.into_iter().map(|x| format!("  {x}")));
        }
        Ok((
            Ready {
                title: format!("claim {}", to_hex(&cov)),
                lines,
                issues,
                file: format!("{}.claim.json", to_hex(&cov)),
                json: json!({"order": to_hex(&cov), "bought": bought.to_string(), "merged": tokens.len(), "sell": place.is_some(), "ends": end}),
                built,
            },
            units_of(&ms),
        ))
    })();
    finish_or(&c, &signer, r, "this claim")
}

// ---------------------------------------------------------------------------- take

/// The help text of `kob take`.
pub const TAKE_USAGE: &str = "\
kob take: fill a resting order as the taker, at its own price (an Executor's fill transaction with one order)

USAGE
  kob take <COVENANT_ID> --amount AMOUNT [--token TOKEN_ID] [--max-price P | --min-price P] [--carrier KAS] [options]

  An order that sells (a limit / IOC / FOK / Dutch sell, a take-profit sell, a sell-first entry): you pay the maker its
  price less its tip in KAS from your KAS UTXOs (the tip is the executor's, and here you are the executor) and receive
  AMOUNT of the token (on a token output carrying --carrier, default 1KAS).
  An order that buys (a limit buy, a take-profit buy, a buy-first entry): you deliver AMOUNT of your tokens and receive
  its price plus its tip in KAS. The fill must respect the order's minimum fill, its slices and its activation; a
  decaying or rising order is filled at its price at the transaction's lock time (now - 10 DAA, from the node's DAA
  clock). Pair orders and stops are not taken here.
  An order whose token program or extension commitment (class) is not the market's is refused before signing: units
  of another class under the same covenant id are another token. When no list names the token's class, the plan says
  that the class is the order's own. A token whose ticker the indexer alone names, and that does not follow the
  declared-symbol rule (an ASCII letter first, then letters and digits, at most 16, not a unit word), has no ticker:
  name it by covenant id and give amounts in base units (`1250base`).

PRICE BOUND
  --max-price P   a fill that buys (taking a sell order) pays at most P per whole token
  --min-price P   a fill that sells (taking a buy order) receives at least P per whole token
                  P as --price of `kob place` (0.24KAS or 24000000sompi). The price compared is the one the fill
                  settles at: the order's price at the signed lock time, less its tip (buying) or plus its tip
                  (selling); the network fee is not in it. A worse price is refused before signing. The maker can
                  amend an order and an auction moves with the lock time, so --yes needs a bound.

TOKEN PIN
  --token ID      the covenant id (64 hex) of the token you mean to trade. The order's state, checked on the node,
                  must trade it, or nothing is signed: an order id listed under another token's book is refused.
                  Required with --yes.
";

/// The token pin of `kob take`: `--token` as a covenant id, required with `--yes`.
fn take_token_pin(p: &Parsed) -> Result<Option<[u8; 32]>, String> {
    match p.get("--token") {
        Some(v) => kob_protocol::registry::parse_hex32(v)
            .map(Some)
            .ok_or_else(|| format!("--token `{v}`: give the token's covenant id (64 hex)")),
        None if p.has("--yes") => {
            Err("a token pin is required when the confirmation is skipped: with --yes give --token <covenant id>".into())
        }
        None => Ok(None),
    }
}

/// Refuses an order whose node-checked state trades a token other than `pin`.
fn check_take_token(pin: Option<[u8; 32]>, state: &AnyState) -> Result<(), String> {
    let Some(want) = pin else { return Ok(()) };
    let has = match state.pair_tokens() {
        Some(p) => vec![p.a.cov_id, p.b.cov_id],
        None => vec![state.token_cov_id()],
    };
    if has.contains(&want) {
        return Ok(());
    }
    Err(format!(
        "--token {}: the order (checked on the node) trades {}, not the token you named: refused, nothing signed",
        to_hex(&want),
        has.iter().map(|c| to_hex(c)).collect::<Vec<_>>().join(" / ")
    ))
}

/// How a term reads: a price per whole token, base units, or a DAA score.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Term {
    Price,
    Tokens,
    Daa,
}

/// The terms of an order a replace can change, in the order's own prices.
fn term_values(s: &AnyState) -> Vec<(&'static str, i64, Term)> {
    let mut v = vec![];
    match s {
        AnyState::KobAsk(x) | AnyState::KobAskKron(x) => v.extend([("price", x.price, Term::Price), ("tip", x.tip, Term::Price)]),
        AnyState::KobBid(x) | AnyState::KobBidKron(x) => v.extend([("price", x.price, Term::Price), ("tip", x.tip, Term::Price)]),
        AnyState::KobPair(x) => v.push(("price", x.price, Term::Price)),
        _ => {}
    }
    if let Some(l) = super::place::cond_legs(s) {
        v.extend([
            ("take-profit", l.tp, Term::Price),
            ("stop", l.stop, Term::Price),
            ("stop's worst price", l.stop_worst, Term::Price),
        ]);
        v.push(("tip", l.tip, Term::Price));
    }
    if let Some(a) = s.amount_left() {
        v.push(("amount", a, Term::Tokens));
    }
    v.push(("minimum fill", s.min_fill(), Term::Tokens));
    if let Some((daa, _)) = s.expiry() {
        v.push(("expiry DAA", daa, Term::Daa));
    }
    v
}

/// Every term the replacement changes, old and new, each read at its own order's scale.
fn changed_lines(old: &AnyState, new: &AnyState, a: &TokenMarket, b: Option<&TokenMarket>) -> Vec<String> {
    let ua = a.unit();
    let show = |s: &AnyState, x: i64, t: Term| match t {
        Term::Price => match b {
            Some(bm) => units::price_per_whole(x, &ua, s.scale(), bm.decimals, &bm.name()),
            None => units::price_per_whole(x, &ua, s.scale(), units::KAS_DECIMALS, "KAS"),
        },
        Term::Tokens => units::tokens(x as i128, &ua),
        Term::Daa => x.to_string(),
    };
    let before = term_values(old);
    let mut v = vec![];
    for (k, x, t) in term_values(new) {
        match before.iter().find(|o| o.0 == k) {
            Some(o) if o.1 == x => {}
            Some(o) => v.push(format!("changed: {k} {} -> {}", show(old, o.1, t), show(new, x, t))),
            None => v.push(format!("new: {k} {}", show(new, x, t))),
        }
    }
    v
}

/// What a take buys or sells must be the market's token (finding R8F3c-5): the order's token program and,
/// for KCC-20, the extension commitment it pins are the ones of the token the lists name. Units of
/// another class under the same covenant id are another token, which the token's market does not
/// accept. When no list names the class, it is the order's own, and the plan says so.
fn check_take_market(state: &AnyState, ms: &[TokenMarket]) -> Result<Vec<String>, String> {
    let mut notes = vec![];
    for m in ms {
        let (tpl, ext) = match state.pair_tokens() {
            Some(p) if p.a.cov_id == m.cov => (Some(p.a.tpl_hash), p.a.ext),
            Some(p) if p.b.cov_id == m.cov => (Some(p.b.tpl_hash), p.b.ext),
            Some(_) => return Err(format!("the order does not trade {}: refused, nothing signed", m.name())),
            None => (state.token_tpl_hash(), state.custody_ext(m.cov).or_else(|| state.extension_commitment())),
        };
        if tpl != Some(m.tpl_hash) {
            return Err(format!(
                "the order's token program is not the one of {} ({}): another program under the same covenant id is another token; refused, nothing signed",
                m.name(),
                m.program.name()
            ));
        }
        if m.family != kob_protocol::Family::Kcc20 {
            continue;
        }
        let e = ext.ok_or("the order names no extension commitment for its token: refused, nothing signed")?;
        if m.ext_source == market::ExtSource::Order {
            notes.push(format!(
                "token class: extension commitment {} (the order's own: no list names one for {}, and units of another class under the same id are another token)",
                to_hex(&e),
                m.name()
            ));
        } else if e != m.ext {
            return Err(format!(
                "the order trades units of extension commitment {}, not {}, the class of {}: another class under the same covenant id is another token; refused, nothing signed",
                to_hex(&e),
                to_hex(&m.ext),
                m.name()
            ));
        }
    }
    Ok(notes)
}

/// Runs `kob take`.
pub fn run_take(args: &[String]) -> i32 {
    let flags = ["--amount", "--carrier", "--token", bound::MAX_FLAG, bound::MIN_FLAG];
    let (p, c, signer) = match ctx_checked(args, &flags, &[], TAKE_USAGE, |p| {
        bound::parse_bound(p)?;
        take_token_pin(p).map(|_| ())
    }) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let r = (|| -> Result<(Ready, Units), Fail> {
        let price_bound = bound::parse_bound(&p).map_err(usage)?;
        let pin = take_token_pin(&p).map_err(usage)?;
        let [id] = p.pos.as_slice() else { return Err(usage("give exactly one covenant id")) };
        let cov = cov_arg(id).map_err(usage)?;
        let node = c.need_node()?;
        let indexer = c.need_indexer()?;
        let live = data::live_order(indexer, node, &c.network, &cov)?;
        if live.order.state.maker() == signer.pubkey {
            return Err("this is your own order: a self-trade only pays fees (cancel or amend it instead)".into());
        }
        check_take_token(pin, &live.order.state)?;
        let ms = markets_of(&c, &live)?;
        let m = &ms[0];
        // what is taken is the market's token: its program and its class (finding R8F3c-5)
        let class_notes = check_take_market(&live.named(), &ms)?;
        let amount = parse_token_amount(p.get("--amount").ok_or_else(|| usage("--amount is required"))?, &m.unit(), "--amount")
            .map_err(usage)?;
        let carrier = match p.get("--carrier") {
            Some(v) => parse_kas(v, "--carrier", false).map_err(usage)?,
            None => DEFAULT_ORDER_CARRIER,
        };
        if carrier < super::place::MIN_CARRIER {
            return Err(usage("--carrier must be at least 0.08KAS"));
        }
        let clock = data::clock(node)?.at_least([live.order.utxo.block_daa_score as i64]);
        let lock = (clock.daa - LOCK_MARGIN_DAA).max(0);
        let u = live.order.utxo.clone();
        let custody = || live.custody.clone().ok_or("the order's custody is unknown");
        let (leg, sells) = match &live.order.state {
            AnyState::KobAsk(s) | AnyState::KobAskKron(s) => {
                (Leg::Ask { order: OrderUtxo { utxo: u, state: s.clone() }, custody: custody()?, amount, t: None }, true)
            }
            AnyState::KobBid(s) | AnyState::KobBidKron(s) => {
                (Leg::Bid { order: OrderUtxo { utxo: u, state: s.clone() }, amount, t: None, delivery: None }, false)
            }
            AnyState::KobCondAsk(s) | AnyState::KobCondAskKron(s) if s.tp_price > 0 => (
                Leg::CondAsk {
                    order: OrderUtxo { utxo: u, state: s.clone() },
                    custody: custody()?,
                    amount,
                    leg: 0,
                    evidence: None,
                    t: None,
                    merge: None,
                },
                true,
            ),
            AnyState::KobCondBid(s) | AnyState::KobCondBidKron(s) if s.tp_price > 0 => (
                Leg::CondBid {
                    order: OrderUtxo { utxo: u, state: s.clone() },
                    amount,
                    leg: 0,
                    evidence: None,
                    t: None,
                    merge: None,
                    delivery: None,
                },
                false,
            ),
            AnyState::KobIfdBid(s) | AnyState::KobIfdBidKron(s) if s.entry_stop == 0 => {
                (Leg::IfdBid { order: OrderUtxo { utxo: u, state: s.clone() }, amount, evidence: None, t: None }, false)
            }
            AnyState::KobIfdAsk(s) | AnyState::KobIfdAskKron(s) if s.entry_stop == 0 => (
                Leg::IfdAsk { order: OrderUtxo { utxo: u, state: s.clone() }, custody: custody()?, amount, evidence: None, t: None },
                true,
            ),
            other => {
                return Err(format!(
                    "a {} is not taken here (pair orders and stop legs are filled by an Executor)",
                    other.template_id().name()
                )
                .into())
            }
        };
        // The price of this fill at the lock time it is signed with, against the taker's bound.
        let scale = live.order.state.scale();
        let terms = bound::terms(&live.order.state, lock, live.order.utxo.block_daa_score as i64)
            .filter(|t| t.taker_buys == sells)
            .ok_or("the order's price at the lock time does not compute: the covenant would refuse the fill")?;
        let refusal = bound::check(price_bound, &terms, scale, &m.unit()).map_err(usage)?;
        // A fill that cannot be built at a refused price fails with the refusal as its reason.
        let built = (|| -> Result<BuiltTx, Fail> {
            let funding = data::funding(node, &c.network, &signer.pubkey)?;
            let taker_tokens = if sells {
                vec![]
            } else {
                let mine = data::token_utxos(indexer, node, &c.network, m, &signer.pubkey)?;
                let usable = usable_token_utxos(m, &signer.pubkey, &mine);
                select_tokens(&usable, amount, m.slots.0.min(MAX_TOKEN_INPUTS), &m.name()).map_err(|e| e.message)?
            };
            let fee = c.fee_options();
            let make = |f: Vec<KeyUtxo>| Batch {
                lock_time: lock as u64,
                legs: vec![leg.clone()],
                updates: vec![],
                taker_tokens: taker_tokens.clone(),
                taker: Some(signer.pubkey),
                taker_token_carrier: carrier,
                keep_surplus: vec![],
                keep_carrier: None,
                receivers: vec![],
                payments: vec![],
                funding: f,
                change: Some(signer.pubkey),
                records: vec![],
                fee: fee.clone(),
            };
            // The fewest coins of the key, largest first, that pay the fee and the carriers, as the
            // rule of the x402 swap has it.
            let mut coins = funding.clone();
            coins.sort_by(|a, b| b.utxo.amount.cmp(&a.utxo.amount));
            let mut built = None;
            let mut last = String::new();
            for n in 0..=coins.len().min(super::plan::MAX_FUNDING_INPUTS) {
                match build(&Action::Batch(make(coins[..n].to_vec()))) {
                    Ok(b) => {
                        built = Some(b);
                        break;
                    }
                    Err(e @ kob_protocol::Error::InsufficientFunds { .. }) => last = e.to_string(),
                    Err(e) if n == 0 && !coins.is_empty() => last = e.to_string(),
                    Err(e) => return Err(format!("the protocol refused the fill: {e}").into()),
                }
            }
            Ok(built.ok_or_else(|| format!("cannot fund the fill: {last}"))?)
        })()
        .map_err(|e| match &refusal {
            Some(i) => Fail::from(i.message.clone()),
            None => e,
        })?;
        let unit = m.unit();
        let kas = terms.kas(amount, scale);
        let mut lines = order_lines(&live, &ms);
        lines.extend(class_notes);
        lines.push(format!(
            "you {} {} at the order's price at DAA {lock} (the lock time)",
            if sells { "buy" } else { "sell" },
            units::tokens(amount as i128, &unit)
        ));
        lines.push(format!(
            "order price now: {} (tip {}, yours as the executor)",
            units::price_per_whole(terms.price, &unit, scale, units::KAS_DECIMALS, "KAS"),
            units::price_per_whole(terms.tip, &unit, scale, units::KAS_DECIMALS, "KAS")
        ));
        lines.push(format!(
            "you {} {}: {} {} the maker",
            if sells { "pay" } else { "receive" },
            bound::rate_text(&terms, scale, &unit),
            kas.map(|k| units::kas(k as i128)).unwrap_or_else(|| "?".into()),
            if sells { "to" } else { "from" }
        ));
        lines.push(match price_bound {
            Some(b) => format!(
                "your bound: {} {} ({})",
                if sells { "at most" } else { "at least" },
                bound::bound_text(b, &unit),
                if refusal.is_some() { "NOT met: refused" } else { "met" }
            ),
            None => "your bound: none (--max-price / --min-price; required with --yes)".into(),
        });
        let mut issues: Vec<Issue> = ms.iter().filter_map(|m| m.listing_issue(true)).collect();
        issues.extend(refusal);
        let bound_json = price_bound.map(
            |b| json!({"kind": if matches!(b, bound::Bound::Max(_)) { "max" } else { "min" }, "per_token": b.per_token().to_string()}),
        );
        Ok((
            Ready {
                title: format!("take {} {}", to_hex(&cov), if sells { "(buy from a sell order)" } else { "(sell into a buy order)" }),
                lines,
                issues,
                file: format!("{}.take.json", to_hex(&cov)),
                json: json!({
                    "order": to_hex(&cov),
                    "amount": amount.to_string(),
                    "lockTime": lock,
                    "price": terms.price.to_string(),
                    "tip": terms.tip.to_string(),
                    "kas": kas.map(|k| k.to_string()),
                    "bound": bound_json,
                }),
                built,
            },
            units_of(&ms),
        ))
    })();
    finish_or(&c, &signer, r, "this fill")
}

/// The refund tip of an order of any kind.
pub fn refund_tip(s: &AnyState) -> i64 {
    match s {
        AnyState::KobAsk(x) | AnyState::KobAskKron(x) => x.refund_tip,
        AnyState::KobBid(x) | AnyState::KobBidKron(x) => x.refund_tip,
        AnyState::KobCondAsk(x) | AnyState::KobCondAskKron(x) => x.refund_tip,
        AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x) => x.refund_tip,
        AnyState::KobIfdBid(x) | AnyState::KobIfdBidKron(x) => x.refund_tip,
        AnyState::KobIfdAsk(x) | AnyState::KobIfdAskKron(x) => x.refund_tip,
        AnyState::KobPair(x) => x.refund_tip,
        AnyState::KobCondPair(x) => x.refund_tip,
        AnyState::KobIfdPair(x) => x.refund_tip,
        AnyState::KobCurveAsk(_) => 0,
    }
}

// ---------------------------------------------------------------------------- send

/// The help text of `kob send`.
pub const SEND_USAGE: &str = "\
kob send: send KAS or a token

USAGE
  kob send KAS <TO> <AMOUNT> [options]          AMOUNT e.g. 2.5KAS; TO an address of the network or a 64-hex x-only key
  kob send <TOKEN> <TO> <AMOUNT> [--carrier KAS] [options]
                                                TOKEN a ticker or covenant id; AMOUNT e.g. 12.5TUSD or 1250base; TO a P2PK
                                                address or a 64-hex x-only key; the recipient's token output carries
                                                --carrier (default 1KAS, at least 0.08KAS and the program's floor)

  A token transfer stays within its program's slots (the 3/3 programs KOB issues: at most 3 token inputs and 3 token
  outputs: the recipient and your change), taking the fewest of your token UTXOs; KAS for the carrier and the fee
  come from your KAS UTXOs, largest first.

  --decimals N  confirms the token's decimals when only the indexer names them (no registry entry, no KCC-23
                declaration): a whole-token AMOUNT is refused without it; an AMOUNT in base units needs none

  --indexer is optional for a token: without one, the token is named by the registry or by this machine's record of
  tokens it issued (`kob token create`) and of your recent token outputs (kept a day, each confirmed on the node, in
  %LOCALAPPDATA%\\kob or ~/.local/state/kob). A token or holding that record does not cover needs --indexer.
";

/// What a refusal of `kob send` adds when no `--indexer` was given.
const NO_INDEXER_NOTE: &str = "no --indexer given, so only the registry and this machine's record of the tokens it issued or moved in the last day were consulted: pass --indexer or set $KOB_INDEXER_URL";

/// A recipient: its script and, for a P2PK one, its x-only key.
pub fn recipient(to: &str, network: &str) -> Result<(kaspa_consensus_core::tx::ScriptPublicKey, Option<[u8; 32]>), String> {
    if let Some(k) = kob_protocol::registry::parse_hex32(to) {
        kob_protocol::tx::check_key(&k, "recipient").map_err(|e| e.to_string())?;
        return Ok((p2pk_spk(&k), Some(k)));
    }
    let a = kaspa_addresses::Address::try_from(to).map_err(|e| format!("`{to}` is not an address or a 64-hex key: {e}"))?;
    if a.prefix != crate::common::prefix_for_network(network)? {
        return Err(format!("`{to}` is an address of another network than {network}"));
    }
    let spk = kaspa_txscript::pay_to_address_script(&a);
    let key = match a.version {
        kaspa_addresses::Version::PubKey => <[u8; 32]>::try_from(a.payload.as_slice()).ok(),
        _ => None,
    };
    Ok((spk, key))
}

/// Runs `kob send`.
pub fn run_send(args: &[String]) -> i32 {
    let (p, c, signer) = match ctx(args, &["--carrier", "--decimals"], &[], SEND_USAGE) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let r = (|| -> Result<(Ready, Units), Fail> {
        let [what, to, amount] = p.pos.as_slice() else { return Err(usage("usage: kob send <TOKEN|KAS> <TO> <AMOUNT>")) };
        let node = c.need_node()?;
        let (spk, key) = recipient(to, &c.network)?;
        let funding = data::funding(node, &c.network, &signer.pubkey)?;
        let mut coins = funding.clone();
        coins.sort_by(|a, b| b.utxo.amount.cmp(&a.utxo.amount));
        let fee = c.fee_options();
        if what.eq_ignore_ascii_case("kas") {
            if p.get("--carrier").is_some() {
                return Err("--carrier applies to a token send".into());
            }
            let sompi = parse_kas(amount, "the amount", false).map_err(usage)?;
            let mut built = None;
            let mut last = String::new();
            for n in 1..=coins.len().min(super::plan::MAX_FUNDING_INPUTS) {
                match kas_payment(&coins[..n], sompi, &spk, &signer.pubkey, &fee) {
                    Ok(b) => {
                        built = Some(b);
                        break;
                    }
                    Err(e) => last = e,
                }
            }
            let built = built.ok_or_else(|| format!("not enough KAS: {last}"))?;
            return Ok((
                Ready {
                    title: format!("send {} to {to}", units::kas(sompi as i128)),
                    lines: vec![format!("recipient: {to}"), format!("amount: {}", units::kas(sompi as i128))],
                    issues: vec![],
                    file: format!("send-{}.json", to_hex(&built.tx.id)),
                    json: json!({"to": to, "amount": sompi.to_string()}),
                    built,
                },
                Units::new(),
            ));
        }
        // The indexer is optional here. Without one, the registry, the record of this machine of
        // the tokens it issued, and the record of the own recent token outputs of the key name the
        // token, its program and its holdings. See `crate::recent`. Each is confirmed on the node.
        let indexer = c.indexer.as_deref();
        let without_indexer = |e: String| match indexer {
            Some(_) => e,
            None => format!("{e} ({})", NO_INDEXER_NOTE),
        };
        let (reg, idx) = data::token_lists(c.registry.as_deref(), &c.network, indexer)?;
        let order_scale = |cov: &[u8; 32]| match indexer {
            Some(u) => data::order_scale(u, cov),
            None => Ok(None),
        };
        let remembered = |cov: &[u8; 32]| crate::recent::first_order_decimals(&c.network, cov);
        let declaration = |cov: &[u8; 32]| match indexer {
            Some(u) => data::declaration(u, cov),
            None => Ok(crate::recent::issued(&c.network, cov).map(|f| market::Declared {
                decimals: Some(f.decimals),
                symbol: Some(f.symbol),
                name: Some(f.name),
            })),
        };
        let held_program = |cov: &[u8; 32]| data::held_program_from(indexer, node, &c.network, cov, &signer.pubkey);
        let entered = p
            .get("--decimals")
            .map(|v| v.parse::<u32>().map_err(|_| usage(format!("--decimals must be a whole number from 0 to 9, got `{v}`"))))
            .transpose()?;
        let open = market::OpenToken {
            entered,
            remembered: Some(&remembered),
            declaration: Some(&declaration),
            held_program: Some(&held_program),
            ..market::OpenToken::new(&c.network, &order_scale)
        };
        let mut m = market::resolve_with(what, &reg, &idx, Some(&open)).map_err(&without_indexer)?;
        // Decimals that only the indexer names read a whole-token amount 10^k off (as finding
        // B2-M5 for `kob place`): they need `--decimals N`, which `resolve_with` checked against
        // them. An amount in base units reads without them.
        let indexer_only = m.listing == market::Listing::Unlisted
            && matches!(m.decimals_from, market::DecimalsFrom::Lists | market::DecimalsFrom::Market);
        if indexer_only && entered.is_none() && !units::is_base_units(amount) {
            return Err(Fail::from(format!(
                "{}: its decimals ({}) come from the indexer alone (no registry entry, no KCC-23 declaration), and the amount \
                 reads with them: check them, then give `--decimals {}` to confirm them, or give the amount in base units \
                 (e.g. 1250base); nothing signed",
                m.name(),
                m.decimals,
                m.decimals
            )));
        }
        let key = key.ok_or("a token goes to a P2PK address or an x-only key (the token state names its owner key)")?;
        let base = parse_token_amount(amount, &m.unit(), "the amount").map_err(usage)?;
        let carrier = match p.get("--carrier") {
            Some(v) => parse_kas(v, "--carrier", false).map_err(usage)?,
            None => DEFAULT_ORDER_CARRIER,
        };
        let floor = super::plan::token_carrier_floor(&m).max(super::place::MIN_CARRIER as i64) as u64;
        if carrier < floor {
            return Err(usage(format!("--carrier must be at least {} for a token output of {}", units::kas(floor as i128), m.name())));
        }
        let mine = data::token_utxos_from(indexer, node, &c.network, &m, &signer.pubkey)?;
        // A commitment that no source names is the one that the own holdings of the wallet for the
        // token have, checked on the node. It is never assumed.
        let found =
            m.take_ext_from_holdings(&mine.iter().map(|u| u.state.extension()).collect::<Vec<_>>()).map_err(&without_indexer)?;
        let usable = usable_token_utxos(&m, &signer.pubkey, &mine);
        let tokens =
            select_tokens(&usable, base, m.slots.0.min(MAX_TOKEN_INPUTS), &m.name()).map_err(|e| without_indexer(e.message))?;
        let change: i64 = tokens.iter().map(|t| t.state.amount()).sum::<i64>() - base;
        let outputs = 1 + usize::from(change > 0);
        if outputs > m.slots.1 {
            return Err(format!("{} allows {} token outputs per transfer", m.program.name(), m.slots.1).into());
        }
        let make = |f: Vec<KeyUtxo>| SendTokens {
            token: TokenRef { covenant_id: m.cov, program: m.program },
            tokens: tokens.clone(),
            recipients: vec![TokenRecipient { pubkey: key, amount: base, carrier }],
            token_change: None,
            token_change_carrier: carrier,
            funding: f,
            change: Some(signer.pubkey),
            records: vec![],
            fee: fee.clone(),
        };
        let mut built = None;
        let mut last = String::new();
        for n in 0..=coins.len().min(super::plan::MAX_FUNDING_INPUTS) {
            match build(&Action::SendTokens(make(coins[..n].to_vec()))) {
                Ok(b) => {
                    built = Some(b);
                    break;
                }
                Err(e @ kob_protocol::Error::InsufficientFunds { .. }) => last = e.to_string(),
                Err(e) if n == 0 && !coins.is_empty() => last = e.to_string(),
                Err(e) => return Err(format!("the protocol refused the transfer: {e}").into()),
            }
        }
        let built = built.ok_or_else(|| format!("cannot fund the transfer: {last}"))?;
        let mut units = Units::new();
        units.insert(m.cov, m.unit());
        Ok((
            Ready {
                title: format!("send {} to {to}", units::tokens(base as i128, &m.unit())),
                lines: vec![
                    format!("token: {} ({})", m.name(), m.program.name()),
                    format!("recipient: {to}"),
                    format!("amount: {}", units::tokens(base as i128, &m.unit())),
                    format!("recipient's token output carries {}", units::kas(carrier as i128)),
                ],
                issues: m.listing_issue(false).into_iter().chain(found).collect(),
                file: format!("send-{}.json", to_hex(&built.tx.id)),
                json: json!({"to": to, "token": to_hex(&m.cov), "amount": base.to_string(), "carrier": carrier.to_string()}),
                built,
            },
            units,
        ))
    })();
    finish_or(&c, &signer, r, "this transfer")
}
