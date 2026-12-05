//! Wallet defaults (`docs/spec/matcher.md` §10) and the keeper tips derived from measured fees.
//!
//! **Tips.** A keeper sends a refund or an arm / trail update, and the order's own `refundTip` or
//! `keeperTip` pays for it. A matcher sends an update inside the batch that fills its evidence.
//! The fee of that transaction depends on the token program, because an ask-side refund pushes
//! the whole token program in its custody input. One constant cannot fit every token, so the
//! defaults are per program and derived from measured fees.
//!
//! `data/keeper_tips.json` holds, for every supported program of both families, the largest fee
//! floor of a keeper transaction over every KAS order kind (`KobAsk` .. `KobIfdAsk` and their KRON
//! twins). The measured shape is a funded keeper with its own change output, the costlier one.
//! `tests/keeper_tips.rs` measures it through the builders, and `KOB_REGEN=1` rewrites the file.
//! The default tip is twice that fee rounded up to 0.001 KAS. The keeper earns about one fee, and
//! a keeper without capital (no funding, no change) is always covered.
//!
//! The pair kinds (`KobPair`, `KobCondPair`, `KobIfdPair`) have their own table,
//! `data/pair_keeper_tips.json`, per program PAIR (`<program of A>+<program of B>`): a pair order's
//! keeper transaction carries both tokens' programs (a sell-first `KobIfdPair`'s refund returns two
//! custodies), and its larger fees must not raise the tips of the KAS kinds. [`tips_for`] selects
//! the table by the order's kind.
//!
//! **Day orders.** [`day_order`] maps "until the next 00:00 UTC" to an on-chain `expiryDaa` with
//! a 1% margin and the wall-clock `deadline` published in the placement record (§10.10).

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::artifacts::TemplateId;
use crate::error::{Error, Result};

/// Market order: auction length from the touch to the slippage bound (20 s).
pub const MARKET_AUCTION_DAA: i64 = 200;
/// Market / stop slippage bound, basis points (3%).
pub const SLIPPAGE_BPS: i64 = 300;
/// Market order: activation delay after placement (DAA).
pub const MARKET_ACTIVATION_DAA: i64 = 30;
/// Wallet life of an IOC / FOK order (the covenant kill is at 600 DAA).
pub const IOC_LIFE_DAA: i64 = 300;
/// Stop auction length (30 s).
pub const STOP_BAND_DAA: i64 = 300;
/// Trigger rest time R (5 s), in DAA.
///
/// The evidence order must have been exposed at its quote for at least this long before the
/// transaction that fills it arms a stop (`minRestDaa`).
pub const MIN_REST_DAA: i64 = 50;
/// Default order carrier (sompi): 1 KAS on every covenant UTXO of a new order.
///
/// A wallet puts it on the order UTXO, its custody, each `deliveryCarrier` and each
/// `exitCarrier`. A pair entry's `exitCarrier` also funds the deliveries of its exit
/// (`IfdPairState::exit_carrier_needed`). It is never below a token output's floor
/// (`TemplateId::min_token_output`, KaspaCom KCC20 0.2.5: 0.5 KAS) or the KIP-9 bound of a
/// covenant output (0.08 KAS, `tx::COVENANT_OUTPUT_MIN`). A user may choose another carrier per
/// order (`kob take --carrier`, the ticket's carrier field).
///
/// The carrier is order state (`deliveryCarrier`, `exitCarrier`, the order UTXO's value), not part
/// of any template. An order keeps the carrier it was placed with, and changing this default
/// re-versions nothing.
///
/// A lower carrier raises the storage mass of every token or order output, which is
/// `4 × 10^12 / carrier`. The relay fee does not price storage mass, so no shape pays more relay
/// fee at any carrier from 10 KAS down to 0.1 KAS. But a lower carrier lowers the block-template
/// priority of a transaction under congestion, and it can push a large batch (8/8 and 10/10
/// programs) over the 500,000 per-transaction storage limit. The builders then refuse the
/// transaction and the matcher plans fewer fills. `tests/carrier_fees.rs` measures every builder
/// shape of the golden set. Measurements: `docs/spec/matcher.md`, "Carrier of the orders".
pub const DEFAULT_ORDER_CARRIER: u64 = 100_000_000;
/// Default minimum fill, in sompi of quote value: 10 KAS of notional, independent of the carrier.
///
/// The wallet's `minFill` is the amount worth this much at the order's limit price
/// ([`default_min_fill`]). Every fill of a bid-side order moves a delivery carrier onto a new token
/// UTXO, and every fill restarts TWAP / DCA intervals. The minimum therefore bounds the fills a
/// filler can force on the maker to `ceil(amount / minFill)`. With the default 1 KAS carrier
/// and this minimum, the carriers a filler can make the maker lock are at most `ceil(N / 10)` KAS
/// for an order of notional `N` KAS. That is up to nearly 20% of the notional just above 10 KAS
/// and tends to 10% for large orders. If-done entries can lock up to 8 carriers whatever the size.
/// The relay floor of one fill, paid by the filler, is at most 0.6% of 10 KAS on every token
/// program and at most 1.4% for a pair fill. A smaller minimum would make small fills unprofitable to match before it
/// saved the maker anything. Figures: `docs/spec/order-types.md`.
pub const DEFAULT_MIN_FILL_SOMPI: i64 = 1_000_000_000;

