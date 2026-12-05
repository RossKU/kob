//! `kob place <kind>`: a new order, planned like the order ticket of the web wallet.
//!
//! The planners are `plan.rs` and `plan_pair.rs`.

use kob_protocol::json::to_hex;
use kob_protocol::state::AnyState;
use serde_json::json;

use super::data;
use super::flow::{finish_with, Ready};
use super::market::{self, TokenMarket};
use super::opts::{parse, Common, Parsed, COMMON_HELP};
use super::plan::{
    plan_order, Activation, CloseIntent, CondIntent, CondKind, Crossing, DutchIntent, Env, IfdIntent, IfdMore, ImmediateIntent,
    Intent, Issue, Lifetime, LimitIntent, MarketIntent, PairPart, Plan, ScheduleIntent, Severity, Side, StopKnobs, StreamingIntent,
    Trail,
};
use super::show::Units;
use super::units::{
    self, parse_bps, parse_duration_daa, parse_kas, parse_kas_price, parse_pair_price, parse_token_amount, parse_when, When,
};

/// The help text of `kob place`.
pub const USAGE: &str = "\
kob place: place a new order (the web wallet's planner: same defaults, same checks, same transaction)

USAGE
  kob place <KIND> --token TOKEN [--quote TOKEN_B] --side buy|sell --amount AMOUNT [options]

KINDS
  limit          --price P [--gtd WHEN | --day] [--active-from WHEN] [--crossing auction|limit|reject] [--max-fills N]
  ioc | fok      --price P [--life DURATION] [--active-from WHEN]
  market         [--slippage BPS] [--all-or-nothing] [--floor-price P]
                                                              an IOC auction from the best price to the bound
  streaming      --displayed-price P --tolerance BPS [--all-or-nothing]
                                                              an IOC auction from the price you saw, within your tolerance
  close          [--amount AMOUNT] [--slippage BPS] [--all-or-nothing] [--floor-price P]
                                                              a market sell of the held tokens (no --amount: all of them)
  twap | dca     --price P --slice AMOUNT --interval DURATION [--price-end P [--slice-auction DURATION]]
                 [--gtd WHEN | --day] [--active-from WHEN] [dca: --max-fills N]
                                                              twap sells, dca buys (--side may be left out)
  dutch          --price P --price-end P --duration DURATION [--step DURATION] [--gtd WHEN | --day] [--active-from WHEN]
                                                              sell: a decaying price; buy: a rising bid
  stop-market    --stop P [--slippage BPS]
  stop-limit     --stop P --limit P
  trailing-stop  --stop P --trail-step P --trail-gap P [--trail-wait DURATION] [--trail-updates N] [--take-profit P]
                 [--slippage BPS]
  take-profit    --take-profit P
  oco            --take-profit P --stop P [--limit P]
                 every stop: [--min-touch AMOUNT] [--band DURATION] [--keeper-tip KAS] [--min-rest DURATION]
  ifd            --price P (the entry) and --take-profit P or --stop P (the exit); --side is the entry's side:
                 buy = buy first and sell the exit later, sell = sell first and buy back; [--prefund P] (sell first)
  ifo            as ifd with both --take-profit and --stop
  repeat-ifd     as ifd with --take-profit only: the entry re-arms after every take-profit [--repeat-count K] (none:
  repeat-ifo     unlimited within the 90-day bound); repeat-ifo adds the --stop that ends the repeat
                 if-done options: [--entry-stop P] (a stop entry), [--limit P] (the exit stop-limit), [--exit-tip T],
                 [--exit-min-fill AMOUNT] [--exit-min-touch AMOUNT] [--exit-slippage BPS], a trailing exit stop with
                 --trail-step P --trail-gap P [--trail-wait DURATION] [--trail-updates N]
  curve          [--levels N] [--total KAS] [--multiple M] [--shape chromatic --octaves N]: one sell whose price steps up level by level
                 (`kob place curve --help`)
  pair-limit     limit with --quote TOKEN_B (every kind takes --quote: the order trades TOKEN for TOKEN_B, a KobPair /
                 KobCondPair / KobIfdPair; prices are TOKEN_B per whole TOKEN, the tips stay KAS)

