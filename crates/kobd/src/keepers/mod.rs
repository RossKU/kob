//! Keepers (`docs/spec/matcher.md` §5, §1.2): permissionless maintenance paid by the orders' own
//! tips.
//!
//! # Jobs
//!
//! - Refund. Due at soft expiry, after 90 days idle, and for repeating entries (`KobIfdBid.refund`,
//!   `KobIfdAsk.settle(0)`). Paid by `refundTip`.
//! - Kill. An IOC / FOK order, pair orders included, is ended at `max(UTXO DAA, activeFrom) + 600`,
//!   the first block that allows it. Paid by `refundTip`.
//! - Close. An empty repeating `KobIfdAsk` (`amountLeft = 0`). Paid by `refundTip`.
//! - Sweep. The strays of the operator's own orders, in place: the order continues unchanged.
//!   Nobody else may move strays. It has no tip. Its fee comes from the order's carrier (a plain
//!   ask) or from the operator's funding.
//! - Release. An automatic creator lock after its time ([`lock_release`]): the tokens and the lock
//!   coin go back to the creator, and the keeper's own input comes back with a 0.01 KAS tip.
//!
//! Arming and trailing are not keeper jobs. An `update` reads its trigger evidence from a plain
//! resting fill of the same transaction. The matcher therefore arms and ratchets stops inside the
//! batches that fill their evidence (`crate::matcher::batch`, §4) and takes their `keeperTip`
//! there.
//!
//! Day orders need no special keeper. Conforming matchers stop at the placement record's UTC
//! `deadline` (§2.3) and the refund opens at `expiryDaa`. Repeat-IFD merges are fills and belong
//! to the matcher, which sequences them: one merge per entry per transaction, and the next exit
//! merges once the entry's continuation is accepted. Strays of other makers are only reported.
//!
//! Every job is built with `kob_protocol` builders, signed with the hot key and validated in the
//! v2.1.0 engine before submission, exactly like matcher batches.
//!
//! # Liveness under fee pressure
//!
//! See `docs/ops/executor.md`, "Fee policy".
//!
//! - A kill or refund whose tip pays it at the floor but not at its urgency's rate may be topped up
//!   from the operator's own funding, at most [`KeeperConfig::subsidy_max`] per job. The maker's
//!   outputs stay what the covenant requires.
//! - A kill or refund of this process that stays unaccepted is rebuilt at a higher rate
//!   ([`reprice`]) and replaced by the runner (`crate::matcher::run`).
//! - The subsidies of all jobs together are bounded by a rolling budget
//!   ([`KeeperConfig::subsidy_budget`] per [`KeeperConfig::subsidy_window_daa`], kept by the runner
//!   in a [`SubsidyBudget`], replacements included). They are also bounded by a number of
//!   subsidised jobs per step ([`KeeperConfig::subsidy_max_jobs`]). Once either is used up, jobs go
//!   at the rate their own tip pays.

pub mod lock_release;

use std::collections::{BTreeSet, VecDeque};

use kob_protocol::build::{build_with, Action, ForeignStrays, RefundOrder, SweepOrder};
use kob_protocol::state::*;
use kob_protocol::tx::{finalize, BuiltTx, FeeOptions, FinalizeOptions, KeyUtxo, OrderUtxo, SignedTx, TokenUtxo};
use kob_protocol::verify::{validate_signed, Validation};
use serde::{Deserialize, Serialize};

use crate::matcher::book::{outpoint, Clock, CovId, ListedOrder, Outpoint};
use crate::matcher::chain::UNACCEPTED_DAA;
use crate::matcher::lower::budgets;
use crate::matcher::wallet::Signer;

/// Keeper settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct KeeperConfig {
    /// Kept for configuration files (refunds use the exact refund time).
    pub safety_margin: u64,
    /// The lowest fee rate, sompi per gram (the floor every job may fall back to).
    pub fee_rate: u64,
    /// The tick's fee rates (`crate::fee`, set by the runner from the node's estimate).
    ///
    /// A job is built at its kind's urgency ([`JobKind::urgency`]), held to the total cap, and a
    /// paid job is lowered to the highest rate its tip still pays (not below `fee_rate`). The
    /// default (the floor everywhere, no cap) builds every job at `fee_rate`.
    pub fees: crate::fee::FeeRates,
    /// Build refund, kill and close jobs.
    pub refund: bool,
    /// Sweep strays of the operator's own orders in place: the order continues unchanged
    /// (`SweepOrder`).
    pub sweep_own_strays: bool,
    /// Release the automatic creator locks that are due (`lock_release`), for their tip.
    pub release_locks: bool,
    /// Return an order's proven FOREIGN strays to its maker inside the refund, kill or close that
    /// ends it. Foreign strays are tokens other than the order's own (`matcher.md` §1.2).
    ///
    /// This is permissionless: their programs authorise them with any spend of the order, and no
    /// refund path reads another token. After the order ends nothing could move them again. The
    /// maker's own token strays are never touched. Every refund path refuses them, and only the
    /// maker's cancel or sweep moves them. The extra inputs cost fee out of the refund tip, so a
    /// job that does not pay with them is built without them.
    pub return_foreign_strays: bool,
    /// Smallest profit (tip − fee, sompi) a job must make.
    pub min_profit: i64,
    /// Most jobs per tick.
    pub max_jobs: usize,
    /// Most orders a tick attempts a job for, successful or not. A dust order is an attempt that
    /// yields no job. One attempt may build several transactions: up to two unsigned ones to price
    /// the rate, and up to five signed and engine-validated ones (subsidised, plain, and three
    /// without the funding or the foreign strays). A signed build costs about 1.6 ms of CPU.
    pub max_attempts: usize,
    /// Validate each signed job in the engine.
    pub validate: bool,
    /// Operator fee subsidy (`docs/ops/executor.md`, "Fee policy"): the most sompi of its own
    /// funding the operator adds to ONE kill or refund.
    ///
    /// It applies to a job whose refund tip pays it at the floor but not at its urgency's rate, so
    /// the job still goes at that rate (within `fees.max_tx_fee` and the policy's highest rate).
    /// The order's outputs are what the covenant requires whatever the fee (the maker gets `value -
    /// refundTip`). The top-up only comes out of the operator's P2PK funding inputs. 0: off, and
    /// the job goes at the highest rate its tip pays. Closes and sweeps are never subsidised.
    ///
    /// An executor started from the command line subsidises by default: [`DEFAULT_SUBSIDY_MAX`] a
    /// job within [`DEFAULT_SUBSIDY_BUDGET`] a day (`--keeper-subsidy-max-kas`).
    /// `KeeperConfig::default` is 0, the library's value for a caller that sets no
    /// subsidy (the tests, an embedding); [`LivenessArgs`] sets the executor's.
    pub subsidy_max: u64,
    /// The most sompi of subsidy ([`KeeperConfig::subsidy_max`]) all jobs together may take within
    /// any [`KeeperConfig::subsidy_window_daa`] DAA.
    ///
    /// The runner keeps the rolling window in a [`SubsidyBudget`], with the subsidy added by
    /// replacements included. [`tick`] alone never hands out more than this in one tick. Once it is
    /// used up, kills and refunds go at the highest rate their own tip pays, as with `subsidy_max =
    /// 0`. 0: no subsidy at all.
    ///
    /// Without the budget, a flood of small IOC / GTD orders whose tips pay only the floor would
    /// drain the operator's funding `subsidy_max` at a time. They expire under fee pressure, which
    /// a miner can create and collect.
    pub subsidy_budget: u64,
    /// The rolling window of [`KeeperConfig::subsidy_budget`], in DAA (10 per second; 0 is taken as
    /// 1).
    pub subsidy_window_daa: u64,
    /// The most kills and refunds one runner step subsidises, new jobs and replacements that add
    /// subsidy together. A burst of due orders cannot take the whole window's budget in one step.
    /// 0: no subsidy.
    pub subsidy_max_jobs: usize,
    /// Replace-by-fee of the operator's own stuck kills and refunds (`crate::matcher::run`).
    ///
    /// A kill or refund this process submitted that no chain block accepted after this many DAA is
    /// rebuilt at a higher rate and resubmitted with `submitTransactionReplacement`.
    pub replace_after_daa: u64,
    /// Most replacements of one kill or refund (0: never replace).
    pub max_replacements: u32,
    /// The weighted selection of this tick (`docs/spec/matcher.md` §3.6,
    /// [`crate::matcher::select`]), set by the runner every step.
    ///
    /// With `None` (the default), or a share of one, every due job is built. With a share below
    /// one, the jobs due for less than `max_defer_daa` are sampled, weighted by their tip per byte.
    /// The others wait for the next tick, and another keeper usually takes them meanwhile.
    pub select: Option<crate::matcher::select::TickSelect>,
}