/// Wallet default of an order's `minFill`, in base units.
///
/// It is `clamp(ceil(DEFAULT_MIN_FILL_SOMPI * scale / price), 1, amount)`: the amount worth
/// [`DEFAULT_MIN_FILL_SOMPI`] at the limit `price` (sompi per whole token of `scale` base units),
/// at least one base unit and at most the order's amount. IOC / FOK and market orders use 1,
/// because they live one auction and there is nothing to grief. A non-positive price or amount
/// gives 1.
pub fn default_min_fill(amount: i64, price: i64, scale: i64) -> i64 {
    if amount <= 0 || price <= 0 || scale <= 0 {
        return 1;
    }
    let want = (DEFAULT_MIN_FILL_SOMPI as i128 * scale as i128 + price as i128 - 1) / price as i128;
    want.clamp(1, amount as i128) as i64
}

/// Wallet default of a curve's `minFill`: [`default_min_fill`] at its first level, at most one level, so a fill can always
/// reach it whatever level the curve stands at (one fill crosses at most 8 levels).
pub fn curve_min_fill(amount: i64, first_price: i64, level_size: i64, scale: i64) -> i64 {
    default_min_fill(amount, first_price, scale).min(level_size.max(1))
}

/// Wallet default of an if-done entry's `minFill`: `ceil(amount / 4)`, at most four fills.
///
/// An entry prefunds a delivery and an exit carrier per possible fill, so a minimum of
/// [`DEFAULT_MIN_FILL_SOMPI`] would prefund two carriers per 10 KAS of the entry.
pub fn default_min_fill_ifd(amount: i64) -> i64 {
    if amount <= 0 {
        return 1;
    }
    (amount / 4 + i64::from(amount % 4 != 0)).max(1)
}

/// Wallet default of the `minFill` of IOC / FOK orders, market orders and pair market orders.
///
/// It is 1 base unit. These orders live one auction, so there is nothing to grief.
pub const DEFAULT_MIN_FILL_IMMEDIATE: i64 = 1;

/// Wallet default of a pair order's `minFill`, in base units of A.
///
/// It is the amount of A worth [`DEFAULT_MIN_FILL_SOMPI`] on A's KAS book at placement.
/// `kas_per_whole_a` is the KAS value (sompi per whole A) the caller quotes, and the amount is
/// [`default_min_fill`] at that price. Without a quote it is `ceil(amount / 4)`.
pub fn default_min_fill_pair(amount: i64, kas_per_whole_a: Option<i64>, scale: i64) -> i64 {
    match kas_per_whole_a {
        Some(p) if p > 0 => default_min_fill(amount, p, scale),
        _ => default_min_fill_ifd(amount),
    }
}