AMOUNTS (always with a unit; never rounded)
  AMOUNT         12.5TUSD or 12.5tok (whole tokens, up to the token's decimals), 1250000000base (base units)
  P              KAS per whole token: 0.25KAS or 25000000sompi; a pair: B per whole A, e.g. 2500TUSD or 2500tok
  --tip T        priority tip, KAS per whole token (default 0): a sell receives price - tip, a buy pays price + tip.
                 A pair order (--quote) with no --tip carries the pair's keeper tip over the order's amount (the one the web
                 ticket fills in): crossing pair orders net only when their tips pay the netting. A typed --tip 0 stays 0
  --exit-tip T   the if-done exit's tip (a pair if-done: the same default as --tip when not typed)
  --min-fill A   smallest fill (default: worth 10 KAS at the limit; IOC / FOK / market 1 base unit; if-done ceil(amount/4))
  --min-touch A  stop trigger threshold (default: max(min fill, 25% of the amount))
  --delivery D   how a buy hands over what it buys: each (the default: a new UTXO per fill; always for IOC / FOK /
                 market, KRON and repeating exits), collected (the order keeps the tokens until it ends or you run
                 kob claim; one delivery carrier in all) or one-utxo (a filler may top up your receive
                 UTXO and keeps --topup-tip KAS, default 1.25 x its extra fee, below 0.08KAS; the threshold is kept
                 per token and --reset-threshold renews it; not on pair orders). For buys, pair orders and a
                 sell-first if-done's exit
  --carrier KAS  KAS on every covenant UTXO of the order (default 1KAS; at least 0.08KAS and the token program's floor)
  --decimals N   the first order of a token without a registry entry and without orders: its decimals (0..=9; the scale
                 is 10^N). The chain records no decimals: give the ones the issuer chose. Once the token had an order,
                 the scale its first order set decides, also after every order of it ended (a --decimals that disagrees
                 is refused). This machine keeps them for the next command until the indexer lists the order.
                 Also needed, with the same value, when only the indexer names the decimals and no order of the token
                 is confirmed on the node
  --quote-decimals N  the same for the quote token B of a pair order (--quote): needed, with the indexer's value, when
                 only the indexer names B's decimals, since the pair price and every B amount read with them
  WHEN           2026-10-20T00:00Z (UTC) or daa:N;   DURATION 30s, 5m or 300daa;   BPS 3% or 300bps

SAFETY
  --ack-no-guards       place even when the indexer could not answer for the self-trade / book checks
  --ack-market-start    accept a market / close auction start that nothing independent checks: every market / close
                        sell needs it, or --floor-price, and so do a buy worth 100 KAS or more and a start far from the
                        last fill (the node confirms the listed orders, not that the indexer hides none)
  --floor-price P       a market / close sell never fills below P (the bound is max(slippage bound, P))
  GTC orders end after 90 days idle (renew with `kob replace <id> --renew`; `kob replace <id> --gtd WHEN` sets a new expiry).

";

const VALUE_FLAGS: &[&str] = &[
    "--token",
    "--quote",
    "--side",
    "--amount",
    "--price",
    "--tip",
    "--min-fill",
    "--gtd",
    "--active-from",
    "--crossing",
    "--max-fills",
    "--life",
    "--slippage",
    "--stop",
    "--limit",
    "--take-profit",
    "--min-touch",
    "--exit-tip",
    "--prefund",
    "--carrier",
    "--displayed-price",
    "--tolerance",
    "--slice",
    "--interval",
    "--price-end",
    "--slice-auction",
    "--duration",
    "--step",
    "--trail-step",
    "--trail-gap",
    "--trail-wait",
    "--trail-updates",
    "--band",
    "--keeper-tip",
    "--min-rest",
    "--entry-stop",
    "--exit-min-fill",
    "--exit-min-touch",
    "--exit-slippage",
    "--repeat-count",
    "--decimals",
    "--quote-decimals",
    "--floor-price",
    "--delivery",
    "--topup-tip",
];
const BOOL_FLAGS: &[&str] = &["--day", "--all-or-nothing", "--ack-no-guards", "--ack-market-start", "--reset-threshold"];

/// The options that every kind takes.
///
/// `--decimals` is for the first order of a token without a registry entry and without orders.
const ANY_KIND: &[&str] = &[
    "--token",
    "--quote",
    "--side",
    "--amount",
    "--tip",
    "--carrier",
    "--ack-no-guards",
    "--ack-market-start",
    "--decimals",
    "--quote-decimals",
];
const LIFE: &[&str] = &["--gtd", "--day", "--active-from"];
const STOP_KNOBS: &[&str] = &["--min-touch", "--band", "--keeper-tip", "--min-rest"];
const TRAIL: &[&str] = &["--trail-step", "--trail-gap", "--trail-wait", "--trail-updates"];
/// What a buy that rests chooses: how it delivers what it buys.
const DELIVERY: &[&str] = &["--delivery", "--topup-tip", "--reset-threshold"];

/// The kind-specific options that a kind takes, besides [`ANY_KIND`].
fn kind_flags(kind: &str) -> Option<Vec<&'static str>> {
    let v = |xs: &[&[&'static str]]| Some(xs.concat());
    match kind {
        "limit" | "pair-limit" => v(&[&["--price", "--min-fill", "--crossing", "--max-fills"], LIFE, DELIVERY]),
        "ioc" | "fok" => v(&[&["--price", "--min-fill", "--life", "--active-from"]]),
        "market" => v(&[&["--min-fill", "--slippage", "--all-or-nothing", "--floor-price"]]),
        "streaming" => v(&[&["--min-fill", "--displayed-price", "--tolerance", "--all-or-nothing"]]),
        "close" => v(&[&["--slippage", "--all-or-nothing", "--floor-price"]]),
        "twap" => v(&[&["--price", "--min-fill", "--slice", "--interval", "--price-end", "--slice-auction"], LIFE]),
        "dca" => {
            v(&[&["--price", "--min-fill", "--slice", "--interval", "--price-end", "--slice-auction", "--max-fills"], LIFE, DELIVERY])
        }
        "dutch" => v(&[&["--price", "--min-fill", "--price-end", "--duration", "--step", "--max-fills"], LIFE, DELIVERY]),
        "stop-market" => v(&[&["--stop", "--min-fill", "--slippage", "--max-fills"], STOP_KNOBS, LIFE, DELIVERY]),
        "stop-limit" => v(&[&["--stop", "--limit", "--min-fill", "--max-fills"], STOP_KNOBS, LIFE, DELIVERY]),
        "trailing-stop" => {
            v(&[&["--stop", "--take-profit", "--min-fill", "--slippage", "--max-fills"], TRAIL, STOP_KNOBS, LIFE, DELIVERY])
        }
        "take-profit" => v(&[&["--take-profit", "--min-fill", "--max-fills"], LIFE, DELIVERY]),
        "oco" => v(&[&["--take-profit", "--stop", "--limit", "--min-fill", "--slippage", "--max-fills"], STOP_KNOBS, LIFE, DELIVERY]),
        "ifd" | "ifo" | "repeat-ifd" | "repeat-ifo" => v(&[
            &[
                "--price",
                "--min-fill",
                "--take-profit",
                "--stop",
                "--limit",
                "--exit-tip",
                "--prefund",
                "--entry-stop",
                "--exit-min-fill",
                "--exit-min-touch",
                "--exit-slippage",
            ],
            TRAIL,
            LIFE,
            DELIVERY,
            if kind.starts_with("repeat-") { &["--repeat-count"] } else { &[] },
        ]),
        _ => None,
    }
}

/// The least carrier that `--carrier` accepts, 0.08 KAS.
///
/// A token or order output carries a covenant id, and below this value its KIP-9 storage mass
/// alone exceeds the block limit. See `tx::COVENANT_OUTPUT_MIN` in `kob-protocol`.
pub const MIN_CARRIER: u64 = 8_000_000;

/// The side of `kind`: `--side`, or the side that the kind implies.
///
/// Close and twap sell, and dca buys.
pub fn side_for(kind: &str, p: &Parsed) -> Result<Side, String> {
    let fixed = match kind {
        "close" | "twap" | "curve" => Some(Side::Sell),
        "dca" => Some(Side::Buy),
        _ => None,
    };
    let given = match p.get("--side") {
        Some("buy") => Some(Side::Buy),
        Some("sell") => Some(Side::Sell),
        Some(o) => return Err(format!("--side must be buy or sell, got `{o}`")),
        None => None,
    };
    match (fixed, given) {
        (Some(f), Some(g)) if f != g => Err(format!("{kind} is a {} order (--side {} does not apply)", f.name(), g.name())),
        (Some(f), _) => Ok(f),
        (None, Some(g)) => Ok(g),
        (None, None) => Err("--side buy|sell is required".into()),
    }
}

fn when_of(p: &Parsed, k: &str) -> Result<Option<When>, String> {
    p.get(k).map(|v| parse_when(v, k)).transpose()
}

fn lifetime_of(p: &Parsed) -> Result<Lifetime, String> {
    match (when_of(p, "--gtd")?, p.has("--day")) {
        (Some(_), true) => Err("--gtd and --day exclude each other".into()),
        (Some(When::Unix(u)), _) => Ok(Lifetime::GtdUnix(u as i64)),
        (Some(When::Daa(d)), _) => Ok(Lifetime::GtdDaa(d as i64)),
        (None, true) => Ok(Lifetime::Day),
        (None, false) => Ok(Lifetime::Gtc),
    }
}

fn activation_of(p: &Parsed) -> Result<Option<Activation>, String> {
    Ok(when_of(p, "--active-from")?.map(|w| match w {
        When::Unix(u) => Activation::Unix(u as i64),
        When::Daa(d) => Activation::Daa(d as i64),
    }))
}

/// Checks that the kind is known, takes every option given, and has a side.
pub fn check_flags(kind: &str, p: &Parsed) -> Result<Side, String> {
    let Some(allowed) = kind_flags(kind) else { return Err(format!("unknown order kind `{kind}` (see `kob place --help`)")) };
    for k in VALUE_FLAGS.iter().chain(BOOL_FLAGS) {
        if (p.vals.contains_key(*k) || p.has(k)) && !ANY_KIND.contains(k) && !allowed.contains(k) {
            return Err(format!("{k} does not apply to {kind}"));
        }
    }
    if kind == "pair-limit" && p.get("--quote").is_none() {
        return Err("pair-limit needs --quote TOKEN_B".into());
    }
    let side = side_for(kind, p)?;
    delivery_request(kind, side, p).map(|_| side)
}

/// The `--delivery` options of a command line.
///
/// A buy of the KAS book, a pair order and the buy-back exit of a sell-first if-done entry deliver
/// tokens. A sell, a buy-first entry (its entry bid delivers each fill) and a pair if-done entry do not
/// offer the choice. The receive threshold is added from this machine's record by [`run`].
pub fn delivery_request(kind: &str, side: Side, p: &Parsed) -> Result<super::delivery::Request, String> {
    use super::delivery::{Choice, Request};
    let choice = p.get("--delivery").map(Choice::parse).transpose()?;
    let tip = p.get("--topup-tip").map(|v| parse_kas(v, "--topup-tip", true).map(|x| x as i64)).transpose()?;
    let reset = p.has("--reset-threshold");
    if choice.is_none() && tip.is_none() && !reset {
        return Ok(Request::default());
    }
    let pair = p.get("--quote").is_some();
    let if_done = matches!(kind, "ifd" | "ifo" | "repeat-ifd" | "repeat-ifo");
    let why = match (pair, if_done, side) {
        (true, true, _) => Some("a pair if-done order delivers each fill"),
        (false, true, Side::Buy) => Some("a buy-first entry delivers each fill (its exit sells)"),
        (false, false, Side::Sell) => Some("a sell on the KAS book delivers KAS"),
        _ => None,
    };
    if let Some(w) = why {
        return Err(format!("--delivery, --topup-tip and --reset-threshold do not apply: {w}"));
    }
    if (tip.is_some() || reset) && choice != Some(Choice::OneUtxo) {
        return Err("--topup-tip and --reset-threshold go with --delivery one-utxo".into());
    }
    Ok(Request { choice, tip, threshold: None, reset })
}

/// The intent of `kind` from the arguments. `quote` is the B token of a pair.
pub fn intent_of(kind: &str, p: &Parsed, m: &TokenMarket, quote: Option<&TokenMarket>) -> Result<Intent, String> {
    let side = check_flags(kind, p)?;
    if kind == "pair-limit" && quote.is_none() {
        return Err("pair-limit needs --quote TOKEN_B".into());
    }
    let unit = m.unit();
    let amount_of = |k: &str| p.get(k).map(|v| parse_token_amount(v, &unit, k)).transpose();
    let amount = match amount_of("--amount")? {
        Some(a) => a,
        None if kind == "close" => 0,
        None => return Err("--amount is required".into()),
    };
    let price_of = |k: &str| -> Result<Option<i64>, String> {
        match (p.get(k), quote) {
            (None, _) => Ok(None),
            (Some(v), Some(b)) => parse_pair_price(v, &unit, m.scale, &b.unit(), k).map(Some),
            (Some(v), None) => parse_kas_price(v, &unit, m.scale, k, false).map(Some),
        }
    };
    let delta_of = |k: &str| -> Result<Option<i64>, String> {
        match (p.get(k), quote) {
            (None, _) => Ok(None),
            (Some(v), Some(b)) => units::parse_pair_delta(v, &unit, m.scale, &b.unit(), k).map(Some),
            (Some(v), None) => parse_kas_price(v, &unit, m.scale, k, true).map(Some),
        }
    };
    let need = |k: &str| -> Result<i64, String> { price_of(k)?.ok_or_else(|| format!("{kind} needs {k}")) };
    let tip_of = |k: &str| -> Result<i64, String> {
        p.get(k).map(|v| parse_kas_price(v, &unit, m.scale, k, true)).transpose().map(Option::unwrap_or_default)
    };
    let int_of = |k: &str| -> Result<Option<i64>, String> {
        p.get(k).map(|v| v.parse::<i64>().map_err(|_| format!("{k} must be an integer, got `{v}`"))).transpose()
    };
    let dur_of = |k: &str| p.get(k).map(|v| parse_duration_daa(v, k)).transpose();
    let bps_of = |k: &str| p.get(k).map(|v| parse_bps(v, k)).transpose();
    let tip = tip_of("--tip")?;
    let min_fill = amount_of("--min-fill")?;
    let max_fills = int_of("--max-fills")?;
    let crossing = match p.get("--crossing") {
        None | Some("auction") => Crossing::Auction,
        Some("limit") => Crossing::Limit,
        Some("reject") => Crossing::Reject,
        Some(o) => return Err(format!("--crossing must be auction, limit or reject, got `{o}`")),
    };
    let slip = bps_of("--slippage")?;
    let knobs = StopKnobs {
        band_daa: dur_of("--band")?,
        keeper_tip: p.get("--keeper-tip").map(|v| parse_kas(v, "--keeper-tip", true).map(|x| x as i64)).transpose()?,
        min_rest: dur_of("--min-rest")?,
    };
    let trail = match (delta_of("--trail-step")?, delta_of("--trail-gap")?) {
        (None, None) => {
            if p.get("--trail-wait").is_some() || p.get("--trail-updates").is_some() {
                return Err("--trail-wait / --trail-updates need --trail-step and --trail-gap".into());
            }
            None
        }
        (Some(step), Some(gap)) => Some(Trail { step, gap, wait: dur_of("--trail-wait")?, updates: int_of("--trail-updates")? }),
        _ => return Err("a trailing stop needs both --trail-step and --trail-gap".into()),
    };
    Ok(match kind {
        "limit" | "pair-limit" => Intent::Limit(LimitIntent {
            side,
            amount,
            price: need("--price")?,
            tip,
            min_fill,
            lifetime: lifetime_of(p)?,
            active_from: activation_of(p)?,
            crossing,
            max_fills,
        }),
        "ioc" | "fok" => Intent::Immediate(ImmediateIntent {
            fok: kind == "fok",
            side,
            amount,
            price: need("--price")?,
            tip,
            min_fill,
            life_daa: dur_of("--life")?,
            active_from: activation_of(p)?,
        }),
        "market" => Intent::Market(MarketIntent {
            side,
            amount,
            tip,
            min_fill,
            slippage_bps: slip,
            all_or_nothing: p.has("--all-or-nothing"),
            floor: price_of("--floor-price")?,
        }),
        "streaming" => Intent::Streaming(StreamingIntent {
            side,
            amount,
            tip,
            min_fill,
            displayed_price: need("--displayed-price")?,
            tolerance_bps: bps_of("--tolerance")?
                .ok_or("streaming needs --tolerance BPS (what you accept beyond the displayed price)")?,
            all_or_nothing: p.has("--all-or-nothing"),
        }),
        "close" => Intent::Close(CloseIntent {
            amount: (amount > 0).then_some(amount),
            tip,
            slippage_bps: slip,
            all_or_nothing: p.has("--all-or-nothing"),
            floor: price_of("--floor-price")?,
        }),
        "twap" | "dca" => Intent::Schedule(ScheduleIntent {
            dca: kind == "dca",
            amount,
            tip,
            min_fill,
            slice: amount_of("--slice")?.ok_or_else(|| format!("{kind} needs --slice AMOUNT"))?,
            interval_daa: dur_of("--interval")?.ok_or_else(|| format!("{kind} needs --interval DURATION"))?,
            price: need("--price")?,
            price_end: price_of("--price-end")?,
            slice_auction_daa: dur_of("--slice-auction")?,
            lifetime: lifetime_of(p)?,
            active_from: activation_of(p)?,
            max_fills,
        }),
        "dutch" => Intent::Dutch(DutchIntent {
            side,
            amount,
            tip,
            min_fill,
            price: need("--price")?,
            price_end: need("--price-end")?,
            duration_daa: dur_of("--duration")?.ok_or("dutch needs --duration DURATION")?,
            step_daa: dur_of("--step")?,
            lifetime: lifetime_of(p)?,
            active_from: activation_of(p)?,
            max_fills,
        }),
        "stop-market" | "stop-limit" | "take-profit" | "oco" | "trailing-stop" => {
            let k = match kind {
                "stop-market" => CondKind::StopMarket,
                "stop-limit" => CondKind::StopLimit,
                "take-profit" => CondKind::TakeProfit,
                "trailing-stop" => CondKind::Trailing,
                _ => CondKind::Oco,
            };
            if k == CondKind::Trailing && trail.is_none() {
                return Err("trailing-stop needs --trail-step P and --trail-gap P".into());
            }
            Intent::Cond(CondIntent {
                kind: k,
                side,
                amount,
                tip,
                min_fill,
                stop: price_of("--stop")?,
                limit: price_of("--limit")?,
                take_profit: price_of("--take-profit")?,
                slip_bps: slip,
                min_touch: amount_of("--min-touch")?,
                lifetime: lifetime_of(p)?,
                active_from: activation_of(p)?,
                max_fills,
                trail,
                knobs,
            })
        }
        _ => {
            // These are ifd, ifo, repeat-ifd and repeat-ifo.
            let (tp, stop) = (price_of("--take-profit")?, price_of("--stop")?);
            match (kind, tp.is_some(), stop.is_some()) {
                ("ifd", true, true) | ("ifd", false, false) => {
                    return Err("ifd needs exactly one exit leg: --take-profit or --stop (both: ifo)".into())
                }
                ("ifo" | "repeat-ifo", a, b) if !(a && b) => return Err(format!("{kind} needs both --take-profit and --stop")),
                ("repeat-ifd", a, b) if !a || b => return Err("repeat-ifd needs --take-profit only (with a stop: repeat-ifo)".into()),
                _ => {}
            }
            if trail.is_some() && stop.is_none() {
                return Err("a trailing exit needs an exit --stop".into());
            }
            if p.get("--prefund").is_some() && side == Side::Buy {
                return Err("--prefund applies to a sell-first entry only".into());
            }
            let prefund = match (p.get("--prefund"), quote) {
                (None, _) => None,
                (Some(v), Some(b)) => Some(parse_pair_price(v, &unit, m.scale, &b.unit(), "--prefund")?),
                (Some(v), None) => Some(parse_kas_price(v, &unit, m.scale, "--prefund", true)?),
            };
            let repeat = if kind.starts_with("repeat-") { Some(int_of("--repeat-count")?) } else { None };
            Intent::Ifd(IfdIntent {
                side,
                amount,
                tip,
                min_fill,
                price: need("--price")?,
                take_profit: tp,
                stop,
                stop_limit: price_of("--limit")?,
                exit_tip: tip_of("--exit-tip")?,
                prefund,
                lifetime: lifetime_of(p)?,
                active_from: activation_of(p)?,
                more: IfdMore {
                    entry_stop: price_of("--entry-stop")?,
                    exit_slip_bps: bps_of("--exit-slippage")?,
                    exit_min_touch: amount_of("--exit-min-touch")?,
                    exit_trail: trail,
                    exit_min_fill: amount_of("--exit-min-fill")?,
                    repeat,
                    ..Default::default()
                },
            })
        }
    })
}

/// A state tip, in sompi per `scale` base units, as KAS per whole token.
///
/// A token of more than 9 decimals has a scale of 10^9 base units, which is less than one whole
/// token.
pub fn tip_per_whole(tip: i64, m: &TokenMarket) -> String {
    units::kas(tip as i128 * 10i128.pow(m.decimals) / m.scale as i128)
}

/// The legs of a conditional state, in the prices of its book: it sells, its take-profit, its stop,
/// the worst price the stop leg fills at (the end of its band), its minimum fill and its tip.
pub(crate) struct CondLegs {
    pub sell: bool,
    pub tp: i64,
    pub stop: i64,
    pub stop_worst: i64,
    pub min_fill: i64,
    pub tip: i64,
}

pub(crate) fn cond_legs(s: &AnyState) -> Option<CondLegs> {
    let (sell, tp, stop, stop_worst, min_fill, tip) = match s {
        AnyState::KobCondAsk(x) | AnyState::KobCondAskKron(x) => (true, x.tp_price, x.stop_price, x.stop_floor(), x.min_fill, x.tip),
        AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x) => {
            (false, x.tp_price, x.stop_price, x.stop_ceiling(), x.min_fill, x.tip)
        }
        AnyState::KobCondPair(x) => (x.is_ask(), x.tp_price, x.stop_price, x.stop_worst(), x.min_fill, x.tip),
        _ => return None,
    };
    Some(CondLegs { sell, tp, stop, stop_worst, min_fill, tip })
}

/// The lines of a conditional state's legs: its take-profit, its stop and the worst price the stop
/// fills at, so that the screen never shows the take-profit alone as the bound (finding R8F3c-3).
pub(crate) fn leg_lines(l: &CondLegs, price: &dyn Fn(i64) -> String) -> Vec<String> {
    let mut v = vec![];
    if l.tp > 0 {
        v.push(format!("take-profit price: {}", price(l.tp)));
    }
    if l.stop > 0 {
        v.push(format!(
            "stop price: {} (once triggered, the stop {} {} at worst)",
            price(l.stop),
            if l.sell { "sells down to" } else { "buys up to" },
            price(l.stop_worst)
        ));
    }
    v
}

/// The plan lines of a placed order.
pub fn plan_lines(plan: &Plan, m: &TokenMarket, quote: Option<&TokenMarket>) -> Vec<String> {
    let Some(d) = &plan.disclosure else { return vec![] };
    let u = m.unit();
    let (qd, qn) = match quote {
        Some(b) => (b.decimals, if b.ticker.is_empty() { "B".to_string() } else { b.ticker.clone() }),
        None => (8, "KAS".to_string()),
    };
    let price = |p: i64| units::price_per_whole(p, &u, m.scale, qd, &qn);
    let mut v = vec![];
    for (k, s) in plan.states.iter().enumerate() {
        v.push(format!("{} {}", if k == 0 { "order:" } else { "committed exit:" }, s.template_id().name()));
    }
    if let Some(l) = plan.states.first().and_then(|s| super::delivery::text(s, &m.unit())) {
        v.push(format!("delivery: {l}"));
    }
    v.push(format!("side: {} {}", d.side.name(), m.name()));
    match m.decimals_from {
        market::DecimalsFrom::Entered => v.push(format!(
            "decimals: {} (from --decimals: the first order of this token sets its market's price scale, {} base units per whole token)",
            m.decimals, m.scale
        )),
        market::DecimalsFrom::Remembered => v.push(format!(
            "decimals: {} (the ones --decimals named for your first order of this token, which the indexer does not list yet: its \
             market's price scale, {} base units per whole token)",
            m.decimals, m.scale
        )),
        _ => {}
    }
    v.push(format!("amount: {}", units::tokens(d.amount as i128, &u)));
    match plan.states.first().and_then(cond_legs) {
        // a stop leg: its price and its band's end are shown, and the bound below is the worst of the legs
        Some(l) if l.stop > 0 => {
            v.extend(leg_lines(&l, &price));
            if let Some(w) = d.worst_price {
                v.push(format!("worst price of any leg: {}", price(w)));
            }
        }
        _ => {
            if let Some(p) = d.limit_price {
                v.push(format!("limit / worst price: {}", price(p)));
            }
        }
    }
    // the exit an if-done entry commits to: its legs, minimum fill and tip
    if let Some(x) = plan.states.get(1).and_then(cond_legs) {
        v.push(format!("committed exit: {} {} when the entry fills", if x.sell { "sells" } else { "buys back" }, m.name()));
        v.extend(leg_lines(&x, &price).into_iter().map(|l| format!("  exit {l}")));
        v.push(format!("  exit minimum fill: {}", units::tokens(x.min_fill as i128, &u)));
        v.push(format!(
            "  exit tip: {} per whole {}{}",
            tip_per_whole(x.tip, m),
            m.name(),
            if d.merge_tip > 0 {
                format!(" (of which {} per whole token pays the merge of each repeat)", tip_per_whole(d.merge_tip, m))
            } else {
                String::new()
            }
        ));
    }
    if let Some(p) = d.expected_price {
        v.push(format!("expected start: {}", price(p)));
    }
    if quote.is_none() {
        if let Some(a) = d.all_in_price {
            v.push(format!(
                "all-in price: {} ({} {} the tip of {} per token)",
                price(a),
                if d.side == Side::Sell { "you receive the price" } else { "you pay the price" },
                if d.side == Side::Sell { "minus" } else { "plus" },
                tip_per_whole(d.tip, m)
            ));
        }
        if let Some(t) = d.all_in_total {
            v.push(format!(
                "{} for the whole amount: {}",
                if d.side == Side::Sell { "you receive at least" } else { "you pay at most" },
                units::kas(t as i128)
            ));
        }
    } else if let (Some(t), Some(b)) = (d.all_in_total, quote) {
        v.push(format!(
            "{} for the whole amount: {}",
            if d.side == Side::Sell { "you receive at least" } else { "you pay at most" },
            units::tokens(t as i128, &b.unit())
        ));
        v.push(format!("tip: {} per whole {} (KAS, prefunded)", tip_per_whole(d.tip, m), m.name()));
    }
    v.push(format!("minimum fill: {}", units::tokens(d.min_fill as i128, &u)));
    if let Some(t) = d.min_touch {
        v.push(format!("trigger threshold: {}", units::tokens(t as i128, &u)));
    }
    let exp = match d.expiry_kind {
        "gtc" => "GTC (refundable after 90 days idle)".to_string(),
        "day" => format!("day order until {}", units::fmt_utc(d.deadline.unwrap_or(0) as u64)),
        k => k.to_ascii_uppercase(),
    };
    v.push(format!("expiry: {exp}, DAA {} (around {})", d.expiry_daa, units::fmt_utc(d.expiry_unix.max(0) as u64)));
    if let Some((daa, unix)) = d.activates_at {
        v.push(format!("active from: DAA {daa} (around {})", units::fmt_utc(unix.max(0) as u64)));
    }
    for c in &d.carriers {
        v.push(format!(
            "{}: {}{}{}",
            c.kind,
            units::kas(c.amount),
            if c.count != 1 { format!(" x {}", c.count) } else { String::new() },
            if c.kept { " (stays in your wallet)" } else { "" }
        ));
    }
    v.push(format!("KAS locked in the order (returned on fill, cancel or refund): {}", units::kas(d.kas_locked)));
    if d.tokens_escrowed > 0 {
        v.push(format!("tokens into custody: {}", units::tokens(d.tokens_escrowed as i128, &u)));
    }
    if let (true, Some(b)) = (d.quote_escrowed > 0, quote) {
        v.push(format!("{} into custody: {}", b.name(), units::tokens(d.quote_escrowed as i128, &b.unit())));
    }
    // An IOC / FOK order's tip raised for the network fee now (`plan::refund_tip_for`) says so.
    let default_tip = plan.states.first().and_then(|s| kob_protocol::defaults::tips_for(s).ok()).map(|t| t.refund_tip as i64);
    let raised = if default_tip.is_some_and(|t| d.refund_tip > t) {
        "; raised for the network fee now, kept by whoever ends the order if it does not fill"
    } else {
        ""
    };
    v.push(format!("refund tip: {} (a keeper earns it refunding the order after it ends{raised})", units::kas(d.refund_tip as i128)));
    if d.keeper_tip > 0 {
        v.push(format!("keeper tip per arm / trail: {}", units::kas(d.keeper_tip as i128)));
    }
    v
}

/// The planning environment of `kob place`, with the findings about the extension commitments of
/// the tokens, see [`env_of`].
///
/// It is read from the node and the indexer.
pub type PlaceEnv = (Env, TokenMarket, Option<TokenMarket>, Vec<Issue>);

/// The [`PlaceEnv`] of the command line `p`.
pub fn env_for(c: &Common, p: &Parsed, kind: &str, maker: [u8; 32]) -> Result<PlaceEnv, String> {
    let indexer = c.need_indexer()?.to_string();
    let (reg, idx) = data::token_lists(c.registry.as_deref(), &c.network, Some(&indexer))?;
    let decimals_of = |flag: &str| {
        p.get(flag).map(|v| v.parse::<u32>().map_err(|_| format!("{flag} must be a whole number from 0 to 9, got `{v}`"))).transpose()
    };
    let entered = decimals_of("--decimals")?;
    let quote_entered = decimals_of("--quote-decimals")?;
    if quote_entered.is_some() && p.get("--quote").is_none() {
        return Err("--quote-decimals is for the quote token of a pair order (--quote)".into());
    }
    let order_scale = |cov: &[u8; 32]| data::order_scale(&indexer, cov);
    let remembered = |cov: &[u8; 32]| crate::recent::first_order_decimals(&c.network, cov);
    let declaration = |cov: &[u8; 32]| data::declaration(&indexer, cov);
    let held_program = |cov: &[u8; 32]| data::held_program(&indexer, c.need_node()?, &c.network, cov, &maker);
    let open = |entered| market::OpenToken {
        entered,
        remembered: Some(&remembered),
        declaration: Some(&declaration),
        held_program: Some(&held_program),
        ..market::OpenToken::new(&c.network, &order_scale)
    };
    let mut a = market::resolve_with(p.get("--token").ok_or("--token is required")?, &reg, &idx, Some(&open(entered)))?;
    let mut b = match p.get("--quote") {
        Some(q) => Some(market::resolve_with(q, &reg, &idx, Some(&open(quote_entered)))?),
        None => None,
    };
    // A commitment that no source names is the one that the own holdings of the wallet for the
    // token have, checked on the node. It is never assumed.
    let mut found = vec![];
    for m in [Some(&mut a), b.as_mut()].into_iter().flatten().filter(|m| m.ext_source == market::ExtSource::Unknown) {
        let held = data::token_utxos(&indexer, c.need_node()?, &c.network, m, &maker)?;
        let exts: Vec<[u8; 32]> = held.iter().map(|u| u.state.extension()).collect();
        found.extend(m.take_ext_from_holdings(&exts)?);
    }
    let side = side_for(kind, p)?;
    let if_done = matches!(kind, "ifd" | "ifo" | "repeat-ifd" | "repeat-ifo");
    let carrier = carrier_arg(p)?;
    // A sell, and a sell-first entry, holds tokens of A. A pair buy holds B, and a sell-first
    // pair entry holds a B prefund.
    let depth = p.get("--amount").and_then(|v| parse_token_amount(v, &a.unit(), "--amount").ok()).unwrap_or(0);
    let needs = Needs { a: side == Side::Sell, b: b.is_some() && (side == Side::Buy || if_done) };
    let (mut env, mut notes) = env_sized(c, &a, b.as_ref(), needs, maker, depth)?;
    // Decimals that only the indexer names read every amount and price of the order: wrong ones
    // price it 10^k off. An order on the node at the indexer's scale does not confirm them, since
    // whoever lies about them can place that order (finding B2-M5). `--decimals N`, which
    // `resolve_with` has checked against them, confirms them; without it nothing is signed.
    // The quote token B of a pair the same: the pair price is in base units of B, and every B
    // amount reads with its decimals (finding R2D-3). `--quote-decimals N` confirms them.
    let indexer_only = |m: &TokenMarket| {
        m.listing == market::Listing::Unlisted && matches!(m.decimals_from, market::DecimalsFrom::Lists | market::DecimalsFrom::Market)
    };
    for (m, given, flag) in [(Some(&a), entered, "--decimals"), (b.as_ref(), quote_entered, "--quote-decimals")] {
        let Some(m) = m.filter(|m| given.is_none() && indexer_only(m)) else { continue };
        return Err(format!(
            "{}: its decimals ({}) come from the indexer alone (no registry entry, no KCC-23 declaration), and every \
             amount and price reads with them (an order on the node at that scale does not confirm them: anyone can place \
             one): check them, then give `{flag} {}` to confirm them; nothing signed",
            m.name(),
            m.decimals,
            m.decimals
        ));
    }
    notes.extend(found);
    env.carrier = carrier;
    env.guards_acknowledged = p.has("--ack-no-guards");
    env.market_start_ack = p.has("--ack-market-start");
    Ok((env, a, b, notes))
}

/// `--carrier`, checked against the minimum of a covenant output.
pub fn carrier_arg(p: &Parsed) -> Result<Option<u64>, String> {
    match p.get("--carrier") {
        Some(v) => {
            let k = parse_kas(v, "--carrier", false)?;
            if k < MIN_CARRIER {
                return Err(format!(
                    "--carrier must be at least 0.08KAS (the covenant output minimum), got {}",
                    units::kas(k as i128)
                ));
            }
            Ok(Some(k))
        }
        None => Ok(None),
    }
}

/// Which of the token UTXOs of the maker a plan needs, those of A and those of B.
#[derive(Debug, Clone, Copy, Default)]
pub struct Needs {
    /// Whether the plan needs the maker's UTXOs of A.
    pub a: bool,
    /// Whether the plan needs the maker's UTXOs of B, for a pair.
    pub b: bool,
}

/// The planning environment of an order of A, or of a pair A/B, for `maker`.
///
/// It is read from the node and the indexer: the clock, the KAS and token UTXOs, the book, the
/// own orders of the maker and the last fill, as in `web/src/app/env.ts`.
///
/// It also checks the extension commitment of an unlisted KCC-20 token, which is the one of the
/// indexer, against what the wallet holds of the token. A mismatch is refused here. With no
/// holdings to compare with, the result is a warning, as in the web app for an unchecked
/// commitment.
pub fn env_of(
    c: &Common,
    a: &TokenMarket,
    b: Option<&TokenMarket>,
    needs: Needs,
    maker: [u8; 32],
) -> Result<(Env, Vec<Issue>), String> {
    env_sized(c, a, b, needs, maker, 0)
}

/// [`env_of`] for a plan of `depth` base units of A: the KAS book is checked on the node until it
/// is covered.
pub fn env_sized(
    c: &Common,
    a: &TokenMarket,
    b: Option<&TokenMarket>,
    needs: Needs,
    maker: [u8; 32],
    depth: i64,
) -> Result<(Env, Vec<Issue>), String> {
    let node = c.need_node()?.to_string();
    let indexer = c.need_indexer()?.to_string();
    let clock = data::clock(&node)?;
    let funding = data::funding(&node, &c.network, &maker)?;
    let mut guards = vec![];
    let token_utxos = if needs.a { data::token_utxos(&indexer, &node, &c.network, a, &maker)? } else { vec![] };
    // the present is never below a coin the plan read, and the indexer witnesses it (finding R9FC-1)
    let seen = funding.iter().map(|k| k.utxo.block_daa_score).chain(token_utxos.iter().map(|t| t.utxo.block_daa_score));
    let health = data::indexer_health(&indexer);
    let clock = data::witnessed(health.as_ref(), clock.at_least(seen.map(|d| d.min(i64::MAX as u64) as i64)));
    // The extension commitment of an unlisted KCC-20 token is the one of the indexer. The own
    // holdings of the wallet for the token, with their states confirmed on the node, are a
    // reference without the indexer, and a holding of another commitment blocks, as the web app's
    // open-token-extension-mismatch does. Otherwise a buy would pin a commitment that only a
    // look-alike genesis can fill. The commitment of the indexer is never taken alone: with no
    // holdings to compare with, the plan says it is unchecked.
    let mut notes = vec![];
    for m in [Some(a), b].into_iter().flatten() {
        if m.family != kob_protocol::Family::Kcc20 || m.listing != market::Listing::Unlisted {
            continue;
        }
        match m.ext_source {
            // Taken from these holdings in `env_for`, with its finding.
            market::ExtSource::Holdings => continue,
            market::ExtSource::Unknown => {
                return Err(format!("{}: its extension commitment is unknown (no source names it): nothing planned", m.name()))
            }
            market::ExtSource::Lists | market::ExtSource::Order => {}
        }
        let origin = if m.ext_source == market::ExtSource::Order { "the order's own state" } else { "the indexer" };
        let held =
            if m.cov == a.cov && needs.a { token_utxos.clone() } else { data::token_utxos(&indexer, &node, &c.network, m, &maker)? };
        if let Some(u) = held.iter().find(|u| u.state.extension() != m.ext) {
            return Err(format!(
                "{}: {origin} names extension commitment {}, but your token UTXO {}:{} (checked on the node) has {}: the token \
                 has more than one commitment; refused (check the token's genesis)",
                m.name(),
                to_hex(&m.ext),
                to_hex(&u.utxo.transaction_id),
                u.utxo.index,
                to_hex(&u.state.extension())
            ));
        }
        notes.push(if held.is_empty() {
            Issue {
                code: "TOKEN_EXTENSION_UNCHECKED",
                severity: Severity::Warning,
                message: format!(
                    "{}: its extension commitment {} is from {origin}, and nothing checks it (no registry entry, and this wallet \
                     holds none of the token): an order pins it, and only tokens of that commitment fill it. What you can do: \
                     hold a few units of the token first (this command then checks the commitment against them), or compare it \
                     with the extension commitment of the token's genesis outputs on a block explorer. A buy order of a class \
                     that no units carry never fills, and `kob cancel` returns its whole value",
                    m.name(),
                    to_hex(&m.ext)
                ),
            }
        } else {
            Issue {
                code: "TOKEN_EXTENSION_CHECKED",
                severity: Severity::Info,
                message: format!(
                    "{}: the extension commitment {} from {origin} matches your {} token UTXO(s) of it (checked on the node)",
                    m.name(),
                    to_hex(&m.ext),
                    held.len()
                ),
            }
        });
    }
    let mut book_verified = false;
    let (book, own, last_fill, pair) = match b {
        None => {
            // The KAS book holds only the orders the node confirms (`book_check`), so a market,
            // close or crossing order starts at a real order's price. A node that cannot be asked
            // fails the plan; it never falls back to the indexer's word.
            let probe = a.listing == market::Listing::Unlisted
                && matches!(a.decimals_from, market::DecimalsFrom::Lists | market::DecimalsFrom::Market);
            let book = match super::book_check::verified_book(&indexer, &node, &c.network, a, clock.daa, depth, probe)? {
                Some(v) => {
                    if probe {
                        notes.extend(decimals_check(a, &v)?);
                    }
                    notes.extend(super::book_check::dropped_issue(&v));
                    book_verified = true;
                    v.book
                }
                None => {
                    guards.push("book".to_string());
                    if probe {
                        notes.push(decimals_unchecked(a));
                    }
                    Default::default()
                }
            };
            let own = data::own_orders(&indexer, a, &maker).unwrap_or_else(|_| {
                guards.push("own-orders".to_string());
                vec![]
            });
            (book, own, data::last_fill(&indexer, a).ok().flatten(), None)
        }
        Some(bm) => {
            let book = data::pair_book(&indexer, a, bm).unwrap_or_else(|_| {
                guards.push("book".to_string());
                Default::default()
            });
            let own = data::own_pair_orders(&indexer, a, bm, &maker).unwrap_or_else(|_| {
                guards.push("own-orders".to_string());
                vec![]
            });
            let kas_of = |m: &TokenMarket| {
                data::book(&indexer, m)
                    .ok()
                    .and_then(|bk| data::firm_reference(&bk, m.scale))
                    .or(data::last_fill(&indexer, m).ok().flatten())
            };
            let quote_utxos = if needs.b { data::token_utxos(&indexer, &node, &c.network, bm, &maker)? } else { vec![] };
            (book, own, None, Some(PairPart { quote: bm.clone(), quote_utxos, kas_per_whole_a: kas_of(a) }))
        }
    };
    let env = Env {
        market: a.clone(),
        maker,
        clock,
        book,
        own,
        guards_unavailable: guards,
        guards_acknowledged: false,
        last_fill,
        market_start_ack: false,
        book_verified,
        funding,
        token_utxos,
        fee_rate: c.fee_rate,
        fee_mode: c.fee_mode(),
        carrier: None,
        pair,
        delivery: Default::default(),
        min_order_value: data::min_order_value_of(health.as_ref()),
        kill_rate: None,
    };
    Ok((env, notes))
}

/// The finding for decimals of an unlisted token that only the indexer names and no order on the
/// node confirms. `kob place` refuses it unless `--decimals` names the same ([`env_for`]).
fn decimals_unchecked(a: &TokenMarket) -> Issue {
    Issue {
        code: "TOKEN_DECIMALS_UNCHECKED",
        severity: Severity::Warning,
        message: format!(
            "{}: its decimals ({}) come from the indexer, and no order on the node confirms them (no registry entry, no \
             KCC-23 declaration): every amount and price reads with them",
            a.name(),
            a.decimals
        ),
    }
}

/// The decimals of an unlisted token that come from the indexer, against the scales of the orders
/// the node confirms (`book_check`).
///
/// Orders at another scale are a warning, not a refusal: anyone can post them, so they
/// prove nothing, and a refusal let them block every placement. The decimals are confirmed
/// elsewhere before anything is signed: by `--decimals N` (`env_for`), or by the scale the order's
/// own state commits on the node (`kob replace`, `kob claim`).
fn decimals_check(a: &TokenMarket, v: &super::book_check::VerifiedBook) -> Result<Option<Issue>, String> {
    let other = v.other_scales.iter().max_by_key(|(s, n)| (**n, std::cmp::Reverse(**s)));
    if let Some((s, n)) = other.filter(|(_, n)| **n > v.confirmed) {
        return Ok(Some(Issue {
            code: "TOKEN_DECIMALS_OTHER_SCALE",
            severity: Severity::Warning,
            message: format!(
                "{}: its decimals ({}, {} base units per whole token) come from the indexer and were confirmed, but {n} of its \
                 orders confirmed on the node use {s} base units per whole token and {} use these: check the decimals the \
                 issuer published",
                a.name(),
                a.decimals,
                a.scale,
                v.confirmed
            ),
        }));
    }
    Ok(Some(if v.confirmed == 0 {
        decimals_unchecked(a)
    } else {
        Issue {
            code: "TOKEN_DECIMALS_CHECKED",
            severity: Severity::Info,
            message: format!(
                "{}: its decimals ({}) from the indexer match the scale of {} of its orders confirmed on the node",
                a.name(),
                a.decimals,
                v.confirmed
            ),
        }
    }))
}

/// The units of the tokens of the plan.
pub fn units_of(a: &TokenMarket, b: Option<&TokenMarket>) -> Units {
    let mut u = Units::new();
    u.insert(a.cov, a.unit());
    if let Some(b) = b {
        u.insert(b.cov, b.unit());
    }
    u
}

/// The ready-to-show plan of a planned order.
pub fn ready(plan: &Plan, title: String, a: &TokenMarket, b: Option<&TokenMarket>) -> Option<Ready> {
    let built = plan.built.clone()?;
    let cov = built.covenants.first().map(|c| to_hex(&c.covenant_id)).unwrap_or_default();
    Some(Ready {
        title,
        lines: plan_lines(plan, a, b),
        issues: plan.issues.clone(),
        file: format!("{cov}.place.json"),
        json: json!({
            "states": plan.states.iter().map(|s: &AnyState| serde_json::to_value(s).unwrap_or_default()).collect::<Vec<_>>(),
            "request": plan.request.as_ref().map(|r| serde_json::to_value(r).unwrap_or_default()),
        }),
        built,
    })
}

/// What `kob place` signs: the settings, the key, the plan, the markets and the fee estimate read for it.
type Planned = (Common, crate::common::Signer, Plan, TokenMarket, Option<TokenMarket>, Option<serde_json::Value>);

/// Runs `kob place`.
pub fn run(args: &[String]) -> i32 {
    if args.first().is_some_and(|a| a == "curve") {
        return super::curve::run(&args[1..]);
    }
    if let Some(code) = crate::help::help_or_usage(args, &[USAGE, COMMON_HELP], true) {
        return code;
    }
    let p = match parse(args, VALUE_FLAGS, BOOL_FLAGS) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let Some(kind) = p.pos.first().cloned() else {
        eprintln!("error: the order kind is missing (see `kob place --help`)");
        return 2;
    };
    if p.pos.len() > 1 {
        eprintln!("error: unexpected argument `{}`", p.pos[1]);
        return 2;
    }
    let step = || -> Result<Planned, (i32, String)> {
        let c = Common::from(&p).map_err(|e| (2, e))?;
        let signer = c.signer(args).map_err(|e| (2, e))?;
        check_flags(&kind, &p).map_err(|e| (2, e))?;
        super::flow::check_network_first(&c).map_err(|e| (1, e))?;
        let (mut env, a, b, notes) = env_for(&c, &p, &kind, signer.pubkey).map_err(|e| (1, e))?;
        env.delivery = delivery_request(&kind, side_for(&kind, &p).map_err(|e| (2, e))?, &p).map_err(|e| (2, e))?;
        env.delivery.threshold = super::delivery::stored_threshold(&c.network, &signer.pubkey, &a.cov, &a.ext);
        let mut intent = intent_of(&kind, &p, &a, b.as_ref()).map_err(|e| (2, e))?;
        // A pair order with no tip carries the default of the pair, as the web ticket does. A
        // typed tip stays, zero included.
        if super::plan_pair::apply_pair_tip_defaults(&env, &mut intent, p.get("--tip").is_some(), p.get("--exit-tip").is_some()) {
            eprintln!("note: {}", super::plan_pair::PAIR_TIP_NOTE);
        }
        // One fee estimate serves the plan (the refund tip of an IOC / FOK order) and the signing screen.
        let estimate = super::flow::read_estimate(&c);
        env.kill_rate = super::flow::priority_rate(estimate.as_ref());
        let mut plan = plan_order(&env, &intent);
        plan.issues.extend(notes);
        // A registry token that is not tradable is refused, and an unlisted one is flagged, as
        // `token-unlisted` in `web/src/kob/decode.ts` does.
        for i in [Some(&a), b.as_ref()].into_iter().flatten().filter_map(|m| m.listing_issue(true)) {
            plan.ok &= i.severity != Severity::Error;
            plan.issues.push(i);
        }
        Ok((c, signer, plan, a, b, estimate))
    };
    let (c, signer, plan, a, b, estimate) = match step() {
        Ok(x) => x,
        Err((code, e)) => {
            eprintln!("error: {e}");
            return code;
        }
    };
    let side = side_for(&kind, &p).map(Side::name).unwrap_or("");
    let title = format!("place {kind} {side} {}{}", a.name(), b.as_ref().map(|b| format!(" for {}", b.name())).unwrap_or_default());
    match ready(&plan, title, &a, b.as_ref()) {
        Some(r) if plan.ok || plan.built.is_some() => {
            let code = finish_with(&c, &signer, r, &units_of(&a, b.as_ref()), "this order", Some(estimate));
            // After a submitted first order of a token without a registry entry, its decimals are
            // recorded for the next command on the token, while the indexer has not seen the order.
            if code == 0 && !c.dry_run && matches!(a.decimals_from, market::DecimalsFrom::Entered | market::DecimalsFrom::Remembered) {
                crate::recent::record_first_order_decimals(&c.network, &a.cov, a.decimals);
            }
            // The receive threshold of a first one-utxo order of the token stays for the next ones.
            if let (0, false, Some(t)) = (code, c.dry_run, plan.new_threshold) {
                super::delivery::store_threshold(&c.network, &signer.pubkey, &a.cov, &a.ext, t);
            }
            code
        }
        _ => {
            super::flow::print_issues(&plan.issues, false);
            eprintln!("error: the order could not be planned: nothing signed");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kob_protocol::artifacts::TemplateId;

    /// The tip of a pair order shows as the one typed, per whole token, also above 9 decimals.
    ///
    /// The scale is then 10^9.
    #[test]
    fn a_tip_shows_per_whole_token_above_nine_decimals() {
        let a = TokenMarket::new([0x70; 32], "BIG", 12, TemplateId::Kcc20Ref, Some([0xee; 32]), None).unwrap();
        let tip = units::parse_kas_price("0.01KAS", &a.unit(), a.scale, "--tip", true).unwrap();
        assert_eq!(tip, 1_000);
        assert_eq!(tip_per_whole(tip, &a), units::kas(1_000_000));
        let small = TokenMarket::new([0x71; 32], "S", 3, TemplateId::Kcc20Ref, Some([0xee; 32]), None).unwrap();
        let tip = units::parse_kas_price("0.01KAS", &small.unit(), small.scale, "--tip", true).unwrap();
        assert_eq!(tip_per_whole(tip, &small), units::kas(1_000_000));
    }

    /// `--delivery` and its options: where they apply, and what they ask for.
    #[test]
    fn the_delivery_options_apply_to_buys_and_say_why_not_to_others() {
        use crate::trade::delivery::Choice;
        let req = |line: &str| -> Result<crate::trade::delivery::Request, String> {
            let args: Vec<String> = line.split_whitespace().map(str::to_string).collect();
            let p = crate::trade::opts::parse(&args, VALUE_FLAGS, BOOL_FLAGS)?;
            let kind = p.pos.first().cloned().unwrap_or_default();
            let side = if p.get("--side") == Some("sell") { Side::Sell } else { Side::Buy };
            check_flags(&kind, &p)?;
            delivery_request(&kind, side, &p)
        };
        let base = "limit --token T --amount 1tok --price 1KAS";
        assert_eq!(req(&format!("{base} --side buy")).unwrap(), Default::default());
        assert_eq!(req(&format!("{base} --side buy --delivery collected")).unwrap().choice, Some(Choice::Collected));
        let r = req(&format!("{base} --side buy --delivery one-utxo --topup-tip 0.001KAS --reset-threshold")).unwrap();
        assert_eq!((r.choice, r.tip, r.reset), (Some(Choice::OneUtxo), Some(100_000), true));
        // The reasons are said.
        for (line, why) in [
            (format!("{base} --side buy --delivery sometimes"), "must be each, collected or one-utxo"),
            (format!("{base} --side sell --delivery each"), "a sell on the KAS book"),
            (format!("{base} --side buy --topup-tip 0.001KAS"), "go with --delivery one-utxo"),
            (format!("{base} --side buy --delivery each --reset-threshold"), "go with --delivery one-utxo"),
            ("ifd --token T --amount 1tok --price 1KAS --take-profit 2KAS --side buy --delivery each".to_string(), "buy-first"),
            (
                "ifd --token T --quote U --amount 1tok --price 1KAS --take-profit 2KAS --side sell --delivery each".to_string(),
                "pair if-done",
            ),
            ("ioc --token T --amount 1tok --price 1KAS --side buy --delivery each".to_string(), "does not apply to ioc"),
        ] {
            let e = req(&line).unwrap_err();
            assert!(e.contains(why), "{line}: {e}");
        }
        // A pair order and a sell-first entry take it.
        assert!(req("limit --token T --quote U --amount 1tok --price 1KAS --side sell --delivery collected").is_ok());
        assert!(req("ifd --token T --amount 1tok --price 1KAS --take-profit 2KAS --side sell --delivery each").is_ok());
    }

    /// Every kind takes `--decimals`, for the first order of a token without orders.
    ///
    /// Otherwise `kob place ... --decimals N` would be refused with `--decimals does not apply to
    /// limit`.
    #[test]
    fn every_kind_takes_decimals_for_a_first_order() {
        let args = |kind: &str| -> Vec<String> {
            ["--token", "TKN", "--side", "sell", "--amount", "1tok", "--decimals", "2"]
                .iter()
                .map(|s| s.to_string())
                .chain([kind.to_string()])
                .collect()
        };
        for kind in ["limit", "ioc", "market", "stop-market", "oco", "ifd", "twap", "dutch", "trailing-stop"] {
            let p = crate::trade::opts::parse(&args(kind), VALUE_FLAGS, BOOL_FLAGS).unwrap();
            assert!(check_flags(kind, &p).is_ok(), "{kind}: {:?}", check_flags(kind, &p));
        }
    }
}