impl Default for KeeperConfig {
    fn default() -> Self {
        KeeperConfig {
            safety_margin: 5,
            fee_rate: 100,
            fees: crate::fee::FeeRates::default(),
            refund: true,
            sweep_own_strays: false,
            release_locks: true,
            return_foreign_strays: false,
            min_profit: 0,
            max_jobs: 32,
            max_attempts: 128,
            validate: true,
            subsidy_max: 0,
            subsidy_budget: DEFAULT_SUBSIDY_BUDGET,
            subsidy_window_daa: DEFAULT_SUBSIDY_WINDOW_DAA,
            subsidy_max_jobs: DEFAULT_SUBSIDY_MAX_JOBS,
            replace_after_daa: 100,
            max_replacements: 0,
            select: None,
        }
    }
}

/// The executor's default [`KeeperConfig::subsidy_max`], 0.05 KAS a job (`--keeper-subsidy-max-kas`;
/// the subsidy is on by default, at most [`DEFAULT_SUBSIDY_BUDGET`] a
/// day). `KeeperConfig::default` has 0.
pub const DEFAULT_SUBSIDY_MAX: u64 = 5_000_000;
/// Default [`KeeperConfig::subsidy_budget`]: 1 KAS.
pub const DEFAULT_SUBSIDY_BUDGET: u64 = 100_000_000;
/// Default [`KeeperConfig::subsidy_window_daa`]: 864,000 DAA, 24 hours at 10 blocks per second.
///
/// With the default budget the operator adds at most 1 KAS a day to kills and refunds.
pub const DEFAULT_SUBSIDY_WINDOW_DAA: u64 = 864_000;
/// Default [`KeeperConfig::subsidy_max_jobs`].
pub const DEFAULT_SUBSIDY_MAX_JOBS: usize = 8;

/// Command-line options of the keepers' liveness under fee pressure (`kobd --executor`, `keep`,
/// `match --keep`).
#[derive(clap::Args, Debug, Clone)]
pub struct LivenessArgs {
    /// Keepers: the most KAS of its own funding the operator adds to the fee of ONE kill or refund
    /// whose refund tip pays it at the floor but not at its urgency's rate (the maker's outputs
    /// never change; still within `--fee-max-rate` and `--fee-max-tx-kas`). 0: never (the job goes
    /// at the highest rate its tip pays). On by default: 0.05 KAS a
    /// job, at most 1 KAS a day (`--keeper-subsidy-budget-kas`).
    #[arg(long, default_value_t = DEFAULT_SUBSIDY_MAX as f64 / 100_000_000.0)]
    pub keeper_subsidy_max_kas: f64,
    /// Keepers: the most KAS of its own funding the operator adds to kills and refunds ALTOGETHER
    /// (replacements included) within any `--keeper-subsidy-window-daa` (a rolling window, kept in
    /// the data directory: a restart continues it). By default at most 1 KAS a day. Once it is used
    /// up, jobs go at the highest rate their own tip pays until older subsidies leave the window.
    /// 0: never subsidise.
    #[arg(long, default_value_t = DEFAULT_SUBSIDY_BUDGET as f64 / 100_000_000.0)]
    pub keeper_subsidy_budget_kas: f64,
    /// Keepers: the rolling window of `--keeper-subsidy-budget-kas`, DAA (10 per second; 864,000 =
    /// 24 hours, 36,000 = one hour).
    #[arg(long, default_value_t = DEFAULT_SUBSIDY_WINDOW_DAA)]
    pub keeper_subsidy_window_daa: u64,
    /// Keepers: the most kills and refunds subsidised per tick (new jobs and replacements
    /// together). 0: never subsidise.
    #[arg(long, default_value_t = DEFAULT_SUBSIDY_MAX_JOBS)]
    pub keeper_subsidy_max_jobs: usize,
    /// Keepers: a kill or refund this process submitted that is still unaccepted after this many
    /// DAA (10 per second) is rebuilt at a higher rate and replaced
    /// (`submitTransactionReplacement`).
    #[arg(long, default_value_t = 100)]
    pub keeper_replace_after_daa: u64,
    /// Keepers: most replacements of one kill or refund (0: never replace; then a stuck one waits
    /// for the pending timeout).
    #[arg(long, default_value_t = 3)]
    pub keeper_max_replacements: u32,
}

impl LivenessArgs {
    /// Sets the liveness options of `cfg`.
    pub fn apply(&self, cfg: &mut KeeperConfig) -> Result<(), String> {
        let k = self.keeper_subsidy_max_kas;
        if !k.is_finite() || !(0.0..=1e9).contains(&k) {
            return Err(format!("--keeper-subsidy-max-kas {k} is not an amount of KAS"));
        }
        cfg.subsidy_max = (k * 100_000_000.0).round() as u64;
        let b = self.keeper_subsidy_budget_kas;
        if !b.is_finite() || !(0.0..=1e9).contains(&b) {
            return Err(format!("--keeper-subsidy-budget-kas {b} is not an amount of KAS"));
        }
        cfg.subsidy_budget = (b * 100_000_000.0).round() as u64;
        if self.keeper_subsidy_window_daa == 0 {
            return Err("--keeper-subsidy-window-daa must be at least 1".into());
        }
        cfg.subsidy_window_daa = self.keeper_subsidy_window_daa;
        cfg.subsidy_max_jobs = self.keeper_subsidy_max_jobs;
        cfg.replace_after_daa = self.keeper_replace_after_daa.max(1);
        cfg.max_replacements = self.keeper_max_replacements;
        Ok(())
    }
}

/// Kind of keeper job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JobKind {
    /// Ends an IOC / FOK order.
    Kill,
    /// Returns an order's funds to its maker.
    Refund,
    /// Closes an empty repeating `KobIfdAsk`.
    Close,
    /// Returns the strays of the operator's own order, which continues unchanged.
    Sweep,
}

impl JobKind {
    /// How soon the job should be accepted (`crate::fee`).
    ///
    /// A kill ends an IOC / FOK order at its deadline (high), a refund returns a maker's funds
    /// (normal), and a close or a sweep is housekeeping (low).
    pub fn urgency(self) -> crate::fee::Urgency {
        use crate::fee::Urgency;
        match self {
            JobKind::Kill => Urgency::High,
            JobKind::Refund => Urgency::Normal,
            JobKind::Close | JobKind::Sweep => Urgency::Low,
        }
    }

    /// Whether the operator may top up the job's fee from its own funding
    /// ([`KeeperConfig::subsidy_max`]) and replace it when it is stuck
    /// ([`KeeperConfig::max_replacements`]).
    ///
    /// That holds for a kill (an IOC / FOK must end at its deadline) and a refund (a maker's funds
    /// go back), never for a close or a sweep (housekeeping).
    pub fn liveness(self) -> bool {
        matches!(self, JobKind::Kill | JobKind::Refund)
    }

    /// Lowercase name of the kind: `kill`, `refund`, `close` or `sweep`.
    pub fn name(self) -> &'static str {
        match self {
            JobKind::Kill => "kill",
            JobKind::Refund => "refund",
            JobKind::Close => "close",
            JobKind::Sweep => "sweep",
        }
    }
}