/// Share of a stop's amount that its default trigger threshold covers, in basis points (25%).
///
/// See [`default_min_touch`].
pub const DEFAULT_MIN_TOUCH_BPS: i64 = 2_500;

/// Wallet default of a stop's `minTouch`, the smallest trigger evidence in base units.
///
/// The unit is that of a plain order of the same scale.
///
/// It is the larger of the order's own minimum fill and [`DEFAULT_MIN_TOUCH_BPS`] of its amount
/// (`ceil(amount × 2500 / 10^4)`), at most the amount and at least 1. The threshold grows with the
/// stop, so a print of one minimum fill (10 KAS worth) does not arm a stop of any size. A small
/// stop (at most four minimum fills) keeps its minimum fill, and `amount` 0 (unknown) gives the
/// minimum fill. The user may choose another threshold per order: the minimum fill, 25%, 50% or
/// 100% of the amount (100% is the strongest protection against stop hunting), or a custom amount.
pub fn default_min_touch(min_fill: i64, amount: i64) -> i64 {
    let share = if amount > 0 { ((amount as i128 * DEFAULT_MIN_TOUCH_BPS as i128 + 9_999) / 10_000) as i64 } else { 0 };
    let t = min_fill.max(share).max(1);
    if amount > 0 {
        t.min(amount)
    } else {
        t
    }
}

/// Wallet default of an order's `scale`, the price denominator: `10^min(decimals, 9)`.
///
/// The scale is the number of base units per whole token.
pub fn default_scale(decimals: u32) -> i64 {
    10i64.pow(decimals.min(9))
}
/// Nominal DAA rate, in milli-DAA per second (10 DAA/s).
pub const DAA_RATE_MILLI: u64 = 10_000;
/// Lowest measured DAA rate [`day_order`] accepts, in milli-DAA per second.
pub const DAA_RATE_MILLI_MIN: u64 = 9_500;
/// Highest measured DAA rate [`day_order`] accepts, in milli-DAA per second.
pub const DAA_RATE_MILLI_MAX: u64 = 10_500;
/// Tips are rounded up to this many sompi (0.001 KAS).
pub const TIP_ROUNDING: u64 = 100_000;

/// Measured keeper fees and the derived default tips of one token program (sompi).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tips {
    /// Largest fee floor of a refund / kill / close over every order kind.
    #[serde(with = "crate::json::field")]
    pub refund_fee: u64,
    /// Default `refundTip` (2 × `refundFee`, rounded up).
    #[serde(with = "crate::json::field")]
    pub refund_tip: u64,
    /// Largest fee floor of an arm / trail update over every updatable kind.
    #[serde(with = "crate::json::field")]
    pub update_fee: u64,
    /// Default `keeperTip` (2 × `updateFee`, rounded up).
    #[serde(with = "crate::json::field")]
    pub keeper_tip: u64,
}

/// Default tip for a measured keeper fee: twice the fee, rounded up to [`TIP_ROUNDING`].
pub fn tip_for_fee(fee: u64) -> u64 {
    (2 * fee).div_ceil(TIP_ROUNDING) * TIP_ROUNDING
}

/// The most [`scaled_refund_tip`] raises a refund tip to, sompi (0.5 KAS). It is the largest
/// refund tip the web app's private-key signer accepts.
pub const SCALED_REFUND_TIP_MAX: u64 = 50_000_000;

/// The refund tip of an order a keeper kills within a minute of its placement (an IOC, FOK or
/// market order on a KAS market), sized from the fee rate a kill pays now.
///
/// `refund_fee` is the measured refund fee at `floor` sompi per gram ([`Tips::refund_fee`], at the
/// relay minimum), `default_tip` the order's default refund tip ([`Tips::refund_tip`]), `rate` the
/// node's priority-bucket fee rate at placement, sompi per gram, and `order_value` the KAS the
/// order trades, sompi. The tip is `tip_for_fee(ceil(refund_fee × rate / floor))`, at least
/// `default_tip` and at most `max(default_tip, min(SCALED_REFUND_TIP_MAX, order_value / 20))`: a
/// raised tip never takes more than 5 % of the order's value. A `rate` at or below `floor`, or a
/// `floor` of 0, gives `default_tip`.
pub fn scaled_refund_tip(refund_fee: u64, default_tip: u64, rate: u64, floor: u64, order_value: u64) -> u64 {
    let cap = default_tip.max(SCALED_REFUND_TIP_MAX.min(order_value / 20));
    if floor == 0 || rate <= floor {
        return default_tip;
    }
    let fee = (refund_fee as u128 * rate as u128).div_ceil(floor as u128);
    // tip_for_fee(fee) >= fee, so a fee at or above the cap gives the cap.
    let tip = if fee >= cap as u128 { cap } else { tip_for_fee(fee as u64) };
    tip.max(default_tip).min(cap)
}

const TIPS_JSON: &str = include_str!("../data/keeper_tips.json");

/// The committed table (program name -> tips).
pub fn tips_table() -> &'static BTreeMap<String, Tips> {
    static T: OnceLock<BTreeMap<String, Tips>> = OnceLock::new();
    T.get_or_init(|| serde_json::from_str(TIPS_JSON).expect("keeper tips json"))
}

/// Default tips of a token program (the KAS order kinds).
pub fn tips(program: TemplateId) -> Result<Tips> {
    tips_table().get(program.name()).copied().ok_or_else(|| Error::Invalid(format!("no keeper tips for {}", program.name())))
}

const PAIR_TIPS_JSON: &str = include_str!("../data/pair_keeper_tips.json");

/// The committed pair table (`<program of A>+<program of B>` -> tips).
pub fn pair_tips_table() -> &'static BTreeMap<String, Tips> {
    static T: OnceLock<BTreeMap<String, Tips>> = OnceLock::new();
    T.get_or_init(|| serde_json::from_str(PAIR_TIPS_JSON).expect("pair keeper tips json"))
}

/// The key of a program pair in the pair table.
pub fn pair_tips_key(a: TemplateId, b: TemplateId) -> String {
    format!("{}+{}", a.name(), b.name())
}

/// Default tips of a pair order whose base token A runs program `a` and quote token B program `b`.
pub fn pair_tips(a: TemplateId, b: TemplateId) -> Result<Tips> {
    let k = pair_tips_key(a, b);
    pair_tips_table().get(&k).copied().ok_or_else(|| Error::Invalid(format!("no keeper tips for the pair {k}")))
}

/// Measured merge fees of a repeat and the derived merge costs (sompi), of one token program or program pair.
///
/// A repeat exit's take-profit before its `rptUntil` spends its entry in merge mode (`docs/spec/matcher.md` 6.1 rule 7),
/// and the wallets add the merge's cost to the exit's `tip`, spread over its smallest take-profit fill. The fee is the
/// largest extra fee floor a merge adds to a plain take-profit over every merge shape of the side (a partial or sold-out
/// take-profit, into an entry with amount left, whose custodies the merge spends, or into an empty entry, whose custodies
/// it creates), measured by `tests/keeper_tips.rs`. The cost is the fee rounded up to [`TIP_ROUNDING`], not doubled as a
/// keeper tip: the matcher also earns the take-profit's spread and the exit's own tip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeCosts {
    /// Largest extra fee of a buy-first merge (the exit sells, the entry buys again).
    #[serde(with = "crate::json::field")]
    pub buy_first_fee: u64,
    /// The buy-first merge cost: `buyFirstFee` rounded up.
    #[serde(with = "crate::json::field")]
    pub buy_first: u64,
    /// Largest extra fee of a sell-first merge (the exit buys back, the entry sells again).
    #[serde(with = "crate::json::field")]
    pub sell_first_fee: u64,
    /// The sell-first merge cost: `sellFirstFee` rounded up.
    #[serde(with = "crate::json::field")]
    pub sell_first: u64,
}