/// A signed, validated keeper transaction.
#[derive(Clone, Debug)]
pub struct Job {
    /// Kind of the job.
    pub kind: JobKind,
    /// Covenant id of the order the job serves.
    pub order: CovId,
    /// The build request.
    pub action: Action,
    /// The built transaction.
    pub built: BuiltTx,
    /// The signed transaction.
    pub signed: SignedTx,
    /// Engine validation of the signed transaction (`None` when validation is off).
    pub validation: Option<Validation>,
    /// Operator profit: change − funding (sompi).
    pub profit: i64,
    /// Sompi of the operator's own funding the fee took beyond the refund tip
    /// ([`KeeperConfig::subsidy_max`]). 0 for a job its tip pays.
    pub subsidy: u64,
    /// Outpoints the transaction spends.
    pub spends: BTreeSet<Outpoint>,
    /// Whether the weighted selection could have left the job out in this tick: a kill, refund or
    /// close due for less than `max_defer_daa` (`docs/spec/matcher.md` §3.6).
    ///
    /// Only such jobs move the keepers' share (`crate::matcher::select::StepTally`). An overdue
    /// job and a sweep are false, and so is every job when the selection is off.
    pub optional: bool,
}

/// Snapshot the keepers work on.
pub struct KeeperInput {
    /// The book's orders.
    pub orders: Vec<ListedOrder>,
    /// The chain clock.
    pub clock: Clock,
    /// The operator's funding coins, accepted ones (the node's UTXO set). Each funds at most one job
    /// of the tick ([`tick`]).
    pub funding: Vec<KeyUtxo>,
    /// Orders no job is built for in this tick.
    pub excluded: BTreeSet<CovId>,
    /// Order outpoints no job is built for in this tick.
    pub excluded_outpoints: BTreeSet<Outpoint>,
    /// (order, order outpoint) pairs an earlier tick found unprofitable at their fixed tip. They
    /// are not built again while the outpoint stands. The runner keeps the set from
    /// [`KeeperReport::unprofitable`].
    pub known_unprofitable: BTreeSet<(CovId, Outpoint)>,
}

/// Result of a keeper tick.
#[derive(Debug, Default)]
pub struct KeeperReport {
    /// The jobs built, in build order.
    pub jobs: Vec<Job>,
    /// Orders with strays the operator may not sweep (reported for monitoring).
    pub foreign_strays: Vec<CovId>,
    /// Orders skipped, with the reason.
    pub skipped: Vec<(CovId, String)>,
    /// Jobs built and found unprofitable at the order's fixed tip (for
    /// [`KeeperInput::known_unprofitable`]).
    pub unprofitable: Vec<(CovId, Outpoint)>,
    /// Jobs that could not be built, signed or validated: (order, order outpoint).
    ///
    /// Causes are a refund tip above the order's value and a token program that refuses to move the
    /// custody. The runner leaves the outpoint out of the next ticks with a growing backoff
    /// (`excluded_outpoints`). Unbuildable orders then cannot eat the attempt budget of every tick
    /// and starve the buildable kills and refunds queued behind them.
    pub failed: Vec<(CovId, Outpoint)>,
    /// Weighted selection ([`KeeperConfig::select`]): the number of due jobs the sample chose from.
    pub sampled: usize,
    /// Of `sampled`, the jobs it took.
    pub taken: usize,
    /// Jobs built because they were due for `max_defer_daa` (the starvation bound).
    pub overdue: usize,
    /// The orders whose jobs it left for later.
    pub deferred: Vec<CovId>,
}

/// What one keeper tick may still hand out as operator subsidy ([`tick_with_subsidy`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubsidyAllowance {
    /// Sompi, all jobs of the tick together.
    pub sompi: u64,
    /// Subsidised jobs.
    pub jobs: usize,
}

impl SubsidyAllowance {
    /// The allowance of a tick without a runner: one window's budget and the per-step job cap.
    pub fn of(cfg: &KeeperConfig) -> Self {
        SubsidyAllowance { sompi: cfg.subsidy_budget, jobs: cfg.subsidy_max_jobs }
    }

    /// The most subsidy the next job may take (0 when the allowance is used up).
    pub fn per_job(&self, cfg: &KeeperConfig) -> u64 {
        if self.jobs == 0 {
            0
        } else {
            cfg.subsidy_max.min(self.sompi)
        }
    }

    /// Takes one job's subsidy out of the allowance (nothing for a job its tip pays).
    pub fn take(&mut self, subsidy: u64) {
        if subsidy > 0 {
            self.sompi = self.sompi.saturating_sub(subsidy);
            self.jobs = self.jobs.saturating_sub(1);
        }
    }
}

/// The operator subsidies of a rolling window ([`KeeperConfig::subsidy_budget`]), kept by the
/// runner across ticks and replacements.
///
/// It holds the virtual DAA score, the sompi and the local time of every subsidy charged. A charge
/// counts for a full window of the chain's DAA score, and for at least a full window and at most two
/// of the local clock, at [`DAA_PER_SEC`]. So one DAA score far ahead, from a node that lies or
/// glitches, neither erases the charges before it nor keeps its own one counting for longer than
/// two windows of local time. A subsidy is charged when its
/// transaction is submitted, also without a verdict since it may be accepted. A replacement charges
/// only the increase. A transaction that never makes it into a block is not refunded, so the total
/// charged is at least what the operator actually paid. The Executor keeps the window in a small
/// file next to its database ([`SubsidyBudget::save`]), so a restart continues it instead of
/// granting a new budget.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsidyBudget {
    spends: VecDeque<Spend>,
    /// The saved window exists but did not read: nothing is left until it does
    /// ([`SubsidyBudget::reread`]).
    #[serde(skip)]
    unreadable: bool,
}

/// DAA scores per second of the local clock (Kaspa's 10 blocks per second), for the window of a
/// [`SubsidyBudget`] in local time.
pub const DAA_PER_SEC: u64 = 10;