impl MergeCosts {
    /// The costs of measured fees.
    pub fn of_fees(buy_first_fee: u64, sell_first_fee: u64) -> Self {
        let up = |f: u64| f.div_ceil(TIP_ROUNDING) * TIP_ROUNDING;
        MergeCosts { buy_first_fee, buy_first: up(buy_first_fee), sell_first_fee, sell_first: up(sell_first_fee) }
    }
    /// The cost of a side.
    pub fn cost(&self, buy_first: bool) -> u64 {
        if buy_first {
            self.buy_first
        } else {
            self.sell_first
        }
    }
    /// The larger of two, per field.
    fn max(self, o: Self) -> Self {
        MergeCosts {
            buy_first_fee: self.buy_first_fee.max(o.buy_first_fee),
            buy_first: self.buy_first.max(o.buy_first),
            sell_first_fee: self.sell_first_fee.max(o.sell_first_fee),
            sell_first: self.sell_first.max(o.sell_first),
        }
    }
}

/// The committed merge-cost tables: per token program (the KAS kinds) and per program pair (`KobIfdPair`, keyed like
/// [`pair_tips_key`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeCostTables {
    /// Program name -> merge costs of a `KobIfdBid` / `KobIfdAsk` repeat.
    pub programs: BTreeMap<String, MergeCosts>,
    /// `<program of A>+<program of B>` -> merge costs of a `KobIfdPair` repeat.
    pub pairs: BTreeMap<String, MergeCosts>,
}

const MERGE_COSTS_JSON: &str = include_str!("../data/merge_costs.json");

/// The committed merge-cost tables (`data/merge_costs.json`).
pub fn merge_cost_tables() -> &'static MergeCostTables {
    static T: OnceLock<MergeCostTables> = OnceLock::new();
    T.get_or_init(|| serde_json::from_str(MERGE_COSTS_JSON).expect("merge costs json"))
}

fn max_of<'a>(it: impl Iterator<Item = &'a MergeCosts>) -> MergeCosts {
    it.copied().reduce(MergeCosts::max).expect("a non-empty merge cost table")
}

/// Merge costs of a repeat of a token program; a program not in the table gets the largest of the table.
pub fn merge_costs(program: TemplateId) -> MergeCosts {
    let t = &merge_cost_tables().programs;
    t.get(program.name()).copied().unwrap_or_else(|| max_of(t.values()))
}

/// Merge costs of a pair repeat (base token A on `a`, quote B on `b`); a pair not in the table gets the largest of it.
pub fn pair_merge_costs(a: TemplateId, b: TemplateId) -> MergeCosts {
    let t = &merge_cost_tables().pairs;
    t.get(&pair_tips_key(a, b)).copied().unwrap_or_else(|| max_of(t.values()))
}

/// Default tips of an order, by its kind.
///
/// A pair order's come from the pair table (its two programs), any other kind's from the table of
/// its token program.
pub fn tips_for(s: &crate::state::AnyState) -> Result<Tips> {
    if s.is_pair() {
        let (a, b) = crate::build::pair_programs(s)?;
        return pair_tips(a.1, b.1);
    }
    let (p, x) = s.token_tpl_lens();
    tips(crate::build::token_program(&s.token_tpl_hash().expect("orders pin a token program"), p, x)?)
}

/// A day order's on-chain expiry and wall-clock deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DayOrder {
    /// The expiry in DAA score: `D0 + ⌈Δ·r⌉ + ⌈0.01·Δ·r⌉`.
    ///
    /// The refund opens at or after midnight unless the DAA rate beats `r` by more than 1%.
    #[serde(with = "crate::json::field")]
    pub expiry_daa: u64,
    /// The next 00:00 UTC (unix seconds), for the placement record.
    #[serde(with = "crate::json::field")]
    pub deadline: u64,
}

/// Day order ending at the next 00:00 UTC. `d0` and `t0` are the node's virtual DAA score
/// and the UTC wall clock (unix seconds) read together; `rate_milli` is the DAA rate measured over
/// the last hour in milli-DAA per second (default 10,000, clamped to 9,500..=10,500).
pub fn day_order(d0: u64, t0: u64, rate_milli: Option<u64>) -> DayOrder {
    let r = rate_milli.unwrap_or(DAA_RATE_MILLI).clamp(DAA_RATE_MILLI_MIN, DAA_RATE_MILLI_MAX);
    let deadline = (t0 / 86_400 + 1) * 86_400;
    let delta = deadline - t0;
    let estimate = (delta * r).div_ceil(1_000);
    let margin = (delta * r).div_ceil(100_000);
    DayOrder { expiry_daa: d0 + estimate + margin, deadline }
}

mod curve;
pub use curve::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_order_ends_at_utc_midnight_with_a_one_percent_margin() {
        // 15:00:00 UTC: 9 h to midnight.
        let t0 = 1_790_694_000;
        let d = day_order(1_000_000, t0, None);
        assert_eq!(d.deadline, 1_790_726_400);
        assert_eq!(d.expiry_daa, 1_000_000 + 324_000 + 3_240);
        // A measured rate is clamped.
        assert_eq!(day_order(0, t0, Some(20_000)), day_order(0, t0, Some(10_500)));
        // Exactly at midnight the order runs for a whole day.
        assert_eq!(day_order(0, 1_790_726_400, None).deadline, 1_790_726_400 + 86_400);
    }

    #[test]
    fn min_fill_scale_and_touch_defaults() {
        // 10 KAS at 2.5 KAS per whole token of 10^8 base units: 4 whole tokens
        assert_eq!(default_min_fill(1_000_000_000_000, 250_000_000, 100_000_000), 400_000_000);
        // rounded up: 10 KAS at 3 KAS per token of 1000 base units is 3333.3.. base units
        assert_eq!(default_min_fill(1_000_000, 300_000_000, 1_000), 3_334);
        // clamped to the amount and to one base unit
        assert_eq!(default_min_fill(5, 300_000_000, 1_000), 5);
        assert_eq!(default_min_fill(1_000, i64::MAX, 1), 1);
        assert_eq!(default_min_fill(0, 1, 1), 1);
        assert_eq!(default_min_fill(i64::MAX, 1, 1_000_000_000), 1_000_000_000_000_000_000);
        assert_eq!(
            (default_scale(0), default_scale(8), default_scale(9), default_scale(18)),
            (1, 100_000_000, 1_000_000_000, 1_000_000_000)
        );
        assert_eq!((default_min_touch(400, 0), default_min_touch(0, 0)), (400, 1));
        // a quarter of the stop's amount, never below its minimum fill, never above its amount
        assert_eq!(default_min_touch(400, 1_000), 400);
        assert_eq!(default_min_touch(100, 1_000), 250);
        assert_eq!(default_min_touch(1, 1_001), 251);
        assert_eq!(default_min_touch(1, 3), 1);
        assert_eq!(default_min_touch(5, 3), 3);
        assert_eq!(default_min_touch(1, i64::MAX), i64::MAX / 4 + 1);
        // if-done entries: at most four fills; pair orders: 10 KAS of A at the quoted KAS price,
        // else as an entry
        assert_eq!(
            (default_min_fill_ifd(10), default_min_fill_ifd(8), default_min_fill_ifd(1), default_min_fill_ifd(0)),
            (3, 2, 1, 1)
        );
        assert_eq!(default_min_fill_pair(1_000_000, Some(300_000_000), 1_000), 3_334);
        assert_eq!(default_min_fill_pair(1_000_000, None, 1_000), 250_000);
        assert_eq!(default_min_fill_pair(1_000_000, Some(0), 1_000), 250_000);
        assert_eq!(DEFAULT_MIN_FILL_IMMEDIATE, 1);
    }

    /// The default order carrier clears every token program's floor and the covenant output bound.
    /// It also holds what a wallet draws from it by default: a trailing sell's 20 keeper tips plus
    /// its refund tip (`KobCondAsk`, the largest program tips), and at most half of an if-done
    /// exit's carrier as its trailing reserve (the web planners' rules).
    #[test]
    fn the_default_order_carrier_clears_the_floors_and_the_keeper_reserve() {
        const { assert!(DEFAULT_ORDER_CARRIER >= crate::tx::COVENANT_OUTPUT_MIN) };
        for id in TemplateId::ALL.into_iter().filter(|t| t.is_token()) {
            assert!(DEFAULT_ORDER_CARRIER >= id.min_token_output().unwrap_or(0), "{}", id.name());
        }
        let max_keeper = tips_table().values().map(|t| t.keeper_tip).max().unwrap();
        let max_refund = tips_table().values().map(|t| t.refund_tip).max().unwrap();
        assert!(20 * max_keeper + max_refund <= DEFAULT_ORDER_CARRIER, "{max_keeper} {max_refund}");
        assert!(2 * 20 * max_keeper <= DEFAULT_ORDER_CARRIER);
    }

    #[test]
    fn scaled_refund_tip_follows_the_kill_rate_within_the_caps() {
        const BIG: u64 = 10_000_000_000;
        let f = |rate, value| scaled_refund_tip(1_740_000, 3_500_000, rate, 100, value);
        assert_eq!(f(100, BIG), 3_500_000);
        assert_eq!(f(50, BIG), 3_500_000);
        assert_eq!(f(196, BIG), 6_900_000);
        assert_eq!(f(1_000, BIG), 34_800_000);
        assert_eq!(f(1_852, BIG), 50_000_000);
        // At most 5 % of the order's value, never below the default.
        assert_eq!(f(1_852, 400_000_000), 20_000_000);
        assert_eq!(f(1_852, 100_000_000), 5_000_000);
        assert_eq!(f(1_852, 50_000_000), 3_500_000);
        assert_eq!(f(196, 100_000_000), 5_000_000);
        assert_eq!(f(1_852, 0), 3_500_000);
        assert_eq!(scaled_refund_tip(6_300_000, 12_600_000, 10_000, 100, BIG), 50_000_000);
        // A default above the cap stays.
        assert_eq!(scaled_refund_tip(30_000_000, 60_000_000, 500, 100, BIG), 60_000_000);
        // No floor, or no overflow at the extremes.
        assert_eq!(scaled_refund_tip(1_740_000, 3_500_000, 1_000, 0, BIG), 3_500_000);
        assert_eq!(scaled_refund_tip(u64::MAX, 3_500_000, u64::MAX, 100, u64::MAX), SCALED_REFUND_TIP_MAX);
        assert_eq!(scaled_refund_tip(0, 3_500_000, 1_000, 100, BIG), 3_500_000);
        // Every program's default at the relay floor is its own default.
        let floor = crate::tx::MIN_FEE_RATE;
        for t in tips_table().values() {
            assert_eq!(scaled_refund_tip(t.refund_fee, t.refund_tip, floor, floor, BIG), t.refund_tip);
        }
    }

    #[test]
    fn every_program_has_tips_covering_its_fees() {
        let programs: Vec<TemplateId> = TemplateId::ALL.into_iter().filter(|t| t.is_token()).collect();
        for id in &programs {
            let t = tips(*id).unwrap();
            assert_eq!(t.refund_tip, tip_for_fee(t.refund_fee), "{}", id.name());
            assert_eq!(t.keeper_tip, tip_for_fee(t.update_fee), "{}", id.name());
            assert!(t.refund_tip >= 2 * t.refund_fee && t.keeper_tip >= 2 * t.update_fee);
        }
        // every pair of programs has its pair tips (the pair kinds serve every program)
        for a in &programs {
            for b in &programs {
                let t = pair_tips(*a, *b).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(t.refund_tip, tip_for_fee(t.refund_fee), "{}", pair_tips_key(*a, *b));
                assert_eq!(t.keeper_tip, tip_for_fee(t.update_fee), "{}", pair_tips_key(*a, *b));
            }
        }
        assert_eq!(pair_tips_table().len(), programs.len() * programs.len());
    }
}