/// One charge of a [`SubsidyBudget`]: `[daa, sompi, unix seconds]` in its file.
///
/// A file written before the local time was kept holds `[daa, sompi]`. Such a charge counts by its
/// DAA score alone, as it did then.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SpendWire", into = "(u64, u64, u64)")]
struct Spend {
    daa: u64,
    sompi: u64,
    /// Local unix seconds of the charge (0: unknown, an older file).
    secs: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SpendWire {
    Timed(u64, u64, u64),
    Daa(u64, u64),
}

impl From<SpendWire> for Spend {
    fn from(w: SpendWire) -> Self {
        match w {
            SpendWire::Timed(daa, sompi, secs) => Spend { daa, sompi, secs },
            SpendWire::Daa(daa, sompi) => Spend { daa, sompi, secs: 0 },
        }
    }
}

impl From<Spend> for (u64, u64, u64) {
    fn from(s: Spend) -> Self {
        (s.daa, s.sompi, s.secs)
    }
}

impl Spend {
    /// Whether the charge counts in the window of `w` DAA that ends at `daa` and local time `now`.
    ///
    /// It counts while the chain says it is within the window, but only for two windows of local
    /// time, and always for one.
    fn counts(&self, w: u64, daa: u64, now: u64) -> bool {
        let by_chain = self.daa.saturating_add(w) > daa;
        if self.secs == 0 {
            return by_chain;
        }
        let secs = w.div_ceil(DAA_PER_SEC);
        now < self.secs.saturating_add(secs) || (by_chain && now < self.secs.saturating_add(secs.saturating_mul(2)))
    }
}

impl SubsidyBudget {
    /// The window saved at `path` (none: an empty window). An unreadable file is an error, and the
    /// caller starts empty and says so.
    pub fn load(path: &std::path::Path) -> Result<SubsidyBudget, String> {
        match std::fs::read_to_string(path) {
            Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SubsidyBudget::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The window of a saved file that did not read: no subsidy at all until
    /// [`SubsidyBudget::reread`] reads it. A restart therefore never grants a fresh budget.
    pub fn unreadable() -> SubsidyBudget {
        SubsidyBudget { unreadable: true, ..SubsidyBudget::default() }
    }

    /// Whether the window is [`SubsidyBudget::unreadable`].
    pub fn is_unreadable(&self) -> bool {
        self.unreadable
    }

    /// An unreadable window loads `path` again. True when it reads now (and replaces this one).
    pub fn reread(&mut self, path: &std::path::Path) -> bool {
        if !self.unreadable {
            return false;
        }
        match SubsidyBudget::load(path) {
            Ok(b) => {
                *self = b;
                true
            }
            Err(_) => false,
        }
    }

    /// Writes the window to `path` (atomically: a temporary file renamed over it). An unreadable
    /// window is never written over the file it could not read.
    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        if self.unreadable {
            return Err(format!("{}: not overwritten, it did not read", path.display()));
        }
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Sompi charged within the window that ends at `daa` and at the local unix time `now`.
    ///
    /// Charges at a later DAA score count too: they come from before a node switch to one that is
    /// behind.
    pub fn spent(&self, cfg: &KeeperConfig, daa: u64, now: u64) -> u64 {
        let w = cfg.subsidy_window_daa.max(1);
        self.spends.iter().filter(|s| s.counts(w, daa, now)).fold(0u64, |a, s| a.saturating_add(s.sompi))
    }

    /// What the window ending at `daa` and `now` still allows.
    pub fn left(&self, cfg: &KeeperConfig, daa: u64, now: u64) -> u64 {
        if self.unreadable {
            return 0;
        }
        cfg.subsidy_budget.saturating_sub(self.spent(cfg, daa, now))
    }

    /// Records `sompi` of subsidy at `daa` and the local unix time `now`, and forgets the charges
    /// that left the window.
    pub fn charge(&mut self, cfg: &KeeperConfig, daa: u64, now: u64, sompi: u64) {
        let w = cfg.subsidy_window_daa.max(1);
        self.spends.retain(|s| s.counts(w, daa, now));
        if sompi == 0 {
            return;
        }
        match self.spends.back_mut() {
            Some(s) if s.daa == daa && s.secs != 0 => {
                s.sompi = s.sompi.saturating_add(sompi);
                s.secs = s.secs.max(now);
            }
            _ => self.spends.push_back(Spend { daa, sompi, secs: now }),
        }
    }
}

/// Cheap lower bound of what a refund of `o` costs in fees.
///
/// It covers the order input and its payout output at the standard mass floor (twice the size),
/// without a funding input. A keeper builds a refund without one when the funded one does not pay.
/// A refund tip below the bound can never be profitable, so the transaction is not even built.
fn refund_fee_floor(o: &ListedOrder, cfg: &KeeperConfig) -> i64 {
    use crate::matcher::candidate::{redeem_len, INPUT_BYTES, OUTPUT_BYTES};
    let bytes = INPUT_BYTES + redeem_len(o.order.state.template_id()) + OUTPUT_BYTES;
    (cfg.fee_rate.saturating_mul(2 * bytes)).min(i64::MAX as u64) as i64
}

fn typed_order(o: &ListedOrder) -> OrderUtxo<AnyState> {
    o.order.clone()
}

/// The kind of job that ends an order at `daa` and the DAA score it is due from (`None`: not due).
pub fn refund_job(o: &ListedOrder, daa: u64) -> Option<(JobKind, u64)> {
    let udaa = o.utxo_daa();
    // The refund time adds to chain-supplied fields. A state the numeric gate refuses has none, and
    // the tick sorts every order by it before the gate.
    if udaa == UNACCEPTED_DAA || udaa > i64::MAX as u64 || crate::sanity::check(&o.order.state).is_err() {
        return None;
    }
    let due = o.order.state.refund_due(udaa as i64)?;
    if due < 0 || (daa as i64) < due {
        return None;
    }
    // An IOC / FOK leaves at the priority rate whatever ends it: the kill time, or its own expiry
    // before that.
    //
    // Wallets give an IOC / FOK `expiryDaa` = start + 300 DAA, before the covenant kill time start
    // + 600, so its end is always the expiry. Measurements: docs/ops/executor.md, "Fee policy".
    let kind = match &o.base_state() {
        AnyState::KobIfdAsk(s) if s.amount_left == 0 => JobKind::Close,
        AnyState::KobAsk(s) if s.tif != TIF_GTC => JobKind::Kill,
        AnyState::KobBid(s) if s.tif != TIF_GTC => JobKind::Kill,
        // A pair order is refunded (an IOC / FOK one killed) like an ask: its custodies go back to
        // the maker (a sell-first entry's A custody and B prefund at their own indices). Its strays
        // are never returned here. Strays of either token move only with the maker's cancel or a
        // sweep.
        AnyState::KobPair(s) if s.tif != TIF_GTC => JobKind::Kill,
        _ => JobKind::Refund,
    };
    Some((kind, due as u64))
}

/// A sweep IN PLACE of one of the operator's own orders.
///
/// The order continues unchanged (same state, covenant id and custody; a `SWEEP` record keeps it
/// listed) and its strays go back to the operator, the maker. The sweep moves the strays of the
/// order's token (a pair order's: either token) that share one extension commitment, and its proven
/// foreign strays, each within the program's token inputs. A later tick sweeps whatever does not
/// fit. Only a plain ask may pay from its carrier. Every other kind needs the funding.
fn sweep_request(o: &ListedOrder, funding: Option<&KeyUtxo>, fee: &FeeOptions) -> Option<SweepOrder> {
    let carrier_pays = matches!(o.order.state, AnyState::KobAsk(_) | AnyState::KobAskKron(_));
    if funding.is_none() && !carrier_pays {
        return None;
    }
    // Token inputs one transfer of that token may carry: the program's, or 4 (the smallest) when
    // unknown.
    let slots = |tok: [u8; 32]| -> usize {
        let hash = if tok == o.order.state.token_cov_id() {
            o.order.state.token_tpl_hash()
        } else {
            o.order.state.pair_tokens().filter(|x| x.b.cov_id == tok).map(|x| x.b.tpl_hash)
        };
        hash.and_then(|h| kob_protocol::artifacts::token_template_by_hash(&h)).map(|t| t.slots.0).unwrap_or(4)
    };
    let mut strays: Vec<TokenUtxo> = vec![];
    for tok in o.strays.iter().filter_map(|s| s.utxo.covenant_id).collect::<BTreeSet<_>>() {
        // A twin of a custody (a unit with exactly a custody's state at another outpoint) is never
        // swept: the builder refuses it, which would hold every other stray of the token for ever. It is
        // left where it is.
        let twin = |s: &TokenUtxo| {
            [o.custody.as_ref(), o.custody_b.as_ref()]
                .into_iter()
                .flatten()
                .any(|c| c.utxo.covenant_id == s.utxo.covenant_id && c.state == s.state)
        };
        let group: Vec<&TokenUtxo> =
            o.strays.iter().filter(|s| s.utxo.covenant_id == Some(tok) && s.state.is_plain() && !twin(s)).collect();
        let Some(first) = group.first() else { continue };
        let ext = first.state.extension();
        let cap = slots(tok);
        strays.extend(group.into_iter().filter(|s| s.state.extension() == ext).take(cap).cloned());
    }
    let foreign = returnable_foreign(o);
    if strays.is_empty() && foreign.is_empty() {
        return None;
    }
    Some(SweepOrder {
        order: typed_order(o),
        strays,
        foreign,
        funding: funding.cloned().into_iter().collect(),
        change: None,
        token_carrier: None,
        lock_time: 0,
        records: vec![],
        fee: fee.clone(),
    })
}

/// Checks that a keeper request pays only the operator (`operator`, the signer's key): every
/// funding input is the operator's and the change (or, without one, where the builder sends it)
/// is the operator's key.
///
/// A request read back from disk (the in-flight journal) that names another key is never signed.
pub fn operator_only(action: &Action, operator: [u8; 32]) -> Result<(), String> {
    let (funding, change, default) = match action {
        // The refund builder's change without a key: the first funding input's.
        Action::RefundOrder(r) => (&r.funding, r.change, r.funding.first().map(|f| f.pubkey)),
        // The sweep builder's: the maker's.
        Action::SweepOrder(r) => (&r.funding, r.change, Some(r.order.state.maker())),
        _ => return Err("not a keeper request".into()),
    };
    if let Some(f) = funding.iter().find(|f| f.pubkey != operator) {
        return Err(format!("a funding input pays to {}, not the operator's key", kob_protocol::json::to_hex(&f.pubkey)));
    }
    match change.or(default.filter(|_| !funding.is_empty())) {
        Some(c) if c != operator => Err(format!("the change goes to {}, not the operator's key", kob_protocol::json::to_hex(&c))),
        _ => Ok(()),
    }
}

/// Builds, signs and validates a job.
///
/// The budget table is exact over every generated shape. A budget one unit short is retried once
/// with one unit of slack, as a logged and counted safety net
/// ([`crate::matcher::lower::budget_slack_retries`], 0 in every test).
fn finish(
    action: Action,
    signer: &dyn Signer,
    validate: bool,
    funding: &[KeyUtxo],
    max_tx_fee: u64,
) -> Result<(BuiltTx, SignedTx, Option<Validation>, i64), String> {
    operator_only(&action, signer.pubkey())?;
    match finish_with(&action, signer, validate, funding, 0, max_tx_fee) {
        Err(e) if e.contains("ExceededCommittedScriptUnits") => {
            crate::matcher::lower::note_budget_slack("keeper job", &e);
            finish_with(&action, signer, validate, funding, 1, max_tx_fee)
        }
        r => r,
    }
}

fn finish_with(
    action: &Action,
    signer: &dyn Signer,
    validate: bool,
    funding: &[KeyUtxo],
    slack: u16,
    max_tx_fee: u64,
) -> Result<(BuiltTx, SignedTx, Option<Validation>, i64), String> {
    let with_slack = move |role: &str| budgets(role).map(|b| b.saturating_add(slack));
    let built = build_with(action, &with_slack).map_err(|e| e.to_string())?;
    // Every job, the opt-in sweep included, at every rate: nothing is signed above the bound
    // (finding R8FX2-1). A funded job's change is the operator's.
    crate::fee::check_fee_bound(&built, max_tx_fee, !funding.is_empty())?;
    let sigs = signer.sign(&built)?;
    let signed = finalize(&built, &sigs, FinalizeOptions::default()).map_err(|e| e.to_string())?;
    let v = if validate { Some(validate_signed(&signed).map_err(|e| format!("engine rejected: {e}"))?) } else { None };
    let change = built.fee.change_output.map(|i| built.tx.outputs[i as usize].value).unwrap_or(0);
    let f: u64 = funding.iter().map(|k| k.utxo.amount).sum();
    Ok((built, signed, v, change as i64 - f as i64))
}

/// The fee rates a job may be built at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JobRate {
    /// What the job's own tip pays ([`job_rate`]).
    plain: u64,
    /// A higher rate the operator's subsidy reaches ([`KeeperConfig::subsidy_max`]). It is tried
    /// first, and `plain` is used when it does not build or costs more than the subsidy.
    subsidised: Option<u64>,
}

/// The least profit a subsidised job may make: the operator pays at most `cap` of the fee out of
/// its own funding. `cap` is `subsidy_max` within what the budget still allows.
fn subsidy_floor(cap: u64) -> i64 {
    -(cap.min(i64::MAX as u64) as i64)
}

/// The fee rate a job is built at (`crate::fee`).
///
/// It is the job's urgency rate, held to the total cap and, for a paid job, to the highest rate its
/// tip still pays (at least the floor). The rate is priced from an unsigned build at the floor and
/// checked with one at the rate found (none while the urgency's rate is the floor). A job that does
/// not build or pay there goes at the floor.
///
/// A kill or refund with funding whose tip pays the job at the floor but not at its urgency's rate
/// may also get a subsidised rate ([`KeeperConfig::subsidy_max`]). It is the highest rate up to its
/// urgency's (within the total cap) at which the operator's funding adds at most `cap`
/// (`subsidy_max` within the budget left) to the tip. An order whose tip does not pay even the
/// floor is never subsidised, so a maker cannot make the operator pay for its order's end.
fn job_rate(action: &Action, kind: JobKind, cfg: &KeeperConfig, funding: &[KeyUtxo], cap: u64) -> JobRate {
    let floor = cfg.fees.floor_of(cfg.fee_rate);
    let want = cfg.fees.rate(kind.urgency(), cfg.fee_rate);
    let flat = JobRate { plain: floor, subsidised: None };
    if want <= floor {
        return flat;
    }
    let funded: u64 = funding.iter().map(|k| k.utxo.amount).sum();
    let paid = kind != JobKind::Sweep;
    let profit_at = |a: &Action| -> Option<(u64, i64)> {
        let built = build_with(a, &budgets).ok()?;
        let change = built.fee.change_output.map(|i| built.tx.outputs[i as usize].value).unwrap_or(0);
        Some((built.fee.fee, change as i64 - funded as i64))
    };
    let fits = |fee: u64| cfg.fees.max_tx_fee == 0 || fee <= cfg.fees.max_tx_fee;
    let mut a = action.clone();
    crate::fee::set_rate(&mut a, floor);
    let Some((fee0, profit0)) = profit_at(&a) else { return flat };
    let rate = cfg.fees.priced(want, floor, fee0, paid.then_some(profit0), cfg.min_profit);
    let plain = if rate <= floor {
        floor
    } else {
        crate::fee::set_rate(&mut a, rate);
        match profit_at(&a) {
            Some((fee, profit)) if (!paid || profit >= cfg.min_profit) && fits(fee) => rate,
            _ => floor,
        }
    };
    let subsidised = (kind.liveness() && cap > 0 && !funding.is_empty() && profit0 >= cfg.min_profit)
        .then(|| cfg.fees.priced(want, floor, fee0, Some(profit0), subsidy_floor(cap).min(cfg.min_profit)))
        .filter(|r| *r > plain);
    JobRate { plain, subsidised }
}

/// A kill or refund the runner rebuilds at `rate` to replace its stuck transaction
/// (`submitTransactionReplacement`).
///
/// The request is the same (the same order inputs, lock time and funding), plus `extra` funding
/// when the request has none and the operator subsidises, since the tip alone may not pay the
/// higher rate. The rate is lowered to the total cap. It is an error when:
///
/// - the build pays no more than `above`, the stuck transaction's rate, since a replacement must
///   pay a higher one;
/// - the build costs the operator more than [`KeeperConfig::subsidy_max`], or, without a subsidy,
///   leaves less than `min_profit`;
/// - the transaction does not build or validate.
///
/// The maker's outputs are the covenant's whatever the rate. The runner lowers `subsidy_max` to the
/// job's subsidy so far plus what the rolling budget still allows ([`SubsidyBudget`]). 0 then means
/// the job's own tip alone pays.
pub fn reprice(
    kind: JobKind,
    order: CovId,
    action: &Action,
    rate: u64,
    above: u64,
    extra: Option<&KeyUtxo>,
    cfg: &KeeperConfig,
    signer: &dyn Signer,
) -> Result<Job, String> {
    if !kind.liveness() {
        return Err(format!("a {} is never replaced", kind.name()));
    }
    // Checked before the operator's funding is added: the journaled request must already pay only
    // the operator.
    operator_only(action, signer.pubkey())?;
    let mut action = action.clone();
    if let (Action::RefundOrder(r), Some(f)) = (&mut action, extra) {
        if r.funding.is_empty() && cfg.subsidy_max > 0 && f.pubkey == signer.pubkey() {
            r.funding.push(f.clone());
            r.change = r.change.or(Some(signer.pubkey()));
        }
    }
    let funding: Vec<KeyUtxo> = match &action {
        Action::RefundOrder(r) => r.funding.clone(),
        _ => return Err("not a refund request".into()),
    };
    let min_ok = if cfg.subsidy_max > 0 { subsidy_floor(cfg.subsidy_max).min(cfg.min_profit) } else { cfg.min_profit };
    let floor = cfg.fees.floor_of(cfg.fee_rate);
    let mut rate = rate.max(floor);
    for _ in 0..2 {
        if rate <= above {
            return Err(format!("no rate above {above} fits the fee cap"));
        }
        crate::fee::set_rate(&mut action, rate);
        let (built, signed, validation, profit) = finish(action.clone(), signer, cfg.validate, &funding, cfg.fees.max_tx_fee)?;
        if let Some(r) = cfg.fees.capped(rate, built.fee.fee, floor) {
            rate = r;
            continue;
        }
        if cfg.fees.max_tx_fee > 0 && built.fee.fee > cfg.fees.max_tx_fee {
            return Err(format!("fee {} above the cap {}", built.fee.fee, cfg.fees.max_tx_fee));
        }
        if profit < min_ok {
            return Err(format!("the fee at {rate} sompi/g costs the operator {} (most {})", -profit, -min_ok));
        }
        let spends = spends_of(&built);
        let subsidy = if profit < 0 { profit.unsigned_abs() } else { 0 };
        return Ok(Job { kind, order, action, built, signed, validation, profit, subsidy, spends, optional: false });
    }
    Err(format!("no rate above {above} fits the fee cap"))
}

/// The foreign strays of an order one transaction can move.
///
/// Per token, these are the plain UTXOs that share the first one's extension commitment, within the
/// program's token inputs. The rest wait for a later transaction.
fn returnable_foreign(o: &ListedOrder) -> Vec<ForeignStrays> {
    o.foreign
        .iter()
        .filter_map(|g| {
            let cap = g.token.program.token_slots()?.0;
            let first = g.utxos.iter().find(|s| s.state.is_plain())?;
            let ext = first.state.extension();
            let utxos: Vec<TokenUtxo> =
                g.utxos.iter().filter(|s| s.state.is_plain() && s.state.extension() == ext).take(cap).cloned().collect();
            Some(ForeignStrays { token: g.token.clone(), utxos })
        })
        .collect()
}

/// Whether the order's bought-custody is what its refund needs: none when it holds none, else the
/// one live UTXO holding exactly `bought`.
fn bought_ok(o: &ListedOrder) -> bool {
    match (o.order.state.bought_custody(), &o.bought_custody) {
        (None, None) => true,
        (Some(b), Some(c)) => c.state.amount() == b && c.state.owner() == o.id(),
        _ => false,
    }
}

/// Drops the foreign strays a keeper refund would return. `false` when it returns none.
fn strip_foreign(a: &mut Action) -> bool {
    match a {
        Action::RefundOrder(r) if !r.foreign.is_empty() => {
            r.foreign.clear();
            true
        }
        _ => false,
    }
}

/// Drops the funding inputs of a keeper job, so a refund pays its fee from the order's tip alone.
/// `false` when the job has no funding to drop.
fn strip_funding(a: &mut Action) -> bool {
    match a {
        Action::RefundOrder(r) if !r.funding.is_empty() => {
            r.funding.clear();
            true
        }
        _ => false,
    }
}

fn spends_of(built: &BuiltTx) -> BTreeSet<Outpoint> {
    built.tx.inputs.iter().map(|i| (i.transaction_id, i.index)).collect()
}

/// The weighted selection of a keeper tick (`docs/spec/matcher.md` §3.6).
///
/// Among the kills, refunds and closes due at most `max_defer_daa` ago, `share` of them in
/// expectation are drawn without replacement. A job due longer is built by every keeper (the
/// starvation bound). The probability is proportional to `(tip per byte)^alpha`, as in Kaspa's
/// template selection ([`crate::matcher::select`]). The due jobs may be many (one per order), so they
/// are drawn with [`crate::matcher::select::sample_keyed`], in `O(n log n)`.
///
/// Returns the orders whose jobs wait for the next tick, and the orders whose jobs the selection
/// could have left out ([`Job::optional`]): the sample's, or at a share of 1 every job the sample
/// would choose from. A share of 1 changes neither the jobs nor the report.
fn select_jobs(
    orders: &[&ListedOrder],
    inp: &KeeperInput,
    cfg: &KeeperConfig,
    report: &mut KeeperReport,
) -> (BTreeSet<CovId>, BTreeSet<CovId>) {
    use crate::matcher::candidate::{redeem_len, INPUT_BYTES, OUTPUT_BYTES};
    let Some(sel) = cfg.select else { return (BTreeSet::new(), BTreeSet::new()) };
    if !cfg.refund {
        return (BTreeSet::new(), BTreeSet::new());
    }
    let daa = inp.clock.daa;
    let mut overdue = 0usize;
    let mut optional: Vec<(CovId, f64)> = vec![];
    for o in orders {
        let id = o.id();
        if inp.excluded.contains(&id) || inp.excluded_outpoints.contains(&outpoint(&o.order.utxo)) {
            continue;
        }
        let Some((_, due)) = refund_job(o, daa) else { continue };
        // A job the tick would not build anyway (its tip does not pay, or it was found unprofitable
        // before) takes no place in the sample.
        let tip = crate::model::terms_of(&o.order.state).refund_tip;
        if inp.known_unprofitable.contains(&(id, outpoint(&o.order.utxo)))
            || tip.saturating_sub(refund_fee_floor(o, cfg)) < cfg.min_profit
        {
            continue;
        }
        if daa >= due.saturating_add(sel.max_defer_daa) {
            overdue += 1;
            continue;
        }
        let bytes = INPUT_BYTES + redeem_len(o.order.state.template_id()) + OUTPUT_BYTES;
        optional.push((id, crate::matcher::select::rate(tip.saturating_sub(refund_fee_floor(o, cfg)), bytes)));
    }
    if !sel.samples() {
        return (BTreeSet::new(), optional.iter().map(|(id, _)| *id).collect());
    }
    report.overdue += overdue;
    let mut rng = sel.rng();
    let k = crate::matcher::select::take_count(sel.share(), optional.len(), &mut rng);
    let rates: Vec<f64> = optional.iter().map(|x| x.1).collect();
    let picks: BTreeSet<usize> =
        crate::matcher::select::sample_keyed(&crate::matcher::select::weights(&rates, sel.alpha()), k, &mut rng).into_iter().collect();
    report.sampled = optional.len();
    report.taken = picks.len();
    let out: BTreeSet<CovId> = optional.iter().enumerate().filter(|(i, _)| !picks.contains(i)).map(|(_, (id, _))| *id).collect();
    let taken: BTreeSet<CovId> = picks.iter().map(|&i| optional[i].0).collect();
    report.deferred = out.iter().copied().collect();
    (out, taken)
}

/// Plans, builds, signs and validates every keeper job of a snapshot.
///
/// Each funded job spends one of the accepted funding coins of [`KeeperInput::funding`], and no
/// job spends another job's change. Every job is therefore a transaction of its own: one that loses
/// its race takes no other job with it, and the runner can replace each one on its own
/// (`crate::matcher::run::Runner::replace_stuck`). Once the coins are used up, the remaining jobs
/// are built without funding, paid by their own tips, and a job that does not pay without funding
/// waits for the next tick. The tick's subsidies are bounded by one window's budget and the per-step job cap
/// ([`SubsidyAllowance::of`]). The runner uses [`tick_with_subsidy`] with what its rolling budget
/// still allows.
pub fn tick(inp: &KeeperInput, cfg: &KeeperConfig, signer: &dyn Signer) -> KeeperReport {
    tick_with_subsidy(inp, cfg, signer, SubsidyAllowance::of(cfg))
}

/// [`tick`] with an explicit subsidy allowance.
///
/// The subsidies of the tick's jobs together stay within `allowance.sompi`, and at most
/// `allowance.jobs` jobs are subsidised. Past either, a job goes at the rate its own tip pays.
pub fn tick_with_subsidy(inp: &KeeperInput, cfg: &KeeperConfig, signer: &dyn Signer, allowance: SubsidyAllowance) -> KeeperReport {
    let mut allowance = allowance;
    let mut report = KeeperReport::default();
    let operator = signer.pubkey();
    let daa = inp.clock.daa;
    let fee = FeeOptions::rate(cfg.fee_rate);
    let mut pool: VecDeque<KeyUtxo> = inp.funding.iter().cloned().collect();
    let mut attempts = 0usize;
    let mut orders: Vec<&ListedOrder> = inp.orders.iter().collect();
    // Deterministic: kills first (the first block after the kill time), then by refund time and id.
    orders.sort_by_key(|o| match refund_job(o, daa) {
        Some((k, due)) => (0u8, k, due, o.id()),
        None => (1u8, JobKind::Sweep, 0, o.id()),
    });
    let (deferred, optional) = select_jobs(&orders, inp, cfg, &mut report);
    for o in orders {
        if report.jobs.len() >= cfg.max_jobs {
            break;
        }
        let id = o.id();
        if inp.excluded.contains(&id) || inp.excluded_outpoints.contains(&outpoint(&o.order.utxo)) || deferred.contains(&id) {
            continue;
        }
        // A sweep is never sampled, even of an order whose refund the sample took.
        let sampled = |kind: JobKind| kind != JobKind::Sweep && optional.contains(&id);
        // a curve has no refund, kill or close: it rests until sold out or cancelled by its maker
        if matches!(o.order.state, AnyState::KobCurveAsk(_)) {
            continue;
        }
        // numbers the builders cannot survive are never built from
        if let Err(why) = crate::sanity::check(&o.order.state) {
            report.skipped.push((id, format!("not serviced: {why}")));
            continue;
        }
        if attempts >= cfg.max_attempts {
            report.skipped.push((id, "keeper attempt budget of this tick used up".into()));
            break;
        }
        if (!o.strays.is_empty() || !o.foreign.is_empty()) && o.order.state.maker() != operator {
            report.foreign_strays.push(id);
        }
        let funding = pool.front().cloned();
        // The tick's coins are all taken by its earlier jobs. This job goes without funding, and
        // one that does not pay so waits for a coin instead of being remembered as unbuildable.
        let starved = funding.is_none() && !inp.funding.is_empty();
        let funding_vec: Vec<KeyUtxo> = funding.iter().cloned().collect();
        let mut attempt: Option<(JobKind, Action)> = None;
        let known = |o: &ListedOrder| inp.known_unprofitable.contains(&(o.id(), outpoint(&o.order.utxo)));
        if cfg.refund {
            if let Some((kind, due)) = refund_job(o, daa) {
                // a refund that pays the keeper less than the fee floor is never worth building
                let tip = crate::model::terms_of(&o.order.state).refund_tip;
                if known(o) || tip.saturating_sub(refund_fee_floor(o, cfg)) < cfg.min_profit {
                    report.skipped.push((id, format!("{}: tip {tip} does not cover the fee", kind.name())));
                    continue;
                }
                // The tip is paid out of the order UTXO, so a tip above its value can never be
                // built (the maker's cancel still works). It is not worth an attempt. The runner
                // remembers it.
                if tip > i64::try_from(o.order.utxo.amount).unwrap_or(i64::MAX) {
                    report.skipped.push((id, format!("{}: refund tip {tip} exceeds the order's value", kind.name())));
                    report.failed.push((id, outpoint(&o.order.utxo)));
                    continue;
                }
                if !o.custody_ok() && o.order.state.custody_amount().unwrap_or(0) != 0 {
                    // Reported, not silently skipped: only the maker's cancel (or a later custody)
                    // ends it.
                    report
                        .skipped
                        .push((id, format!("{}: the custody is missing or does not hold the order's amountLeft", kind.name())));
                } else if !bought_ok(o) {
                    // A mode-1 order's refund releases its bought-custody whole; without the exact one the
                    // covenant refuses it.
                    report
                        .skipped
                        .push((id, format!("{}: the bought-custody is missing or does not hold the order's bought", kind.name())));
                } else {
                    attempt = Some((
                        kind,
                        Action::RefundOrder(RefundOrder {
                            order: typed_order(o),
                            foreign: if cfg.return_foreign_strays { returnable_foreign(o) } else { vec![] },
                            custody: o.custody.clone().filter(|_| o.order.state.custody_amount().unwrap_or(0) > 0),
                            prefund: o.custody_b.clone(),
                            lock_time: due,
                            funding: funding_vec.clone(),
                            change: Some(operator),
                            fee: fee.clone(),
                            bought_custody: o.bought_custody.clone().filter(|_| o.order.state.bought_custody().is_some()),
                        }),
                    ));
                }
            }
        }
        if attempt.is_none()
            && cfg.sweep_own_strays
            && o.order.state.maker() == operator
            && (!o.strays.is_empty() || !o.foreign.is_empty())
        {
            if let Some(req) = sweep_request(o, funding.as_ref(), &fee) {
                attempt = Some((JobKind::Sweep, Action::SweepOrder(req)));
            }
        }
        let Some((kind, mut action)) = attempt else { continue };
        attempts += 1;
        let cap = allowance.per_job(cfg);
        let rates = job_rate(&action, kind, cfg, &funding_vec, cap);
        // The subsidised rate first: kept when it builds within the total cap and costs the
        // operator at most `cap`.
        let subsidised = rates.subsidised.and_then(|rate| {
            let mut a = action.clone();
            crate::fee::set_rate(&mut a, rate);
            let r = finish(a.clone(), signer, cfg.validate, &funding_vec, cfg.fees.max_tx_fee).ok()?;
            let fits = cfg.fees.max_tx_fee == 0 || r.0.fee.fee <= cfg.fees.max_tx_fee;
            (fits && r.3 >= subsidy_floor(cap)).then_some((a, r))
        });
        if let Some((a, (built, signed, validation, profit))) = subsidised {
            pool.pop_front();
            let spends = spends_of(&built);
            let subsidy = if profit < 0 { profit.unsigned_abs() } else { 0 };
            allowance.take(subsidy);
            report.jobs.push(Job {
                kind,
                order: id,
                action: a,
                built,
                signed,
                validation,
                profit,
                subsidy,
                spends,
                optional: sampled(kind),
            });
            continue;
        }
        crate::fee::set_rate(&mut action, rates.plain);
        let mut funding = funding;
        let mut result = finish(action.clone(), signer, cfg.validate, &funding_vec, cfg.fees.max_tx_fee);
        // A paid job is rebuilt without its funding input or its foreign strays when it loses money
        // only because of that input (its mass, a change output), or fails or loses money only
        // because of those strays. The order's own tip then pays the fee and the keeper keeps what
        // is left. Only a job that loses money every way is remembered as unprofitable.
        let poor = |r: &Result<(BuiltTx, SignedTx, Option<Validation>, i64), String>| match r {
            Ok((.., p)) => *p < cfg.min_profit,
            Err(_) => true,
        };
        if kind != JobKind::Sweep && poor(&result) {
            for (no_funding, no_foreign) in [(true, false), (false, true), (true, true)] {
                let mut alt = action.clone();
                if (no_funding && !strip_funding(&mut alt)) || (no_foreign && !strip_foreign(&mut alt)) {
                    continue;
                }
                let fv: &[KeyUtxo] = if no_funding { &[] } else { &funding_vec };
                if let Ok(r) = finish(alt.clone(), signer, cfg.validate, fv, cfg.fees.max_tx_fee) {
                    if r.3 >= cfg.min_profit {
                        action = alt;
                        if no_funding {
                            funding = None;
                        }
                        result = Ok(r);
                        break;
                    }
                }
            }
        }
        match result {
            Ok((built, signed, validation, profit)) => {
                if kind != JobKind::Sweep && profit < cfg.min_profit {
                    if starved {
                        report.skipped.push((id, format!("{}: no funding coin left in this tick", kind.name())));
                        continue;
                    }
                    report.skipped.push((id, format!("{}: tip does not cover the fee ({profit})", kind.name())));
                    report.unprofitable.push((id, outpoint(&o.order.utxo)));
                    continue;
                }
                if funding.is_some() {
                    pool.pop_front();
                }
                let spends = spends_of(&built);
                report.jobs.push(Job {
                    kind,
                    order: id,
                    action,
                    built,
                    signed,
                    validation,
                    profit,
                    subsidy: 0,
                    spends,
                    optional: sampled(kind),
                });
            }
            Err(e) if starved => {
                report.skipped.push((id, format!("{}: no funding coin left in this tick ({e})", kind.name())));
            }
            Err(e) => {
                report.skipped.push((id, format!("{}: {e}", kind.name())));
                report.failed.push((id, outpoint(&o.order.utxo)));
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The executor's command line subsidises by default, with the documented
    /// constants; the library default stays off.
    #[test]
    fn the_cli_subsidy_default_is_the_documented_one() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            l: LivenessArgs,
        }
        let mut c = KeeperConfig::default();
        assert_eq!(c.subsidy_max, 0);
        Cli::parse_from(["kobd"]).l.apply(&mut c).unwrap();
        assert_eq!((c.subsidy_max, c.subsidy_budget, c.subsidy_window_daa), (DEFAULT_SUBSIDY_MAX, DEFAULT_SUBSIDY_BUDGET, 864_000));
        assert_eq!(DEFAULT_SUBSIDY_MAX, 5_000_000);
    }

    fn cfg(budget: u64, window: u64) -> KeeperConfig {
        KeeperConfig { subsidy_max: 50, subsidy_budget: budget, subsidy_window_daa: window, ..KeeperConfig::default() }
    }

    #[test]
    fn the_budget_rolls_with_the_window() {
        let c = cfg(100, 1_000);
        // the local clock in step with the chain: 10 DAA a second
        let t = |daa: u64| daa / DAA_PER_SEC;
        let mut b = SubsidyBudget::default();
        assert_eq!(b.left(&c, 0, t(0)), 100);
        b.charge(&c, 10, t(10), 40);
        b.charge(&c, 500, t(500), 50);
        assert_eq!(b.left(&c, 500, t(500)), 10);
        // the first charge leaves the window 1,000 DAA after it was made, the second one later
        assert_eq!(b.left(&c, 1_009, t(1_009)), 10);
        assert_eq!(b.left(&c, 1_010, t(1_010)), 50);
        assert_eq!(b.left(&c, 1_500, t(1_500)), 100);
        // over-charging (a replacement without a verdict) saturates at 0
        b.charge(&c, 1_500, t(1_500), 500);
        assert_eq!(b.left(&c, 1_500, t(1_500)), 0);
        // charges of one DAA score are coalesced, old ones forgotten
        b.charge(&c, 1_500, t(1_500), 1);
        assert_eq!(b.spends.len(), 1);
        // A node behind the last charge still sees it, so a DAA score going backwards re-grants no
        // subsidy.
        assert_eq!(b.left(&c, 100, t(1_500)), 0);
    }

    /// One DAA score far ahead (a lying or glitching node) does not erase the window: the charges count for a full window
    /// of local time whatever the DAA score says. Nor does a charge at that score count for longer than two windows of
    /// local time once the chain is honest again. A file of an older version, without the local time, still loads.
    #[test]
    fn a_daa_score_far_ahead_does_not_erase_the_window() {
        let c = cfg(100, 1_000); // 100 s of local time
        let mut b = SubsidyBudget::default();
        b.charge(&c, 10, 1, 40);
        b.charge(&c, 500, 50, 50);
        // the lie: every charge would be a window old, by the chain
        let lie = 1_000_000_000_000;
        assert_eq!(b.left(&c, lie, 51), 10, "the lie grants nothing");
        b.charge(&c, lie, 51, 5);
        assert_eq!(b.spends.len(), 3, "nothing forgotten");
        // the honest score again: every charge counts
        assert_eq!(b.left(&c, 510, 51), 5);
        // a window later by the chain and the clock the honest charges left; the lie's counts until two windows of local
        // time passed
        assert_eq!(b.left(&c, 1_500, 150), 95);
        assert_eq!(b.left(&c, 2_510, 251), 100);
        b.charge(&c, 2_510, 251, 0);
        assert!(b.spends.is_empty());
        // within a window of local time a charge counts whatever the chain says, between one and two windows the chain
        // decides, and past two the local clock alone ends it
        b.charge(&c, 3_000, 300, 7);
        assert_eq!(b.left(&c, 9_999_999, 310), 93);
        assert_eq!(b.left(&c, 3_100, 450), 93, "the chain says it is within the window");
        assert_eq!(b.left(&c, 4_000, 450), 100);
        assert_eq!(b.left(&c, 3_100, 500), 100, "two windows of local time");
        // a file of an older version: [daa, sompi], counted by the DAA score alone
        let old: SubsidyBudget = serde_json::from_str(r#"{"spends":[[10,40],[500,50]]}"#).unwrap();
        assert_eq!(old.left(&c, 1_009, 0), 10);
        assert_eq!(old.left(&c, 1_010, 0), 50);
        let text = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<SubsidyBudget>(&text).unwrap(), b);
        assert!(text.contains("[3000,7,300]"), "{text}");
    }

    /// A saved window that does not parse grants no subsidy, not a fresh budget, until it reads.
    /// It is never overwritten meanwhile.
    #[test]
    fn an_unreadable_window_allows_no_subsidy_until_it_reads() {
        let c = cfg(100, 1_000);
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("keeper-subsidy.json");
        std::fs::write(&p, b"{not json").unwrap();
        assert!(SubsidyBudget::load(&p).is_err());
        let mut b = SubsidyBudget::unreadable();
        assert_eq!(b.left(&c, 10, 1), 0);
        assert!(b.save(&p).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"{not json");
        assert!(!b.reread(&p) && b.is_unreadable());
        let mut ok = SubsidyBudget::default();
        ok.charge(&c, 10, 1, 30);
        ok.save(&p).unwrap();
        assert!(b.reread(&p) && !b.is_unreadable());
        assert_eq!(b.left(&c, 10, 1), 70);
        assert!(!b.reread(&p), "a readable window is not read again");
    }

    #[test]
    fn a_zero_budget_or_job_cap_allows_no_subsidy() {
        let mut a = SubsidyAllowance::of(&cfg(0, 1_000));
        assert_eq!(a.per_job(&cfg(0, 1_000)), 0);
        let c = KeeperConfig { subsidy_max_jobs: 0, ..cfg(100, 1_000) };
        assert_eq!(SubsidyAllowance::of(&c).per_job(&c), 0);
        // The per-job cap is `subsidy_max` within what is left, and every subsidised job takes one
        // of the cap.
        let c = KeeperConfig { subsidy_max_jobs: 2, ..cfg(80, 1_000) };
        a = SubsidyAllowance::of(&c);
        assert_eq!(a.per_job(&c), 50);
        a.take(45);
        assert_eq!(a.per_job(&c), 35);
        a.take(0);
        assert_eq!(a.jobs, 1, "a job its tip pays takes nothing");
        a.take(10);
        assert_eq!((a.per_job(&c), a.sompi), (0, 25));
    }

    #[test]
    fn the_liveness_options_set_the_budget() {
        let args = LivenessArgs {
            keeper_subsidy_max_kas: 0.05,
            keeper_subsidy_budget_kas: 1.0,
            keeper_subsidy_window_daa: 864_000,
            keeper_subsidy_max_jobs: 8,
            keeper_replace_after_daa: 100,
            keeper_max_replacements: 3,
        };
        let mut c = KeeperConfig::default();
        args.apply(&mut c).unwrap();
        assert_eq!((c.subsidy_max, c.subsidy_budget, c.subsidy_window_daa, c.subsidy_max_jobs), (5_000_000, 100_000_000, 864_000, 8));
        assert_eq!(DEFAULT_SUBSIDY_WINDOW_DAA, 24 * 3_600 * 10, "by default 1 KAS within any 24 hours");
        let d = KeeperConfig::default();
        assert_eq!((d.subsidy_budget, d.subsidy_window_daa, d.subsidy_max_jobs), (c.subsidy_budget, c.subsidy_window_daa, 8));
        assert!(LivenessArgs { keeper_subsidy_budget_kas: -1.0, ..args.clone() }.apply(&mut c).is_err());
        assert!(LivenessArgs { keeper_subsidy_budget_kas: f64::NAN, ..args.clone() }.apply(&mut c).is_err());
        assert!(LivenessArgs { keeper_subsidy_window_daa: 0, ..args.clone() }.apply(&mut c).is_err());
        LivenessArgs { keeper_subsidy_budget_kas: 0.0, ..args }.apply(&mut c).unwrap();
        assert_eq!(c.subsidy_budget, 0);
    }
}
