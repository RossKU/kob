//! The VSPC v2 follower, which polls the node from the stored cursor and commits atomically.
//!
//! # Failure policy
//!
//! The cursor is never advanced on any of these:
//! - A transport error, a timeout, or `consensus is currently in a transitional ibd state`: back
//!   off and retry.
//! - A block of the batch to prove at left the selected parent chain (a tip reorg): fetch the
//!   batch again at once, a few blue scores short of the sink, and prove it anew. The node is not
//!   blamed and the state is not `node_unavailable`.
//! - `cannot find header`, which means the node does not know the cursor: walk the stored chain
//!   back to the newest block the node still knows, revert everything above it, and continue from
//!   there. If none is known, or the node says `the queried hash does not have retention root on
//!   its chain`, the downtime exceeded the retention of the node. The state is `gap`, there is no
//!   further progress, and the operator bootstraps the store (see the docs).
//! - The rewind and the gap above wait while the node is not synced (a reset or
//!   re-syncing node may not know the cursor yet): the state is `node_unavailable` until it is,
//!   and then the cursor is asked again. A cursor it knows again is followed on with no gap.
//! - With a cross-checking node (the public pair), `cannot find header` and `retention root` count
//!   only when that node confirms them (`ChainSource::confirm_unknown_cursor`). Otherwise nothing
//!   is rewound or halted, and the follower retries.
//! - A `removed` list that contradicts the stored chain: state `gap`. This is a different node or
//!   a bug, and the follower never guesses. It waits like the rewind above while the node is not
//!   synced, and once it is, the batch is fetched again: only a contradiction that holds then halts.
//! - A record-log write that failed, for example on a full disk or an I/O error. The append is
//!   rolled back. The state is `stopped`, and nothing more is appended until the operator
//!   restarts.
//! - A chain authority that says it lacks a call the follower needs (`getVirtualChainFromBlockV2`,
//!   or `getSeqCommitLaneProof` with chain proofs on): state `stopped` with the reason, checked
//!   once per authority before its first step ([`ChainSource::check_capabilities`]). One that only
//!   closes the connection on it is warned about and checked again, never stopped on.
//! - A lane proof the synced node can no longer serve, because the cursor is before its pruning
//!   point (`BlockTooDeep`), when the cursor block is older than the network's pruning depth by
//!   its verified time: state `gap`, shown and asked again with the backoff, so it is left by
//!   itself once a node serves the proof. No batch from there is applied unproven. Of a younger
//!   cursor the answer is the node's failure, not a gap (finding R8C1-M1).
//!
//! # Batch size
//!
//! Every request is bounded to a window of blue score ahead of the cursor (`rpc::window`). A
//! follower that fell behind under a transaction flood pages through the backlog in batches it can
//! fetch within its timeout, instead of asking for the whole backlog at once. A timed-out batch is
//! split, so the window shrinks. A fast batch grows the window. A request is never repeated
//! unchanged after a timeout.
//!
//! # Parallel fetch
//!
//! With `fetch_parallel` > 1, the follower fetches several upcoming windows at once over separate
//! connections and applies them in chain order ([`super::prefetch`]). It does so while the cursor
//! is more than `prefetch_min_lag_blue` behind the sink and at least a first window of chain
//! blocks remains. Near the sink, and whenever the plan stops matching the chain of the node, it
//! takes the single steps above.
//!
//! A plan ends at the sink. Nothing more is planned once an applied window leaves the cursor
//! within the threshold, or once the chain after the tail of the plan is shorter than a first
//! window. The windows already fetched are applied, and the single steps follow the sink from
//! there.
//!
//! # A failing chain authority
//!
//! A node can stay reachable and answer its small calls while its chain requests (a VSPC batch,
//! the chain hashes, its copy of a window from another node) time out or lose the connection.
//! Once [`FollowerConfig::authority_failures`] of them failed in a row and the cursor has not
//! moved for [`FollowerConfig::authority_stall`] (the local monotonic clock), the follower tells
//! the source ([`ChainSource::authority_failing`]). With several nodes, another node that can lead
//! becomes the chain authority (`rpc::multi`), and the follower asks it at once
//! ([`StepOutcome::Handover`]). With a single node nothing changes: it retries with its backoff.
//!
//! # Progress
//!
//! Whether the chain authority makes progress is decided from two things only: the header time
//! of the cursor's chain block, as it was verified when the block was applied, and the local
//! clock (findings R4C1-M1, R5C1-M1, R5C1-M2). No field of any answer of the authority (its sink, its
//! virtual DAA score, "more follows", an empty answer, how long it took) and no claim of another
//! node enters it.
//! - The *lag* is the local wall clock (Unix ms) minus that header time.
//! - While the lag is at most [`FollowerConfig::authority_lag_tolerance`] (90 s), the authority
//!   keeps up.
//! - Above it, the authority must gain on real time: over every
//!   [`FollowerConfig::authority_stall`] (180 s) of the follower's own running time, the lag must
//!   fall by at least half of that time (90 s). A *period* begins when the lag rises above the
//!   tolerance and ends once the lag has stayed within it for a whole period; a lag that rises
//!   above it again before then continues the period, so a lag that swings around the tolerance
//!   does not start a new period at each swing. A period that reaches its end without the gain is
//!   the authority's failure: it is handed over as a failing authority
//!   ([`ChainSource::authority_failing`]), and with nothing to hand over to the health says so
//!   (`authority_pace` `failing`: `/v1/health` is not `ok` and not ready).
//! - Once an authority has kept up, the running time it spends with the lag above the
//!   tolerance is limited to [`EXCURSION_BUDGET`] (300 s) within any [`EXCURSION_WINDOW`] (an
//!   hour) of running time; past it, it fails the same way. A lag that swings above the tolerance
//!   and back within each period is not kept up. A stint's catch-up before it first keeps up is
//!   not charged.
//! - A deposal is a strike against the deposed node ([`ChainSource::deposal_confirmed`]: longer
//!   away each time) only once its successor keeps up after serving chain stamped between the
//!   cursor block (plus the tolerance) and the deposal: chain that existed and was held back. A
//!   halted network serves none, so it strikes no one.
//! - The running time is the authority's: it advances, in ticks of a second, while the
//!   follower waits on the authority (its calls, the pause after a normal step, the backoff after
//!   its failure). Time that is not the authority's moves the period's starting lag up by as much
//!   instead, so the lag it adds is not charged either. Only kobd's own code says whose time it
//!   is, by guards around its own awaits and by the failure's origin set where kobd raises it,
//!   never from what a node sent (findings R7C1-M1, R7C1-M2). Not the authority's are only:
//!   - kobd's own work: its database tasks, the parse of an answer and the local proof checks
//!     (CPU), and the backoff after its own failure (a database error, a storage error);
//!   - a cross-checking node's: its copies of KOB transactions, and the backoff after kobd's own
//!     refusal to go on unvouched (`rpc::RpcError::Unvouched`, a `rpc::BodiesError` that waits),
//!     which ends after `multi::CrossCheckPolicy::single_after` (120 s) at most.
//!
//!   While the authority's calls run at the same time as another node's, the time is the
//!   authority's. Every error, timeout or malformed answer of an authority call is the
//!   authority's. A gap longer than [`PAUSE_CAP`] between ticks or between the two clocks (the
//!   process stopped, the host asleep, a clock step) and a database task that took that long
//!   start the period again from the lag at that moment.
//! - A backstop bounds the mix: a period that began more than [`PERIOD_WALL_MAX`] (30 minutes)
//!   ago by the wall clock, the lag above the tolerance, fails whoever's time it was. A pause of
//!   the host starts this clock again; kobd's own slow work does not.
//! - A new chain authority ([`ChainSource::authority_node`]: a handover, a failover switch, a
//!   resolver entry on another node) and a restart begin with no period: the new one has one
//!   period to show the gain. A node that had the role within the last hour of running time,
//!   deposed or not, goes on with whether it kept up and its excursions.
//! - A network that stops making blocks fails every authority the same way: the nodes are handed
//!   over in turn every period until blocks come again, which costs nothing but the handovers.
//!
//! The header time is the proven header's with chain proofs on. With them off it is taken only
//! from a header that hashes to the block's hash, and a time not known counts as not
//! keeping up. `/v1/health` reports `lag_seconds` as the cursor block's age by the local clock
//! alone (finding R7B-M1), and `authority_pace` as this rule's verdict.

/// The start of a retry reason that says a tip reorg took a block of the batch off the chain.
pub const TIP_REORG: &str = "the batch left the selected parent chain (a tip reorg)";

/// Fetches of a batch again in one step after a tip reorg ([`TIP_REORG`]).
const TIP_REORG_REFETCHES: u32 = 2;

/// Confirmations (blue score below the sink) a batch fetched again after a tip reorg ends at,
/// about a second at 10 BPS, below where tip reorgs reach.
///
/// It is also the depth below a batch's last chain block, when a tip reorg took that block off
/// the chain, at which the same batch is cut and proven again before anything is fetched again
/// ([`Follower::below_the_lost_end`]).
const TIP_REORG_CONFIRMATIONS: u64 = 10;

/// Steps in a row that gave up on tip reorgs ...
const TIP_REORG_STALL_STEPS: u32 = 5;
/// ... over at least this long, before it counts as a failure of the chain authority: a
/// node that answers every lane proof "not in the selected parent chain" stalls the cursor.
const TIP_REORG_STALL: Duration = Duration::from_secs(60);

/// Tip reorgs since the cursor last moved.
#[derive(Debug, Default)]
struct TipReorgs {
    /// Steps in a row that gave up on one.
    steps: u32,
    /// Since the first of them.
    since: Option<std::time::Instant>,
    /// The bound was crossed: the next hand-over check need not wait for `authority_stall`.
    stalled: bool,
}

fn is_tip_reorg(o: &StepOutcome) -> bool {
    matches!(o, StepOutcome::Retry(m) if m.starts_with(TIP_REORG))
}

/// The start of a retry reason that says the node is not synced, so nothing is rewound or halted.
pub const NOT_SYNCED: &str = "the node is not synced";

/// The start of a retry reason that says the synced node knows the cursor it disowned before.
const KNOWN_AGAIN: &str = "the synced node knows the cursor again:";

/// The start of a retry reason that says the node, synced now, is asked again before a halt on a
/// contradiction it gave while not synced.
const ASK_AGAIN: &str = "the node is synced now; asking it again before halting:";

/// The start of the halt reason of a chain authority that lacks a call the follower needs.
pub const LACKS_CALL: &str = "the chain authority lacks a call the indexer needs";

/// The start of the gap reason of a lane proof the node can no longer serve.
pub const PROOF_TOO_DEEP: &str = "the node can no longer prove the chain at the cursor";

/// The text of a gap reason that says the node pruned the history the cursor stood in.
///
/// That is the case for a store that began at the pruning point of the node, and for a downtime
/// that exceeded its retention. A recovering follower ([`super::recovery`]) moves the store to the
/// pruning point of the node and follows from there with a new follower.
pub const PRUNED_GAP: &str = "downtime exceeded";

/// The start of the gap reason of a node that knows neither the cursor nor any stored block.
const NOTHING_KNOWN: &str = "the node does not know the cursor or any stored block: ";

/// Whether a gap reason says the node pruned the history the cursor stood in, see [`PRUNED_GAP`].
///
/// By the start of the reason, which kobd writes itself: a node's text inside a reason (its
/// network name, an error) cannot make it one (finding R7C1-M1).
pub fn is_pruned_gap(reason: &str) -> bool {
    reason.strip_prefix(NOTHING_KNOWN).unwrap_or(reason).starts_with(PRUNED_GAP)
}

use super::ingest::{Cursor, Ingest, IngestError};
use super::prefetch::{Head, Prefetch, PrefetchLimits};
use super::status::{AuthorityPace, BackfillPace, CatchUp, FollowerState, HealthState, IndexEvent, PaceState};
use crate::config::StartMode;
use crate::hex::Hash32;
use crate::rpc::proof::{ChainProof, ChainProofConfig, ProofError};
use crate::rpc::types::{RawVspcResponse, VspcBatch, VspcRequest};
use crate::rpc::window::{BatchWindow, WindowPlan};
use crate::rpc::{ChainSource, NodeErrorKind, Origin, RpcError, WindowRequest};
use futures_util::StreamExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, watch};

/// How often a halted follower repeats that it is halted, as an error line.
pub const HALT_REMIND: Duration = Duration::from_secs(600);

/// Chain requests of the authority that fail on the wire in a row (a timeout, a lost connection, an
/// undecodable answer) ...
pub const AUTHORITY_FAILURES: u32 = 2;
/// ... while the cursor does not move for this long, before the source is told that the authority
/// is failing (module documentation).
pub const AUTHORITY_STALL: Duration = Duration::from_secs(180);

/// The chain authority keeps up while the cursor block is at most this old by the local clock
/// (module documentation, *Progress*). The web leaves an indexer whose lag is above 120 s, so no
/// node may hold the index above that for good; an honest node at the tip is seconds behind.
pub const AUTHORITY_LAG_TOLERANCE: Duration = Duration::from_secs(90);

/// The follower's running time advances by at most this between two of its ticks (one a
/// second while a step or the pause after it runs). A longer gap is a pause of the follower
/// itself, which starts the progress rule's period again (module documentation, *Progress*).
///
/// No node can stretch a gap that long: every wait on a node is an await, during which the ticks
/// go on. What the follower's task does without yielding between two ticks is the decode of one
/// answer, at most `rpc::WINDOW_MAX_BYTES` (256 MiB); the TN10 catch-up measured 48 ms to parse a
/// 997-block batch of 9,890 transactions (`docs/ops/indexer.md`, about 4 ms per MB), so about a
/// second at the cap. The store's work (a commit with `maintain_live_books`, a reorg or rewind
/// of the deepest window, lean pruning) runs on the blocking pool through `Follower::blocking`
/// and is the follower's own: it does not count, and one longer than this starts the period
/// again. The migrations of a store run at its open, before the loop.
pub const PAUSE_CAP: Duration = Duration::from_secs(30);

/// An authority that has kept up may spend at most this much of the follower's running time with
/// the lag above the tolerance within any [`EXCURSION_WINDOW`] of it; past it, it is failing
/// (module documentation, *Progress*). A lag that swings above the tolerance and back within each
/// period passes the period rule, and would keep the web leaving and coming back for good.
pub const EXCURSION_BUDGET: Duration = Duration::from_secs(300);
/// The rolling window of [`EXCURSION_BUDGET`], on the running time.
pub const EXCURSION_WINDOW: Duration = Duration::from_secs(3_600);

/// A period that has lasted this long by the wall clock, the lag still above the tolerance, fails
/// whoever's time it was (finding R7C1-M1): a backstop, so that no mix of the authority's, another
/// node's and kobd's own time can hold the role longer. Ordinary periods end long before.
pub const PERIOD_WALL_MAX: Duration = Duration::from_secs(30 * 60);

/// What the lag must have fallen by within [`PERIOD_WALL_MAX`] of wall time for the backstop to
/// let the period go on: in chain time, the cursor must have advanced by 30 minutes and
/// 90 s. It is progress, not time, so whose time it was does not matter: an authority that holds
/// the index at a constant lag serves chain at the rate of real time and fails it; an honest
/// catch-up, which serves chain many times faster than real time even when kobd's own work takes
/// most of the follower's time (a catch-up at 1.05 times real time gains 90 s in 30 minutes),
/// passes it. 90 s is the tolerance: a tenth of the gain the period rule asks of the same time.
pub const PERIOD_WALL_GAIN: Duration = Duration::from_secs(90);

/// Whose time the follower waits on (module documentation, *Progress*): the chain authority's,
/// the only time that runs the progress rule's clock ...
const WAIT_AUTHORITY: u8 = 0;
/// ... another node's (the cross-checking node's copies; its own strikes and timeouts deal with
/// it) ...
const WAIT_OTHER: u8 = 1;
/// ... or the follower's own (its database, a backoff after its own failure).
const WAIT_OWN: u8 = 2;

/// How often the running time ticks while a step or the pause after it runs ([`PAUSE_CAP`]).
const TICK: Duration = Duration::from_secs(1);

/// A cursor block stamped further ahead of the local clock than this says the host clock is slow:
/// consensus lets a miner stamp a block at most 132 s ahead of the network's time, plus 30 s.
pub const CLOCK_AHEAD_WARN: Duration = Duration::from_secs(132 + 30);

/// How often that is warned about at most, after the first time.
const CLOCK_WARN_EVERY: Duration = Duration::from_secs(3_600);

/// The header time of a cursor whose header was not read is asked again after this.
const TIME_ASK_AGAIN: Duration = Duration::from_secs(30);

/// Settings of a [`Follower`].
#[derive(Debug, Clone)]
pub struct FollowerConfig {
    /// The network the node must be on.
    pub network: String,
    /// Where a store with no cursor starts.
    pub start: StartMode,
    /// The pause between polls once the cursor is at the sink.
    pub poll_interval: Duration,
    /// The first retry delay. It doubles with each consecutive failure.
    pub backoff: Duration,
    /// The longest retry delay.
    pub max_backoff: Duration,
    /// Passed to the node as `minConfirmationCount`. `None` follows the tip, which is the default:
    /// the API reports confirmations per event and lets consumers choose the tier.
    pub min_confirmations: Option<u64>,
    /// How many stored blocks the walk-back considers when the node does not know the cursor.
    pub max_walkback_blocks: u64,
    /// Refreshes the node status (`getBlockDagInfo`) at most this often.
    pub status_refresh: Duration,
    /// The lag below which the follower reports `following` rather than `catching_up`.
    pub caught_up_daa: u64,
    /// The first batch window in blue score, about one block each at 10 BPS. It adapts from there.
    pub batch_initial_blue: u64,
    /// A batch should take about this long to fetch. The window shrinks above it and grows below
    /// half of it.
    pub batch_target: Duration,
    /// VSPC windows fetched at once while catching up. 1 fetches one at a time. The source needs
    /// that many connections.
    pub fetch_parallel: usize,
    /// Bytes of windows held ahead of the cursor, fetched or estimated in flight.
    pub prefetch_max_bytes: u64,
    /// Parallel fetch runs only while the cursor is more than this far behind the sink, in blue
    /// score.
    pub prefetch_min_lag_blue: u64,
    /// The first parallel window, in chain blocks. It adapts from there.
    pub prefetch_initial_blocks: usize,
    /// Chain requests of the authority that fail on the wire in a row ... ([`AUTHORITY_FAILURES`])
    pub authority_failures: u32,
    /// ... while the cursor does not move for this long, before another node may take over as the
    /// chain authority ([`AUTHORITY_STALL`], module documentation). It is also the period of the
    /// progress rule: above the tolerance, the lag must fall by half of it within it (module
    /// documentation, *Progress*).
    pub authority_stall: Duration,
    /// The lag of the cursor block behind the local clock up to which the authority keeps up
    /// ([`AUTHORITY_LAG_TOLERANCE`], module documentation, *Progress*).
    pub authority_lag_tolerance: Duration,
    /// The chain proofs of every batch (`rpc::proof`). `None`: off. They also need a source that
    /// serves them (`ChainSource::proves_chain`).
    pub chain_proof: Option<ChainProofConfig>,
}

impl FollowerConfig {
    /// Builds the follower settings from the indexer configuration.
    pub fn from_indexer(c: &crate::config::IndexerConfig) -> Self {
        FollowerConfig {
            network: c.network.clone(),
            start: c.start.clone(),
            poll_interval: Duration::from_millis(c.poll_interval_ms),
            backoff: Duration::from_millis(c.backoff_ms),
            max_backoff: Duration::from_millis(c.max_backoff_ms),
            min_confirmations: None,
            max_walkback_blocks: c.max_walkback_blocks,
            status_refresh: Duration::from_secs(2),
            caught_up_daa: 100,
            batch_initial_blue: 600,
            batch_target: (Duration::from_secs(c.rpc_timeout_secs) / 6).max(Duration::from_secs(1)),
            fetch_parallel: c.fetch_windows(),
            prefetch_max_bytes: c.prefetch_max_mb.saturating_mul(1 << 20),
            prefetch_min_lag_blue: c.prefetch_min_lag_blue,
            prefetch_initial_blocks: 64,
            authority_failures: AUTHORITY_FAILURES,
            authority_stall: AUTHORITY_STALL,
            authority_lag_tolerance: AUTHORITY_LAG_TOLERANCE,
            chain_proof: Some(c.chain_proof.clone()).filter(|p| p.enabled),
        }
    }

    fn window(&self) -> BatchWindow {
        BatchWindow::new(self.batch_initial_blue, 1, 1 << 20, self.batch_target)
    }

    fn prefetch_limits(&self) -> PrefetchLimits {
        PrefetchLimits {
            parallel: self.fetch_parallel.max(1),
            max_bytes: self.prefetch_max_bytes,
            // Windows in flight share the link, so each may take longer than a lone batch: up to
            // half the request timeout.
            target: self.batch_target.saturating_mul(self.fetch_parallel.clamp(1, 3) as u32),
            initial_blocks: self.prefetch_initial_blocks,
            min_confirmations: self.min_confirmations,
        }
    }
}

/// What one step of the follower did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// A batch was committed. `more` is true when the node likely has more chain to give at once.
    Applied { added: usize, removed: usize, more: bool },
    /// The cursor is at the node's sink.
    Idle,
    /// Cursor rewound to an older stored block the node still knows.
    Rewound { blocks: usize },
    /// A bounded request came back without a chain block, because the next one lies beyond the
    /// window. The window grew, so ask again at once.
    Widened { window: u64 },
    /// A transient failure. Back off.
    Retry(String),
    /// An unrecoverable failure. It needs operator action.
    Gap(String),
    /// Writing the record log failed, for example on a full disk or an I/O error. The follower
    /// stops and appends nothing more until the operator has fixed the cause and restarted. The
    /// `open` of the restart checks the log.
    Halted(String),
    /// The authority's chain requests kept failing and another node is the chain authority now
    /// (module documentation). Ask it at once.
    Handover(String),
}

/// How a batch about to be committed was fetched.
struct Committed {
    /// The chain block it was requested from, which must be the cursor.
    start: Hash32,
    /// The window, not the sink, ended it, so more chain follows.
    by_window: bool,
    t_fetch: Duration,
    t_parse: Duration,
    /// The chain proofs, and for a window from another node its comparison with the primary.
    t_check: Duration,
    /// The blue score of its last chain block, when known. Prefetched windows learn it.
    end_blue: Option<u64>,
    /// It is one of the windows fetched ahead. The sequential window learns nothing from it.
    prefetched: bool,
}

/// Follows the VSPC v2 chain of a node into the store.
pub struct Follower<S: ChainSource> {
    source: Arc<S>,
    ingest: Arc<Mutex<Ingest>>,
    cfg: FollowerConfig,
    health: Arc<HealthState>,
    events: broadcast::Sender<Arc<IndexEvent>>,
    last_status: Mutex<Option<std::time::Instant>>,
    window: Mutex<BatchWindow>,
    /// The blue score of the cursor block, once known from a header or `getBlock`.
    cursor_blue: Mutex<Option<(Hash32, u64)>>,
    /// The timestamp (Unix ms) of the cursor block, once a batch applied it.
    cursor_ts: Mutex<Option<(Hash32, u64)>>,
    /// The windows fetched ahead of the cursor (parallel fetch).
    prefetch: tokio::sync::Mutex<Prefetch>,
    /// When the next pruning batch of lean storage or archive pruning is due. `None`: no pruning.
    lean_next: Mutex<Option<std::time::Instant>>,
    /// The catch-up pace, from the lag over the last minute, and when its seconds count from.
    pace: Mutex<(BackfillPace, std::time::Instant)>,
    /// When the free space of the data directory and the size of the database are measured next,
    /// see [`Follower::disk_tick`].
    disk_next: Mutex<std::time::Instant>,
    /// The wall-clock minute (ms) the books were last sampled, see [`Follower::quotes_tick`].
    quotes_minute: Mutex<i64>,
    /// The authority's chain requests that failed on the wire in a row, and the last of them.
    chain_failures: Mutex<(u32, String)>,
    /// When the cursor last moved, or the authority last answered from it (the local monotonic
    /// clock).
    progress_at: Mutex<std::time::Instant>,
    /// Tip reorgs since the cursor last moved ([`TIP_REORG_STALL`]).
    tip_reorgs: Mutex<TipReorgs>,
    /// The chain proofs (`rpc::proof`), when on and the source serves them.
    proof: Option<Arc<Mutex<ChainProof>>>,
    /// A contradiction of the store was put off because the node was not synced.
    contradiction_unsynced: std::sync::atomic::AtomicBool,
    /// The `ChainSource::authority_key` whose calls passed the check.
    checked_authority: Mutex<Option<String>>,
    /// Tests: the local clock as an instant and the Unix ms it read then ([`Follower::set_clock_at`]).
    /// `None`: the wall clock.
    test_clock: Option<(tokio::time::Instant, u64)>,
    /// The waits running now, by whose time they are ([`WAIT_AUTHORITY`], [`WAIT_OTHER`],
    /// [`WAIT_OWN`]), each counted up by a guard and down when the guard drops, also when its step
    /// is given up (finding R7C1-M2). Own waits (the database, kobd's own CPU) are never given up.
    waits: [std::sync::atomic::AtomicUsize; 3],
    /// Waits after which the step may not be given up: the bookkeeping of a commit that went
    /// through.
    no_abort: std::sync::atomic::AtomicUsize,
    /// Whose failure the step's retry is, set by kobd's own code where it raises the failure, never
    /// read from an error's text (finding R7C1-M1): the pause after it is that one's time.
    fault: std::sync::atomic::AtomicU8,
    /// The cursor whose header time was last asked of the node, and when.
    time_asked: Mutex<Option<(Hash32, tokio::time::Instant)>>,
    /// The progress rule (module documentation, *Progress*).
    rule: Mutex<Rule>,
    /// The cursor the last step stood at.
    cursor_seen: Mutex<Option<Hash32>>,
    /// Since when the chain authority goes on alone, counted in whole seconds
    /// (`cross_check_alone_secs_total`): from a step's start or end that found it alone to the next
    /// one that still does, so time not alone in between is not counted.
    alone_at: Mutex<Option<tokio::time::Instant>>,
    /// The lane proofs at a piece's end fetched so far, kept across steps, so that a step given up or failed in the
    /// middle resumes where it stopped (finding R9C1-H1): the piece's end and, per lane, the answer and who served it.
    end_proofs: Mutex<EndProofs>,
    /// Lane proofs answered (at the anchor and at a piece's end), for the progress rule ([`PROOF_PROGRESS_MIN`]).
    proofs_answered: std::sync::atomic::AtomicU64,
    /// Lane-proof calls that failed or timed out: a period with one is not excused by its proofs.
    proof_failures: std::sync::atomic::AtomicU64,
    /// The lanes one new piece takes ([`LANE_BUDGET_MIN`] to `MAX_BATCH_LANES`): what one step proves in its share of
    /// a period ([`PIECE_PROOF_SHARE`]) at the measured lane-proof call time.
    lane_budget: std::sync::atomic::AtomicUsize,
    /// Merged-block walks that ran out of one attempt's headers, by (chain block, merged block).
    merge_walks: Mutex<std::collections::HashMap<(Hash32, Hash32), crate::rpc::proof::MergeWalk>>,
    /// The merged blocks fetched for a batch whose proofs did not finish, by hash, with the node that served each. The
    /// next proof of a batch with the same merged blocks checks them again instead of fetching them again: a block is
    /// named by its hash, and `ChainProof::check_merged_block` checks it against that hash every time.
    ///
    /// The flag marks a block the last proof did not need, as those of chain blocks cut off a batch: it is kept for
    /// one more proof, the next step's, and then dropped. So at most two batches' merged blocks are held.
    merged_kept: Mutex<std::collections::HashMap<Hash32, (KeptBlock, bool)>>,
    /// The batch's last chain block when the node answered its lane proof that the block is not in the selected parent
    /// chain ([`Follower::below_the_lost_end`]).
    lost_end: Mutex<Option<Hash32>>,
    /// Tests: prove every user lane the window shows, as if each held a spend of a tracked output (the expensive case
    /// of R9-K), so that the lane-heavy paths are exercised against a store that tracks nothing.
    #[cfg(test)]
    prove_every_lane: std::sync::atomic::AtomicBool,
}

/// The state of the progress rule (module documentation, *Progress*).
#[derive(Debug)]
struct Rule {
    /// The follower's running time in ms, and its last tick.
    run_ms: u64,
    last_tick: tokio::time::Instant,
    /// The wall clock (ms) at the last tick: a jump against the monotonic clock is a pause.
    last_wall: u64,
    /// Earlier authorities, the newest last: whether each kept up, its excursions and the running
    /// time it left at, so that a node that gets the role back within the hour carries them on.
    past: Vec<(String, PastStint)>,
    /// The authority (`ChainSource::authority_node`) the period belongs to.
    authority: Option<String>,
    /// The period while the lag is above the tolerance, or was within the last period.
    period: Option<Period>,
    /// The last period ended without the gain, and the lag has not come within the tolerance
    /// since.
    failing: bool,
    /// The follower paused: the period starts again at the next check.
    restart: bool,
    /// The pause was the host's (a gap of the clocks): the period's wall-clock start
    /// ([`PERIOD_WALL_MAX`]) starts again too. A pause of kobd's own work keeps it.
    host_pause: bool,
    /// A period that failed, to hand the authority over for: why.
    failed: Option<String>,
    /// When a slow host clock was last warned about.
    clock_warned: Option<tokio::time::Instant>,
    /// This authority has kept up (its lag within the tolerance) since it leads: from then on its
    /// time above the tolerance is charged to [`EXCURSION_BUDGET`].
    kept_up: bool,
    /// The running time of the last check and whether the lag was above the tolerance then.
    last_check: Option<(u64, bool)>,
    /// The spans of running time this authority spent above the tolerance after it kept up, oldest
    /// first, within the last [`EXCURSION_WINDOW`].
    excursions: std::collections::VecDeque<(u64, u64)>,
    /// The authority deposed last, until its successor shows whether it was to blame.
    blame: Option<Blame>,
    /// Excursions of this authority that its budget already charged (the budget started again):
    /// kept with its stint.
    spent: std::collections::VecDeque<(u64, u64)>,
    /// The last handover found no other node: the backstop then only says so.
    lone: bool,
}

impl Rule {
    /// Keeps the stint of the authority `old` that ends now (whether it kept up, its excursions),
    /// for an hour of running time: a node that gets the role back within it goes on with them.
    fn keep_stint(&mut self, old: String) {
        let mut ex = std::mem::take(&mut self.spent);
        ex.extend(std::mem::take(&mut self.excursions));
        let kept = (self.kept_up, ex, self.run_ms);
        self.kept_up = false;
        self.past.retain(|(k, _)| *k != old);
        self.past.push((old, kept));
        if self.past.len() > 8 {
            self.past.remove(0);
        }
    }
}

/// What an earlier authority left: whether it kept up, its excursions, and the running time then.
type PastStint = (bool, std::collections::VecDeque<(u64, u64)>, u64);

/// A deposal waiting for its successor ([`ChainSource::deposal_confirmed`]).
#[derive(Debug, Clone)]
struct Blame {
    /// The deposed authority (`ChainSource::authority_node`).
    deposed: String,
    /// The cursor block's time at the deposal, and the local clock then (ms).
    cursor_ts: Option<u64>,
    at_ms: u64,
    /// The successor applied a block stamped between the two: chain that existed and the deposed
    /// authority did not serve.
    withheld: bool,
}

/// The lane proofs at one piece's end fetched so far ([`Follower::prove_lanes`]).
#[derive(Default)]
struct EndProofs {
    end: Option<Hash32>,
    /// The lane proofs the piece's end needs, for `lanes_pending` in `/v1/health`.
    want: usize,
    got: std::collections::HashMap<kaspa_hashes::Hash, (kaspa_rpc_core::GetSeqCommitLaneProofResponse, Origin)>,
}

/// The least rise of the lane proofs answered over one period that counts as progress while the cursor waits for
/// them (finding R9C1-H1): what [`PROOF_FETCHES`] calls in flight answer when each takes the whole per-call bound
/// (`rpc::SMALL_CALL_TIMEOUT`, 30 s), 48 a period of 180 s, and at least 8. A node slower than the bound times its calls
/// out (a failure, which no proof progress excuses); one within it answers at least this many.
const PROOF_PROGRESS_MIN: u64 = 8;

/// The share of a period one step's lane proofs may take when a new piece is sized: a third of `AUTHORITY_STALL`.
const PIECE_PROOF_SHARE: Duration = Duration::from_secs(60);

/// The fewest lanes a new piece is sized to (one chain block is always a piece, whatever its lanes).
const LANE_BUDGET_MIN: usize = 64;

/// A count of running waits of one kind, down again when this drops: whatever ends the wait, its
/// answer or a step given up in the middle (finding R7C1-M2).
struct Counted<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> Counted<'a> {
    fn up(c: &'a std::sync::atomic::AtomicUsize) -> Self {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Counted(c)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A period of the progress rule.
#[derive(Debug, Clone, Copy)]
struct Period {
    /// Its start on the running time, and the lag then (`None`: the time was not known; the first
    /// known lag takes its place).
    start_ms: u64,
    start_lag: Option<i64>,
    /// Since when the lag is within the tolerance (running time).
    calm_since: Option<u64>,
    /// The wall clock (ms) when it began: a period older than [`PERIOD_WALL_MAX`] fails whoever's
    /// time it was (finding R7C1-M1).
    wall_start: u64,
    /// The lag at `wall_start`: the backstop fires only if the lag has not fallen by
    /// [`PERIOD_WALL_GAIN`] since.
    wall_lag: Option<i64>,
    /// The lane proofs answered, and the lane-proof calls failed, when it began ([`PROOF_PROGRESS_MIN`]).
    proofs: u64,
    proof_failures: u64,
}

/// How often the free space of the data directory and the size of the database are measured.
const DISK_EVERY: Duration = Duration::from_secs(60);

/// Lean storage: the pause between batches while one hit its limits and there is more to delete.
const LEAN_BUSY_EVERY: Duration = Duration::from_millis(100);
/// Lean storage: the pause after a batch that found nothing more to delete.
const LEAN_IDLE_EVERY: Duration = Duration::from_secs(30);
/// Lean storage prunes only while the store follows the node. When the store is behind the node by
/// more than this many DAA, a minute at 10 blocks a second, it catches up first with every step of
/// the follower going to the chain, and the pruning waits.
const LEAN_MAX_LAG_DAA: u64 = 600;

/// Chain-proof requests of one batch in flight at once: the merged blocks of its transactions that
/// can matter to KOB, and the lanes new at the anchor.
///
/// Each is a round trip to the primary, about 0.3 s to a remote node. Asked one after another, the
/// merged blocks alone cost a window of the TN10 soak (32 chain blocks, 4 s of chain, 5 or more
/// such blocks) 2 s or more, after its parallel fetch: the follower ran at 1 to 1.5 times chain
/// speed whatever `fetch_parallel` was, and fell behind after every restart.
///
/// The node clients of the indexer have as many connections for the small calls
/// (`rpc::WrpcConfig::small_connections`), since a connection carries one request at a time.
pub const PROOF_FETCHES: usize = 8;

/// A merged block of a batch: its hash, the chain blocks that accepted its transactions that can
/// matter to KOB, those transactions, and the block.
type MergedBlock<'a> = (Hash32, Vec<usize>, Vec<&'a crate::rpc::types::Tx>, KeptBlock);

/// A merged block and the node that served it.
type KeptBlock = (kaspa_consensus_core::block::Block, Origin);

/// Runs of flagged chain blocks of a window from `start` (chain `hashes`), as (the chain block
/// before the run, the index of its first block, the number of blocks). Runs with no more than
/// `MERGE_GAP` unflagged chain blocks between them are fetched as one, because a round trip costs
/// more than a few chain blocks.
fn flag_runs(flags: &[bool], start: Hash32, hashes: &[Hash32]) -> Vec<(Hash32, usize, usize)> {
    const MERGE_GAP: usize = 3;
    let mut runs: Vec<(Hash32, usize, usize)> = vec![];
    for (i, f) in flags.iter().enumerate() {
        if !*f {
            continue;
        }
        match runs.last_mut() {
            Some((_, first, len)) if *first + *len + MERGE_GAP >= i => *len = i + 1 - *first,
            _ => runs.push((if i == 0 { start } else { hashes[i - 1] }, i, 1)),
        }
    }
    // More runs than that are one span from the first flagged block to the last: the cross-check
    // then asks at most MAX_BODY_RUNS requests per window, or one copy of the span.
    if runs.len() > MAX_BODY_RUNS {
        let (before, first, _) = runs[0];
        let (last, len) = runs.last().map(|r| (r.1, r.2)).expect("runs");
        runs = vec![(before, first, last + len - first)];
    }
    runs
}

/// Most runs of flagged chain blocks a window is re-read in ([`flag_runs`]).
pub const MAX_BODY_RUNS: usize = 4;

/// `ask` of each of `items`, at most `limit` in flight, the answers in the order of `items`.
///
/// Nothing is asked before the stream is polled. Dropping it cancels what is in flight, so a
/// caller that stops at a failure asks for nothing more.
fn asked_in_order<T, F, Fut>(items: impl IntoIterator<Item = T>, limit: usize, ask: F) -> impl futures_util::Stream<Item = Fut::Output>
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future,
{
    futures_util::stream::iter(items).map(ask).buffered(limit.max(1))
}

/// Whether a step failure is routine and not worth a warning.
///
/// A routine failure is the tips of two nodes differing for a moment, until it has repeated as
/// often as it takes to replace a node (`attempt` failures in a row), and a tip reorg
/// ([`TIP_REORG`]) that did not repeat yet.
fn retry_is_routine(reason: &str, attempt: u32, cross_wait: bool) -> bool {
    // Waiting for a cross-checking node (kobd's own typed verdict, `cross_wait`) is logged by
    // `rpc::multi` and shown in `/v1/health`. The rest decides only the log level.
    cross_wait
        || (reason.contains(crate::rpc::multi::TIPS_DIFFER) && attempt < crate::rpc::multi::STALLS_BEFORE_REPLACING)
        || (reason.starts_with(TIP_REORG) && attempt < 3)
}

/// The network's pruning depth in time (ms): a block younger than this by its verified time is
/// within every synced node's reach (rusty-kaspa v2.1.0 `pruning_depth` at its block rate, about
/// 30 h on mainnet).
fn pruning_horizon_ms(network: &str) -> i64 {
    use kaspa_consensus_core::config::params::{MAINNET_PARAMS, TESTNET_PARAMS};
    let p = if network == "mainnet" { &MAINNET_PARAMS } else { &TESTNET_PARAMS };
    (p.pruning_depth() * 1_000 / p.bps().max(1)) as i64
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl<S: ChainSource> Follower<S> {
    /// Creates a follower of `source` that commits to `ingest` and reports to `health`.
    pub fn new(
        source: Arc<S>,
        ingest: Arc<Mutex<Ingest>>,
        cfg: FollowerConfig,
        health: Arc<HealthState>,
        events: broadcast::Sender<Arc<IndexEvent>>,
    ) -> Self {
        let window = Mutex::new(cfg.window());
        let prefetch = tokio::sync::Mutex::new(Prefetch::new(cfg.prefetch_limits()));
        let lean = ingest.lock().unwrap_or_else(|e| e.into_inner()).prunes();
        let sim = source.simulated_clock_ms();
        let clock_at = sim.unwrap_or_else(now_ms);
        let proof =
            cfg.chain_proof.clone().filter(|_| source.proves_chain()).map(|p| Arc::new(Mutex::new(ChainProof::new(p, &cfg.network))));
        if let Some(p) = &proof {
            // The floor's targets of the last run, not the fixed minimum.
            let g = ingest.lock().unwrap_or_else(|e| e.into_inner());
            if let (Ok(Some(s)), Ok(Some(c))) = (super::db::meta_get(g.conn(), crate::rpc::proof::FLOOR_META_KEY), g.cursor()) {
                let n = p.lock().unwrap_or_else(|e| e.into_inner()).seed_floor(&s, c.daa);
                tracing::info!(headers = n, "chain proofs: the difficulty floor starts from the stored targets");
            }
        }
        Follower {
            source,
            ingest,
            cfg,
            health,
            events,
            last_status: Mutex::new(None),
            window,
            cursor_blue: Mutex::new(None),
            cursor_ts: Mutex::new(None),
            prefetch,
            lean_next: Mutex::new(lean.then(std::time::Instant::now)),
            pace: Mutex::new((BackfillPace::default(), std::time::Instant::now())),
            disk_next: Mutex::new(std::time::Instant::now()),
            quotes_minute: Mutex::new(0),
            chain_failures: Mutex::new((0, String::new())),
            progress_at: Mutex::new(std::time::Instant::now()),
            tip_reorgs: Mutex::new(TipReorgs::default()),
            proof,
            contradiction_unsynced: std::sync::atomic::AtomicBool::new(false),
            checked_authority: Mutex::new(None),
            test_clock: sim.map(|ms| (tokio::time::Instant::now(), ms)),
            waits: Default::default(),
            no_abort: std::sync::atomic::AtomicUsize::new(0),
            fault: std::sync::atomic::AtomicU8::new(WAIT_AUTHORITY),
            time_asked: Mutex::new(None),
            rule: Mutex::new(Rule {
                run_ms: 0,
                last_tick: tokio::time::Instant::now(),
                last_wall: clock_at,
                past: vec![],
                authority: None,
                period: None,
                failing: false,
                restart: false,
                host_pause: false,
                failed: None,
                clock_warned: None,
                kept_up: false,
                last_check: None,
                excursions: Default::default(),
                blame: None,
                spent: Default::default(),
                lone: false,
            }),
            cursor_seen: Mutex::new(None),
            alone_at: Mutex::new(None),
            end_proofs: Mutex::new(EndProofs::default()),
            proofs_answered: std::sync::atomic::AtomicU64::new(0),
            proof_failures: std::sync::atomic::AtomicU64::new(0),
            lane_budget: std::sync::atomic::AtomicUsize::new(crate::rpc::proof::MAX_BATCH_LANES),
            merge_walks: Mutex::new(Default::default()),
            merged_kept: Mutex::new(Default::default()),
            lost_end: Mutex::new(None),
            #[cfg(test)]
            prove_every_lane: Default::default(),
        }
    }

    /// The cursor block's age by its verified header time and the local wall clock, when known.
    fn cursor_age_ms(&self) -> Option<i64> {
        let cursor = *self.cursor_seen.lock().unwrap_or_else(|e| e.into_inner());
        let ts = self.cursor_ts.lock().unwrap_or_else(|e| e.into_inner()).filter(|(h, _)| Some(*h) == cursor).map(|(_, t)| t)?;
        Some(self.wall_ms() as i64 - ts as i64)
    }

    /// Sets the local clock to read `unix_ms` now and run on with the monotonic clock (tests whose
    /// blocks carry a fixed or a virtual time). Without it the local clock is the wall clock.
    pub fn set_clock_at(&mut self, unix_ms: u64) {
        self.test_clock = Some((tokio::time::Instant::now(), unix_ms));
        self.rule().last_wall = unix_ms;
    }

    /// The local wall clock in Unix ms, which the lag is taken from: real time, so a
    /// host suspend does not make every later lag read low. Tests may set another
    /// ([`Follower::set_clock_at`]).
    fn wall_ms(&self) -> u64 {
        match self.test_clock {
            Some((at, ms)) => ms + at.elapsed().as_millis() as u64,
            None => now_ms(),
        }
    }

    fn rule(&self) -> std::sync::MutexGuard<'_, Rule> {
        self.rule.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `f`, with the follower waiting on `whose` time meanwhile (module documentation, *Progress*):
    /// another node's ([`WAIT_OTHER`]) or its own ([`WAIT_OWN`]) does not advance the authority's
    /// running time.
    async fn waiting_on<T>(&self, whose: u8, f: impl std::future::Future<Output = T>) -> T {
        self.tick();
        let _wait = Counted::up(&self.waits[whose as usize]);
        let r = f.await;
        self.tick();
        r
    }

    /// Whose time it is now (module documentation, *Progress*): the follower's own while one of its
    /// own waits runs, else the authority's while a wait on it is marked, else another node's while
    /// one on another node runs, else the authority's. Only kobd's own guards decide it.
    fn whose_time(&self) -> u8 {
        use std::sync::atomic::Ordering::Relaxed;
        if self.waits[WAIT_OWN as usize].load(Relaxed) > 0 {
            WAIT_OWN
        } else if self.waits[WAIT_AUTHORITY as usize].load(Relaxed) == 0 && self.waits[WAIT_OTHER as usize].load(Relaxed) > 0 {
            WAIT_OTHER
        } else {
            WAIT_AUTHORITY
        }
    }

    /// The step's retry is `whose` failure (kobd's own call site says so, finding R7C1-M1).
    fn fault(&self, whose: u8) {
        self.fault.store(whose, std::sync::atomic::Ordering::Relaxed);
    }

    /// A retry after kobd's own failure (its database): the pause after it is its own time.
    fn own_failure(&self, msg: String) -> StepOutcome {
        self.fault(WAIT_OWN);
        StepOutcome::Retry(msg)
    }

    /// One tick of the follower's running time (module documentation, *Progress*), then the
    /// progress rule at that moment ([`Follower::judge`]). The time since the last tick advances
    /// the authority's running time only while the follower waits on the authority; time it waits
    /// on another node or on itself moves the period's starting lag up by as much, so the lag it
    /// adds is not the authority's either. A gap longer than [`PAUSE_CAP`] on the monotonic clock,
    /// or between it and the wall clock (a host suspend, a step of the wall clock), is a pause of
    /// the follower, which starts the period again.
    fn tick(&self) {
        let now = tokio::time::Instant::now();
        let wall = self.wall_ms();
        let whose = self.whose_time();
        let jumped = {
            let mut r = self.rule();
            let gap = now.saturating_duration_since(r.last_tick).as_millis() as i64;
            let wall_gap = wall as i64 - r.last_wall as i64;
            r.last_tick = now;
            r.last_wall = wall;
            let cap = PAUSE_CAP.as_millis() as i64;
            let skew = wall_gap - gap;
            if gap > cap || skew.abs() > cap {
                r.restart = true;
                r.host_pause = true;
                (skew.abs() > cap).then_some(skew)
            } else {
                if whose == WAIT_AUTHORITY {
                    r.run_ms = r.run_ms.saturating_add(gap.max(0) as u64);
                } else if let Some(p) = r.period.as_mut() {
                    p.start_lag = p.start_lag.map(|l| l + gap.max(0));
                }
                None
            }
        };
        if let Some(skew) = jumped {
            tracing::info!(secs = skew / 1_000, "the wall clock moved against the monotonic clock (a host suspend or a clock step): the progress rule's period starts again");
        }
        self.judge(true);
    }

    /// `f`, with the running time ticking (and the progress rule judging) every second while it
    /// runs. With `abort`, it gives up on `f` (`None`) once the rule found the authority failing
    /// and no database task of the follower runs, so that a node that holds its answer back does
    /// not keep the role while it does (finding R6C1-M1).
    async fn ticked<T>(&self, abort: bool, f: impl std::future::Future<Output = T>) -> Option<T> {
        let mut f = std::pin::pin!(f);
        loop {
            tokio::select! {
                biased;
                o = &mut f => return Some(o),
                _ = tokio::time::sleep(TICK) => {
                    self.tick();
                    if abort
                        && self.waits[WAIT_OWN as usize].load(std::sync::atomic::Ordering::Relaxed) == 0
                        && self.no_abort.load(std::sync::atomic::Ordering::Relaxed) == 0
                        && self.rule().failed.is_some()
                    {
                        return None;
                    }
                }
            }
        }
    }

    /// The progress rule at the cursor `cursor`, with its header time learnt first when unknown
    /// ([`Follower::judge`]).
    async fn pace(&self, cursor: Hash32) -> PaceState {
        self.learn_cursor_time(cursor).await;
        self.judge(false)
    }

    /// The progress rule now (module documentation, *Progress*), at every tick and at the end of
    /// every step: the lag is the local wall clock minus the header time of the cursor as last
    /// committed, so a lag that rises above the tolerance inside a long step is seen while it is
    /// there (finding R6C1-M1). The verdict is published in `/v1/health` (`authority_pace`); a confirmed
    /// deposal is told the source ([`ChainSource::deposal_confirmed`]). A period that failed is
    /// left for [`Follower::hand_over`]. With `at_tick`, a cursor whose time is not known is left
    /// for the end of the step, after its header was asked for.
    fn judge(&self, at_tick: bool) -> PaceState {
        let Some(cursor) = *self.cursor_seen.lock().unwrap_or_else(|e| e.into_inner()) else {
            return PaceState::Unknown;
        };
        let ts = self.cursor_ts.lock().unwrap_or_else(|e| e.into_inner()).filter(|(h, _)| *h == cursor).map(|(_, t)| t);
        let wall = self.wall_ms();
        let lag = ts.map(|t| wall as i64 - t as i64);
        let (answered, pfail) = (
            self.proofs_answered.load(std::sync::atomic::Ordering::Relaxed),
            self.proof_failures.load(std::sync::atomic::Ordering::Relaxed),
        );
        // A cursor whose time is not known yet (a start, a rewind, a header that did not hash) is
        // judged at the end of a step, after its header was asked for, not by the ticks before.
        if at_tick && lag.is_none() {
            return PaceState::Unknown;
        }
        let key = self.source.authority_node();
        let tol = self.cfg.authority_lag_tolerance.as_millis() as i64;
        let stall = self.cfg.authority_stall.as_millis() as u64;
        let budget = EXCURSION_BUDGET.as_millis() as u64;
        let window = EXCURSION_WINDOW.as_millis() as u64;
        let (state, warn_clock, confirm) = {
            let mut g = self.rule();
            let r = &mut *g;
            if r.authority.as_deref() != Some(key.as_str()) {
                // A new authority, or the first step: it begins with no period. Whether it kept up
                // and its excursions follow the node within the hour.
                if let Some(old) = r.authority.take() {
                    r.keep_stint(old);
                }
                let back = r.past.iter().position(|(k, _)| *k == key).map(|i| r.past.remove(i).1);
                (r.kept_up, r.excursions) = match back {
                    Some((kept, ex, at)) if r.run_ms.saturating_sub(at) < window => (kept, ex),
                    _ => (false, Default::default()),
                };
                r.authority = Some(key.clone());
                r.period = None;
                r.failing = false;
                r.failed = None;
                r.last_check = None;
            }
            let run = r.run_ms;
            if std::mem::take(&mut r.restart) {
                let host = std::mem::take(&mut r.host_pause);
                if let Some(p) = r.period.as_mut() {
                    let (wall_start, wall_lag) = if host { (wall, lag) } else { (p.wall_start, p.wall_lag) };
                    *p = Period {
                        start_ms: run,
                        start_lag: lag,
                        calm_since: None,
                        wall_start,
                        wall_lag,
                        proofs: answered,
                        proof_failures: pfail,
                    };
                }
                // The pause is not an excursion of the authority.
                r.last_check = None;
            }
            // The running time since the last check is charged as the lag stood then: above the
            // tolerance, after this authority kept up, it is an excursion. Only the time the
            // follower waits on the authority is on the running time, so nothing else is charged.
            let above = lag.is_none_or(|l| l > tol);
            if let Some((prev, was_above)) = r.last_check {
                if was_above && r.kept_up && run > prev {
                    match r.excursions.back_mut() {
                        Some(last) if last.1 == prev => last.1 = run,
                        _ => r.excursions.push_back((prev, run)),
                    }
                }
            }
            r.last_check = Some((run, above));
            let from = run.saturating_sub(window);
            while r.excursions.front().is_some_and(|e| e.1 <= from) {
                r.excursions.pop_front();
            }
            let used: u64 = r.excursions.iter().map(|&(a, b)| b - a.max(from)).sum();
            let mut gained_period = false;
            let state = match lag {
                Some(l) if l <= tol => {
                    if let Some(p) = r.period.as_mut() {
                        let calm = *p.calm_since.get_or_insert(run);
                        if run.saturating_sub(calm) >= stall {
                            r.period = None;
                        }
                    }
                    r.failing = false;
                    r.kept_up = true;
                    PaceState::KeepingUp
                }
                _ => {
                    let p = r.period.get_or_insert(Period {
                        start_ms: run,
                        start_lag: lag,
                        calm_since: None,
                        wall_start: wall,
                        wall_lag: lag,
                        proofs: answered,
                        proof_failures: pfail,
                    });
                    p.calm_since = None;
                    if p.start_lag.is_none() {
                        p.start_lag = lag;
                    }
                    let wall_max = PERIOD_WALL_MAX.as_millis() as u64;
                    let progressed = matches!((p.wall_lag, lag), (Some(a), Some(b)) if a - b >= PERIOD_WALL_GAIN.as_millis() as i64);
                    if wall.saturating_sub(p.wall_start) > wall_max && progressed {
                        // The backstop's window passed with progress: a new window.
                        (p.wall_start, p.wall_lag) = (wall, lag);
                    } else if wall.saturating_sub(p.wall_start) > wall_max {
                        // The backstop: so long above the tolerance with no progress, whoever's time
                        // it was. With no other node to hand over to (`lone`), the health says so
                        // and no step is given up for nothing.
                        let why = format!(
                            "the chain authority does not keep up with real time: the cursor's chain block has been more than {} s behind the local clock for {} minutes without gaining {} s on it",
                            tol / 1_000,
                            wall_max / 60_000,
                            PERIOD_WALL_GAIN.as_secs()
                        );
                        *p = Period {
                            start_ms: run,
                            start_lag: lag,
                            calm_since: None,
                            wall_start: wall,
                            wall_lag: lag,
                            proofs: answered,
                            proof_failures: pfail,
                        };
                        if !r.lone {
                            r.failed = Some(why);
                        }
                        r.failing = true;
                    } else if run.saturating_sub(p.start_ms) >= stall {
                        let need = (stall / 2) as i64;
                        let gained = matches!((p.start_lag, lag), (Some(a), Some(b)) if a - b >= need);
                        // The chain's own proving load is no failure of the node (finding R9C1-H1): a period in which the lane
                        // proofs answered rose by at least PROOF_PROGRESS_MIN, every lane-proof call answered within its
                        // own bound, is progress although the cursor waits for them.
                        let proof_min = PROOF_PROGRESS_MIN
                            .max(stall.saturating_mul(PROOF_FETCHES as u64) / crate::rpc::SMALL_CALL_TIMEOUT.as_millis() as u64);
                        let proved = answered.saturating_sub(p.proofs) >= proof_min && pfail == p.proof_failures;
                        if !gained && !proved {
                            let secs = |l: Option<i64>| l.map_or("an unknown time".to_string(), |l| format!("{} s", l / 1_000));
                            r.failed = Some(format!(
                                "the chain authority does not keep up with real time: in {} s of the time the follower waited on it the cursor's chain block went from {} to {} behind the local clock; it must gain {} s on it, or come within {} s",
                                stall / 1_000,
                                secs(p.start_lag),
                                secs(lag),
                                need / 1_000,
                                tol / 1_000
                            ));
                        }
                        gained_period = gained;
                        r.failing = !gained && !proved;
                        *p = Period {
                            start_ms: run,
                            start_lag: lag,
                            calm_since: None,
                            wall_start: wall,
                            wall_lag: lag,
                            proofs: answered,
                            proof_failures: pfail,
                        };
                    }
                    // Past the budget of excursions: failing as well, and the budget starts again.
                    if !r.failing && r.kept_up && used > budget {
                        r.failed = Some(format!(
                            "the chain authority does not keep up with real time: after it kept up it held the lag above {} s for {} s of the time the follower waited on it within the last {} minutes (at most {} s)",
                            tol / 1_000,
                            used / 1_000,
                            window / 60_000,
                            budget / 1_000
                        ));
                        r.failing = true;
                        // The budget starts again, and what was spent is kept for the stint, so that
                        // a node deposed for it comes back with it spent.
                        let spent = std::mem::take(&mut r.excursions);
                        r.spent.extend(spent);
                    }
                    match (r.failing, lag) {
                        (true, _) => PaceState::Failing,
                        (false, None) => PaceState::Unknown,
                        (false, Some(_)) => PaceState::Gaining,
                    }
                }
            };
            // The authority deposed last: to blame once its successor keeps up after serving chain
            // the deposed one had not; no one is, if the successor fails too, or the deposed one
            // leads again.
            let mut confirm = false;
            if let Some(b) = &r.blame {
                if b.deposed == key || state == PaceState::Failing {
                    r.blame = None;
                } else if b.withheld && (state == PaceState::KeepingUp || gained_period) {
                    confirm = true;
                    r.blame = None;
                } else if ts.is_some_and(|t| t >= b.at_ms) {
                    // It served everything that existed at the deposal, none of it held back.
                    r.blame = None;
                }
            }
            // The cursor block stamped far ahead of the local clock: the host clock is slow.
            let ahead = lag.is_some_and(|l| -l > CLOCK_AHEAD_WARN.as_millis() as i64);
            let warn = ahead && r.clock_warned.is_none_or(|t| t.elapsed() >= CLOCK_WARN_EVERY);
            if warn {
                r.clock_warned = Some(tokio::time::Instant::now());
            }
            (state, warn, confirm)
        };
        if warn_clock {
            tracing::warn!(
                ahead_secs = lag.map_or(0, |l| -l / 1_000),
                "the cursor's chain block is stamped ahead of the local clock by more than a miner may stamp it: the host clock is slow (set it: NTP). The rule that judges the chain authority assumes a clock within 30 s of real time"
            );
        }
        if confirm {
            tracing::info!(
                "the chain authority deposed last held back chain its successor served (a strike, where the resolvers picked it)"
            );
            self.source.deposal_confirmed();
        }
        let pace = AuthorityPace {
            state,
            lag_ms: lag,
            tolerance_ms: self.cfg.authority_lag_tolerance.as_millis() as u64,
            at_unix_ms: now_ms(),
        };
        self.health.update(|h| {
            h.authority_pace = Some(pace);
            if matches!(state, PaceState::KeepingUp | PaceState::Gaining) {
                h.last_progress_unix_ms = now_ms();
            }
        });
        state
    }

    /// The header time of the cursor's chain block, from its header when no batch applied it
    /// (after a start, a rewind, or a batch whose header did not hash with chain proofs off),
    /// asked at most every [`TIME_ASK_AGAIN`]. A header counts only when it hashes to the cursor.
    async fn learn_cursor_time(&self, cursor: Hash32) {
        if self.cursor_ts.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|(h, _)| h == cursor) {
            return;
        }
        {
            let mut asked = self.time_asked.lock().unwrap_or_else(|e| e.into_inner());
            if asked.is_some_and(|(h, t)| h == cursor && t.elapsed() < TIME_ASK_AGAIN) {
                return;
            }
            *asked = Some((cursor, tokio::time::Instant::now()));
        }
        if let Ok(Some((b, _))) = self.source.block(cursor, false).await {
            let h = &b.header;
            if h.hash.as_bytes() == cursor.0 && kaspa_consensus_core::hashing::header::hash(h) == h.hash {
                *self.cursor_ts.lock().unwrap_or_else(|e| e.into_inner()) = Some((cursor, h.timestamp));
                self.health.update(|s| s.cursor_time_unix_ms = Some(h.timestamp));
            }
        }
    }

    /// A chain request of the authority (`what`) failed: counted when it failed on the wire.
    fn chain_failed(&self, what: &str, e: &RpcError) {
        if crate::rpc::failover::node_failure(e) {
            self.count_chain_failure(format!("{what}: {e}"));
        }
    }

    fn count_chain_failure(&self, what: String) {
        let mut g = self.chain_failures.lock().unwrap_or_else(|e| e.into_inner());
        g.0 = g.0.saturating_add(1);
        g.1 = what;
    }

    /// The authority answered from the cursor, or the cursor moved: the failures on the wire in a
    /// row and their stall begin again. Whether an answer is progress is the progress rule's
    /// ([`Follower::pace`]).
    fn chain_answered(&self) {
        self.chain_failures.lock().unwrap_or_else(|e| e.into_inner()).0 = 0;
        *self.progress_at.lock().unwrap_or_else(|e| e.into_inner()) = std::time::Instant::now();
        *self.tip_reorgs.lock().unwrap_or_else(|e| e.into_inner()) = TipReorgs::default();
    }

    /// After a step: when a period of the progress rule failed (module documentation,
    /// *Progress*), or the authority's chain requests failed on the wire often enough in a row
    /// while the cursor stalled long enough, the source is told
    /// ([`ChainSource::authority_failing`]). `Some`: another node is the authority now.
    async fn hand_over(&self) -> Option<StepOutcome> {
        let behind = self.rule().failed.take();
        let (n, last) = self.chain_failures.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let stalled = self.progress_at.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
        let reorg_stall = std::mem::take(&mut self.tip_reorgs.lock().unwrap_or_else(|e| e.into_inner()).stalled);
        let wire = n >= self.cfg.authority_failures.max(1) && (stalled >= self.cfg.authority_stall || reorg_stall);
        if behind.is_none() && !wire {
            return None;
        }
        let cursor = self.blocking(|i| i.cursor()).await.ok().flatten()?;
        let why = match behind {
            Some(why) => why,
            None => format!("{n} chain requests failed in a row, the last {last}; no progress for {} s", stalled.as_secs()),
        };
        let moved = self.source.authority_failing(cursor.hash, &why).await;
        // Whatever the source did, the count begins again: the next try needs as many failures.
        // With no other node, the next period of the progress rule asks again.
        self.chain_failures.lock().unwrap_or_else(|e| e.into_inner()).0 = 0;
        self.rule().lone = !moved;
        if !moved {
            return None;
        }
        // The new authority gets a period of its own. The deposed one is to blame (a strike, longer
        // away) only if its successor keeps up after serving chain that existed at the deposal.
        let cursor_ts = self.cursor_ts.lock().unwrap_or_else(|e| e.into_inner()).filter(|(h, _)| *h == cursor.hash).map(|(_, t)| t);
        {
            let mut r = self.rule();
            let deposed = r.authority.take().unwrap_or_default();
            // Its stint is kept: back within the hour, it goes on with its budget spent.
            r.keep_stint(deposed.clone());
            r.blame = Some(Blame { deposed, cursor_ts, at_ms: self.wall_ms(), withheld: false });
            r.period = None;
            r.failing = false;
        }
        *self.progress_at.lock().unwrap_or_else(|e| e.into_inner()) = std::time::Instant::now();
        // The plan was made on the old authority's chain, and the window sized for its link.
        self.prefetch.lock().await.discard();
        *self.win() = self.cfg.window();
        let msg = format!("the chain authority's chain requests kept failing ({why}): another node is the chain authority now");
        self.set_state(FollowerState::CatchingUp, Some(msg.clone()));
        Some(StepOutcome::Handover(msg))
    }

    /// Measures about once a minute the free bytes of the file system of the data directory and
    /// the size of the database.
    ///
    /// They are published in `/v1/health`, `kob_data_dir_free_bytes` and `kob_indexer_db_bytes`, so
    /// a disk that fills up is seen before it stops the store.
    async fn disk_tick(&self) {
        {
            let mut next = self.disk_next.lock().unwrap_or_else(|e| e.into_inner());
            if *next > std::time::Instant::now() {
                return;
            }
            *next = std::time::Instant::now() + DISK_EVERY;
        }
        let db = self.blocking(|i| i.conn().path().filter(|p| !p.is_empty()).map(std::path::PathBuf::from)).await;
        let Some(db) = db else { return };
        let (free, size) = tokio::task::spawn_blocking(move || {
            let dir = db.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
            (crate::disk::free_bytes(&dir), crate::disk::db_bytes(&db))
        })
        .await
        .unwrap_or((None, None));
        self.health.update(|h| {
            h.data_dir_free_bytes = free;
            h.db_bytes = size;
        });
    }

    /// Samples the top of the KAS books once a wall-clock minute ([`super::quotes`]).
    ///
    /// A store behind the node has an old book, so it samples nothing.
    async fn quotes_tick(&self) {
        let now = now_ms() as i64;
        let minute = now - now.rem_euclid(60_000);
        {
            let mut m = self.quotes_minute.lock().unwrap_or_else(|e| e.into_inner());
            if *m >= minute {
                return;
            }
            *m = minute;
        }
        let snap = self.health.snapshot();
        if !snap.within_lag_tolerance() {
            return;
        }
        // The settle depth plays no part in a book.
        let ctx = super::reads::ReadCtx { node_daa: snap.node_daa, settle_depth_daa: 0, now_unix: Some((now / 1_000) as u64) };
        if let Err(e) = self.blocking(move |i| i.sample_quotes(&ctx, now)).await {
            tracing::warn!(error = %e, "quotes: sampling the books failed; trying again next minute");
        }
    }

    /// Updates how fast the store closes in on the node and when it will have, while it is
    /// catching up.
    ///
    /// The rate comes from the lag over the last minute and is published as `catch_up` of the
    /// health and the status line. It is cleared once the store follows.
    fn note_catch_up(&self) {
        let h = self.health.snapshot();
        let lag = h.lag_daa().filter(|_| h.state == FollowerState::CatchingUp && h.cursor_daa > 0);
        let catch_up = lag.and_then(|l| {
            let mut g = self.pace.lock().unwrap_or_else(|e| e.into_inner());
            let at = g.1.elapsed().as_secs_f64();
            let (rate, eta) = g.0.push(at, l, h.cursor_daa);
            rate.map(|rate_daa_per_sec| CatchUp { rate_daa_per_sec, eta_seconds: eta })
        });
        if lag.is_none() {
            self.pace.lock().unwrap_or_else(|e| e.into_inner()).0 = BackfillPace::default();
        }
        if catch_up != h.catch_up {
            self.health.update(|h| h.catch_up = catch_up);
        }
    }

    /// Runs one bounded pruning batch of lean storage when it is due, see [`super::lean`].
    ///
    /// The follower runs it between its steps, so the store has one writer and the batch, a short
    /// transaction, never overlaps a commit.
    async fn lean_tick(&self) {
        let due = self.lean_next.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t <= std::time::Instant::now());
        if !due {
            return;
        }
        let snap = self.health.snapshot();
        // Behind by the cursor block's verified age, or by the node's claim: either only pauses the
        // pruning, and the retention is counted from the cursor below, so a claim can make it delete
        // nothing a correct claim keeps.
        let far = |d: u64| d > LEAN_MAX_LAG_DAA;
        if snap.lag_seconds(self.wall_ms()).is_some_and(|s| far(s.saturating_mul(10))) || snap.lag_daa().is_some_and(far) {
            *self.lean_next.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now() + LEAN_BUSY_EVERY);
            return;
        }
        // The retention is counted from the cursor: a node's claim far ahead would make it cut
        // history a correct claim keeps.
        let began = std::time::Instant::now();
        let next = match self.blocking(move |i| i.prune_batch(None)).await {
            Ok(Some(rep)) => {
                if rep.over_cap != snap.lean_over_cap {
                    if rep.over_cap {
                        tracing::warn!("lean storage: the store is above its size cap (lean_max_db_mb); pruning closed orders to the reorg window");
                    }
                    self.health.update(|h| h.lean_over_cap = rep.over_cap);
                }
                if rep.rows > 0 || rep.pages > 0 {
                    tracing::debug!(orders = rep.orders, rows = rep.rows, pages = rep.pages, more = rep.more, "storage: pruned");
                    self.health.update(|h| {
                        h.lean_orders_pruned_total += rep.orders as u64;
                        h.lean_rows_pruned_total += rep.rows as u64;
                    });
                }
                if rep.more {
                    // A pause of twice the batch, so pruning takes a third of the thread at most,
                    // and at least the base pause.
                    LEAN_BUSY_EVERY.max(began.elapsed() * 2)
                } else {
                    LEAN_IDLE_EVERY
                }
            }
            Ok(None) => LEAN_IDLE_EVERY,
            Err(e) => {
                tracing::warn!(error = %e, "storage: pruning failed; trying again later");
                self.health.update(|h| h.lean_prune_failures_total += 1);
                LEAN_IDLE_EVERY
            }
        };
        *self.lean_next.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now() + next);
    }

    fn win(&self) -> std::sync::MutexGuard<'_, BatchWindow> {
        self.window.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The blue score of the cursor, remembered from the last applied header, else asked from the
    /// node.
    async fn cursor_blue(&self, cursor: Hash32) -> Result<Option<u64>, RpcError> {
        if let Some((h, b)) = *self.cursor_blue.lock().unwrap_or_else(|e| e.into_inner()) {
            if h == cursor {
                return Ok(Some(b));
            }
        }
        let b = self.source.block_blue_score(cursor).await?;
        if let Some(b) = b {
            *self.cursor_blue.lock().unwrap_or_else(|e| e.into_inner()) = Some((cursor, b));
        }
        Ok(b)
    }

    /// The window of the next request from `cursor`.
    ///
    /// A `None` blue score of the cursor means the node does not know it. The unbounded request
    /// then fails fast with `cannot find header` and the walk-back runs.
    async fn plan(&self, cursor: Hash32) -> Result<WindowPlan, RpcError> {
        let extra = self.cfg.min_confirmations;
        let Some(cursor_blue) = self.cursor_blue(cursor).await? else {
            return Ok(WindowPlan { min_confirmations: extra, until_blue: None, span: u64::MAX, timeout_scale: 1 });
        };
        let sink_blue = self.source.sink_blue_score().await?;
        let (plan, window) = {
            let w = self.win();
            (w.plan(cursor_blue, sink_blue, extra), w.current())
        };
        self.health.update(|h| {
            h.lag_blue = Some(sink_blue.saturating_sub(cursor_blue));
            h.batch_window_blue = Some(window);
        });
        Ok(plan)
    }

    /// `f` on the store, on the blocking pool. Its time is the follower's own, not the authority's:
    /// it does not count on the running time, and one longer than [`PAUSE_CAP`] (a slow disk) is a
    /// pause of the follower (module documentation, *Progress*).
    async fn blocking<T: Send + 'static>(&self, f: impl FnOnce(&mut Ingest) -> T + Send + 'static) -> T {
        let ing = self.ingest.clone();
        self.tick();
        let _own = Counted::up(&self.waits[WAIT_OWN as usize]);
        let t0 = tokio::time::Instant::now();
        let r = tokio::task::spawn_blocking(move || f(&mut ing.lock().unwrap_or_else(|e| e.into_inner()))).await;
        if t0.elapsed() > PAUSE_CAP {
            self.rule().restart = true;
        }
        // The time since the last tick is the follower's own.
        self.tick();
        r.expect("blocking task panicked")
    }

    fn set_state(&self, state: FollowerState, err: Option<String>) {
        self.health.update(|h| {
            h.state = state;
            h.last_poll_unix_ms = now_ms();
            // Progress ends a halt or a storage error. A node error between two failed commits does
            // not.
            if matches!(state, FollowerState::Following | FollowerState::CatchingUp) {
                h.halt_reason = None;
            }
            if let Some(e) = err {
                h.last_error = Some(e);
            }
        });
    }

    /// A record-log write failed. Stops following, with state `stopped` and the reason in
    /// `last_error` and `halt_reason`.
    fn halt(&self, e: &IngestError) -> StepOutcome {
        let msg = format!("record log write failed, the follower stopped (free space or fix the disk, then restart): {e}");
        self.set_state(FollowerState::Stopped, Some(msg.clone()));
        self.health.update(|h| h.halt_reason = Some(msg.clone()));
        StepOutcome::Halted(msg)
    }

    /// The database cannot be written or is corrupt (`what`, [`super::db::storage_problem`]).
    ///
    /// The state is `storage_error`, with the reason in `last_error` and `halt_reason`. The
    /// follower retries, so a disk with free space again goes on.
    fn storage_error(&self, what: &str, e: &IngestError) -> StepOutcome {
        let msg = format!("{what}: {e}");
        tracing::error!("the database cannot be written: {msg}");
        // The follower's own failure: its time is not the authority's (module documentation,
        // *Progress*).
        self.rule().restart = true;
        self.fault(WAIT_OWN);
        self.set_state(FollowerState::StorageError, Some(msg.clone()));
        self.health.update(|h| h.halt_reason = Some(msg.clone()));
        StepOutcome::Retry(msg)
    }

    async fn ensure_cursor(&self) -> Result<Cursor, StepOutcome> {
        if let Some(c) = self.blocking(|i| i.cursor()).await.map_err(|e| self.own_failure(format!("database: {e}")))? {
            *self.cursor_seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(c.hash);
            // Its time before the step's requests, so that the ticks meanwhile judge a known lag.
            self.learn_cursor_time(c.hash).await;
            return Ok(c);
        }
        let info = self.source.server_info().await.map_err(|e| StepOutcome::Retry(format!("getServerInfo: {e}")))?;
        if info.network_id != self.cfg.network {
            // The node's word, so no state only the operator leaves: the node is unavailable and asked
            // again, another node may serve (finding R8C1-M1).
            let msg = format!("node is on `{}`, configured `{}`", info.network_id, self.cfg.network);
            self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
            return Err(StepOutcome::Retry(msg));
        }
        if !info.is_synced {
            return Err(StepOutcome::Retry("node is not synced yet".into()));
        }
        self.health.update(|h| h.node_version = Some(info.server_version.clone()));
        let hash = match &self.cfg.start {
            StartMode::Hash(h) => *h,
            StartMode::PruningPoint => {
                self.source.dag_info().await.map_err(|e| StepOutcome::Retry(format!("getBlockDagInfo: {e}")))?.pruning_point_hash
            }
            StartMode::Sink => self.source.dag_info().await.map_err(|e| StepOutcome::Retry(format!("getBlockDagInfo: {e}")))?.sink,
        };
        // A start at the sink knows its position, so the book of a quiet chain is not taken for a
        // stale one. The other starts learn it from their first batch.
        let daa = match self.cfg.start {
            StartMode::Sink => self.source.block_daa_score(hash).await.ok().flatten().unwrap_or(0),
            _ => 0,
        };
        let c = Cursor { hash, daa };
        // A start anywhere but the pruning point leaves the older history out, so the book is not
        // complete, for good.
        let partial = !matches!(self.cfg.start, StartMode::PruningPoint);
        self.blocking(move |i| {
            i.init_cursor(&c)?;
            if partial {
                i.mark_history_from(c.daa)?;
            }
            Ok(())
        })
        .await
        .map_err(|e: IngestError| self.own_failure(format!("database: {e}")))?;
        if partial {
            self.health.update(|h| {
                h.book_complete = false;
                h.history_from_daa = Some(c.daa);
            });
        }
        tracing::info!(start = %hash, mode = ?self.cfg.start, "initialised cursor");
        *self.cursor_seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(c.hash);
        Ok(c)
    }

    async fn refresh_status(&self) {
        let due = {
            let mut g = self.last_status.lock().unwrap_or_else(|e| e.into_inner());
            let due = g.map(|t| t.elapsed() >= self.cfg.status_refresh).unwrap_or(true);
            if due {
                *g = Some(std::time::Instant::now());
            }
            due
        };
        if !due {
            return;
        }
        match self.source.dag_info().await {
            Ok(d) => self.health.update(|h| h.node_daa = Some(d.virtual_daa_score)),
            Err(e) => tracing::debug!("status refresh failed: {e}"),
        }
    }

    /// The cursor, or the outcome that stops this step.
    async fn cursor_or_outcome(&self) -> Result<Cursor, StepOutcome> {
        match self.ensure_cursor().await {
            Ok(c) => Ok(c),
            Err(StepOutcome::Gap(r)) => {
                self.health.update(|h| {
                    h.state = FollowerState::Gap;
                    h.gap_reason = Some(r.clone());
                });
                Err(StepOutcome::Gap(r))
            }
            Err(o) => {
                if let StepOutcome::Retry(r) = &o {
                    self.set_state(FollowerState::NodeUnavailable, Some(r.clone()));
                }
                Err(o)
            }
        }
    }

    /// One poll of the node and at most one atomic commit.
    ///
    /// With `fetch_parallel` > 1 and the cursor far behind, the batch is the next of the windows
    /// fetched ahead, see [`super::prefetch`].
    pub async fn step(&self) -> StepOutcome {
        // The running time ticks, and the progress rule judges, every second through the step:
        // whatever the authority takes is in it, and a lag that rises above the tolerance while it
        // takes it is seen then (module documentation, *Progress*, finding R6C1-M1).
        self.tick();
        // Whose failure a retry of this step is, kobd says at the failure: the authority's unless so.
        self.fault(WAIT_AUTHORITY);
        // Alone since the last step ended, and still at this one's start: else the time since is not
        // counted alone.
        {
            let alone = self.source.cross_check().alone;
            let mut at = self.alone_at.lock().unwrap_or_else(|e| e.into_inner());
            if alone {
                at.get_or_insert_with(tokio::time::Instant::now);
            } else {
                *at = None;
            }
        }
        let inner = self
            .ticked(true, async {
                match self.check_authority().await {
                    Some(o) => o,
                    None if self.cfg.fetch_parallel > 1 => self.step_prefetch().await,
                    None => self.step_sequential().await,
                }
            })
            .await;
        // Given up on: the authority failed the rule while the follower waited on it.
        let outcome = inner.unwrap_or_else(|| {
            // The step's waits ended with it: each guard counted itself down as the step was
            // dropped, so whose time it is now is the neutral state again (finding R7C1-M2).
            debug_assert!(self.waits.iter().all(|w| w.load(std::sync::atomic::Ordering::Relaxed) == 0));
            self.fault(WAIT_AUTHORITY);
            StepOutcome::Retry("the chain authority does not keep up with real time while it answers: the step was given up".into())
        });
        let outcome = self
            .ticked(false, async {
                let mut outcome = outcome;
                // The progress rule at the end of the step, with the cursor's time learnt first
                // when unknown.
                let cursor = *self.cursor_seen.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = cursor {
                    self.pace(c).await;
                }
                // After a failure, or a period of the progress rule that failed.
                if matches!(outcome, StepOutcome::Retry(_)) || self.rule().failed.is_some() {
                    if let Some(o) = self.hand_over().await {
                        outcome = o;
                    }
                }
                outcome
            })
            .await
            .expect("not given up");
        self.tick();
        let nodes = self.source.node_stats();
        let source = self.source.source_status();
        // The alarms of named nodes (`rpc::judge`), process-wide.
        let mut alarms = crate::rpc::judge::alarms();
        let cross = self.source.cross_check();
        let alone_secs = {
            let mut at = self.alone_at.lock().unwrap_or_else(|e| e.into_inner());
            let now = tokio::time::Instant::now();
            let secs = match (*at, cross.alone) {
                (Some(t), true) => now.saturating_duration_since(t).as_secs(),
                _ => 0,
            };
            // Whole seconds only: the rest carries on to the next step.
            *at = cross.alone.then(|| at.map_or(now, |t| t + Duration::from_secs(secs)));
            secs
        };
        if cross.alone {
            alarms.push(format!("cross-check: {}", cross.reason.as_deref().unwrap_or("none answers: the chain authority runs alone")));
        }
        let pending = {
            let g = self.end_proofs.lock().unwrap_or_else(|e| e.into_inner());
            g.want.saturating_sub(g.got.len())
        };
        let proof = self.proof.as_ref().map(|p| {
            let mut g = p.lock().unwrap_or_else(|e| e.into_inner());
            g.note_lanes(
                self.proofs_answered.load(std::sync::atomic::Ordering::Relaxed),
                self.proof_failures.load(std::sync::atomic::Ordering::Relaxed),
                self.lane_budget.load(std::sync::atomic::Ordering::Relaxed),
                pending,
            );
            g.status()
        });
        self.health.update(|h| {
            h.cross_checked = cross.checked;
            h.cross_check_alone = cross.alone;
            h.cross_check_alone_secs_total += alone_secs;
            h.cross_check_reason = cross.reason;
            h.chain_proofs_off = proof.is_none();
            h.chain_proof = proof.map(|mut p| {
                p.impossible_user_lane_spends_total = super::processor::impossible_other_lane_total();
                p
            });
            if !nodes.is_empty() || source.is_some() {
                // Behind a failover the list is the active node's. It may be empty for a single
                // node.
                h.nodes = nodes;
                h.node_source = source;
            }
            h.node_alarms = alarms;
            h.authority_replaced_total = crate::rpc::resolver::authority_replaced() + crate::rpc::multi::promotions();
        });
        outcome
    }

    /// Checks a chain authority not checked yet. One that says it lacks a call stops the follower
    /// (`stopped`), instead of retrying in `node_unavailable` for ever. One that only closes the
    /// connection on it (maybe a flaky link) is warned about and, like one the check could not
    /// tell about, checked again at the next step.
    async fn check_authority(&self) -> Option<StepOutcome> {
        let key = self.source.authority_key();
        if self.checked_authority.lock().unwrap_or_else(|e| e.into_inner()).as_ref() == Some(&key) {
            return None;
        }
        match self.source.check_capabilities(self.proof.is_some()).await {
            crate::rpc::Capable::Yes => {
                *self.checked_authority.lock().unwrap_or_else(|e| e.into_inner()) = Some(key);
                None
            }
            crate::rpc::Capable::Unknown(why) => {
                tracing::debug!(reason = %why, "the chain authority's calls could not be checked yet");
                None
            }
            crate::rpc::Capable::Closed(why) => {
                tracing::warn!(reason = %why, "the chain authority may lack a call the indexer needs (an older node?); not stopping on it, checked again");
                None
            }
            crate::rpc::Capable::No(why) => {
                let fix = if why.contains("getSeqCommitLaneProof") {
                    "run a node of rusty-kaspa v2.1.0 or later (turning [chain_proof] off instead would follow the node's word: no batch proven, and the cursor's time, which the chain authority is judged by, unverified)"
                } else {
                    "run a node of rusty-kaspa v2.1.0 or later"
                };
                let msg = format!("{LACKS_CALL}: {why}; {fix}, then restart");
                self.set_state(FollowerState::Stopped, Some(msg.clone()));
                self.health.update(|h| h.halt_reason = Some(msg.clone()));
                Some(StepOutcome::Halted(msg))
            }
        }
    }

    /// One window from the cursor, fetched now.
    async fn step_sequential(&self) -> StepOutcome {
        let cursor = match self.cursor_or_outcome().await {
            Ok(c) => c,
            Err(o) => return o,
        };
        let plan = match self.plan(cursor.hash).await {
            Ok(p) => p,
            Err(e) => return self.on_rpc_error(e).await,
        };
        let mut confirmations = plan.min_confirmations;
        let mut refetches = 0;
        let (raw, t0, t_fetch, t_check) = loop {
            let mut req = VspcRequest::new(cursor.hash, self.source.authority_verbosity(), confirmations);
            req.timeout_scale = plan.timeout_scale;
            let t0 = std::time::Instant::now();
            let raw = match self.source.vspc_v2(req).await {
                Ok(r) => r,
                Err(e) => {
                    if matches!(e, RpcError::Timeout(_) | RpcError::TooLarge { .. }) {
                        // Split the batch: the same request would only time out, or be too large,
                        // again.
                        let (window, scale) = {
                            let mut w = self.win();
                            w.on_timeout(plan.span);
                            (w.current(), w.timeout_scale())
                        };
                        tracing::warn!(window_blue = window, timeout_scale = scale, "VSPC batch timed out; asking for a smaller one");
                        self.health.update(|h| {
                            h.vspc_timeouts_total += 1;
                            h.batch_window_blue = Some(window);
                        });
                    }
                    return self.on_rpc_error(e).await;
                }
            };
            let t_fetch = t0.elapsed();
            let t_check0 = std::time::Instant::now();
            let proved = match self.prove(cursor.hash, raw, Origin::PRIMARY).await {
                // The batch's last chain block left the chain: the chain blocks well below it are
                // proven again as a batch of their own, with no fetch. One cut per fetch.
                (mut raw, Err(o)) if is_tip_reorg(&o) => match self.below_the_lost_end(&raw) {
                    Some(k) => {
                        tracing::debug!(
                            chain_blocks = raw.added_chain_block_hashes.len(),
                            kept = k,
                            "a tip reorg at the batch's end: the chain blocks below it are proven again"
                        );
                        raw.added_chain_block_hashes.truncate(k);
                        raw.chain_block_accepted_transactions.truncate(k);
                        self.prove(cursor.hash, raw, Origin::PRIMARY).await
                    }
                    None => (raw, Err(o)),
                },
                other => other,
            };
            match proved {
                (r, Ok(())) => break (r, t0, t_fetch, t_check0.elapsed()),
                // A tip reorg the cut did not settle: no chain block lay deep enough below the end,
                // or the chain changed below the cut too. The chain from the cursor is read again
                // at once, ending below the tip, and the new batch is proven in full.
                (_, Err(o)) if is_tip_reorg(&o) && refetches < TIP_REORG_REFETCHES => {
                    refetches += 1;
                    confirmations = Some(confirmations.unwrap_or(0).max(TIP_REORG_CONFIRMATIONS));
                }
                (_, Err(StepOutcome::Retry(m))) if m.starts_with(TIP_REORG) => return self.tip_reorg_wait(m),
                (_, Err(o)) => {
                    // The cross-checking node gave no copy of the window's KOB transactions: ask
                    // for a smaller window, as for a timeout of the authority. A fast authority
                    // grows the window, and the copy must not grow with it.
                    if self.fault.load(std::sync::atomic::Ordering::Relaxed) == WAIT_OTHER {
                        let window = {
                            let mut w = self.win();
                            w.on_timeout(plan.span);
                            w.current()
                        };
                        self.health.update(|h| h.batch_window_blue = Some(window));
                    }
                    return o;
                }
            }
        };
        let batch =
            match self.waiting_on(WAIT_OWN, tokio::task::spawn_blocking(move || raw.into_batch())).await.expect("parse task panicked")
            {
                Ok(b) => b,
                Err(e) => {
                    let msg = format!("bad VSPC response: {e}");
                    self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                    return StepOutcome::Retry(msg);
                }
            };
        let t_parse = t0.elapsed().saturating_sub(t_fetch + t_check);
        // Empty after a tip reorg: the extra confirmations, not the window, held the blocks back.
        if plan.by_window() && batch.added.is_empty() && refetches == 0 {
            self.record_fetch(&batch, t_fetch);
            // The next chain block lies beyond the window, or the stripped head held all of them.
            // Widen it.
            let window = {
                let mut w = self.win();
                w.on_empty();
                w.current()
            };
            self.health.update(|h| {
                h.state = FollowerState::CatchingUp;
                h.batch_window_blue = Some(window);
                h.last_poll_unix_ms = now_ms();
            });
            // An answer; whether it is progress is the progress rule's.
            self.chain_answered();
            return StepOutcome::Widened { window };
        }
        let committed = Committed {
            start: cursor.hash,
            by_window: plan.by_window(),
            t_fetch,
            t_parse,
            t_check,
            end_blue: None,
            prefetched: false,
        };
        self.commit(batch, committed).await
    }

    /// The next window fetched ahead, or a sequential step where parallel fetch does not apply.
    async fn step_prefetch(&self) -> StepOutcome {
        let cursor = match self.cursor_or_outcome().await {
            Ok(c) => c,
            Err(o) => return o,
        };
        let mut pf = self.prefetch.lock().await;
        if pf.active() && pf.head_start() != Some(cursor.hash) {
            // The cursor moved without the windows, as in a rewind, so they no longer continue it.
            pf.discard();
        }
        if !pf.active() {
            let cursor_blue = match self.cursor_blue(cursor.hash).await {
                Ok(Some(b)) => b,
                Ok(None) => return self.step_sequential().await,
                Err(e) => return self.on_rpc_error(e).await,
            };
            let sink_blue = match self.source.sink_blue_score().await {
                Ok(b) => b,
                Err(e) => return self.on_rpc_error(e).await,
            };
            let lag = sink_blue.saturating_sub(cursor_blue);
            self.health.update(|h| h.lag_blue = Some(lag));
            if lag.saturating_sub(self.cfg.min_confirmations.unwrap_or(0)) <= self.cfg.prefetch_min_lag_blue {
                return self.step_sequential().await;
            }
            match self.source.chain_hashes(cursor.hash).await {
                // Less than a first window to the sink: one request from the cursor does better,
                // see `Prefetch::worth_planning`.
                Ok(c) if c.removed_chain_block_hashes.is_empty() && pf.worth_planning(&c.added_chain_block_hashes) => {
                    pf.start(cursor.hash, c.added_chain_block_hashes);
                }
                Err(e) => {
                    self.chain_failed("the chain hashes", &e);
                    return self.step_sequential().await;
                }
                // A reorg at the cursor, or nothing after it: the single step handles each.
                _ => return self.step_sequential().await,
            }
        }
        let t0 = std::time::Instant::now();
        let head = pf.next(&self.source).await;
        let stats = pf.stats;
        drop(pf);
        self.health.update(|h| {
            h.prefetch_windows = stats.windows as u64;
            h.prefetch_in_flight = stats.in_flight as u64;
            h.prefetch_bytes = stats.bytes;
            h.prefetch_bytes_peak = stats.peak_bytes;
            h.prefetch_window_blocks = stats.window_blocks as u64;
            h.prefetch_discards_total = stats.discards;
            h.prefetch_oversize_total = stats.oversize;
        });
        match head {
            Head::Ready { start, raw, sink_blue, end_blue, elapsed, origin } => {
                // A window from another node: what no hash covers is taken from the primary where
                // it can matter, while the proofs run.
                let t_check0 = std::time::Instant::now();
                let (raw, proved, confirmed) = self.check_batch(start, raw, origin, !origin.trusted).await;
                let t_check = t_check0.elapsed();
                if let Err(o) = proved {
                    self.prefetch.lock().await.discard();
                    if is_tip_reorg(&o) {
                        // The plan no longer matches the chain: one step from the cursor.
                        return self.step_sequential().await;
                    }
                    return o;
                }
                if let Err(why) = confirmed {
                    let mut pf = self.prefetch.lock().await;
                    if self.fault.load(std::sync::atomic::Ordering::Relaxed) == WAIT_OTHER {
                        pf.shrink();
                    }
                    // The step goes on with the authority: a failure from here is its own.
                    self.fault(WAIT_AUTHORITY);
                    pf.discard();
                    drop(pf);
                    tracing::warn!(reason = %why, "window from another node not applied; one step from the cursor");
                    return self.step_sequential().await;
                }
                let waited = t0.elapsed();
                let batch = match self
                    .waiting_on(WAIT_OWN, tokio::task::spawn_blocking(move || raw.into_batch()))
                    .await
                    .expect("parse task panicked")
                {
                    Ok(b) => b,
                    Err(e) => {
                        self.prefetch.lock().await.discard();
                        let msg = format!("bad VSPC response: {e}");
                        self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                        return StepOutcome::Retry(msg);
                    }
                };
                let t_parse = t0.elapsed().saturating_sub(waited);
                // Within `prefetch_min_lag_blue` of the sink after this window: plan nothing more,
                // apply what is fetched or in flight, then take single steps, see
                // `Prefetch::finish`.
                let near_sink = end_blue.is_some_and(|eb| {
                    sink_blue.saturating_sub(eb).saturating_sub(self.cfg.min_confirmations.unwrap_or(0))
                        <= self.cfg.prefetch_min_lag_blue
                });
                if let Some(eb) = end_blue {
                    self.health.update(|h| h.lag_blue = Some(sink_blue.saturating_sub(eb)));
                }
                let committed = Committed { start, by_window: true, t_fetch: elapsed, t_parse, t_check, end_blue, prefetched: true };
                let out = self.commit(batch, committed).await;
                // A batch in the store: the plan's end is kept with it, not given up.
                let _keep = matches!(out, StepOutcome::Applied { .. }).then(|| Counted::up(&self.no_abort));
                if !matches!(out, StepOutcome::Applied { .. }) {
                    self.prefetch.lock().await.discard();
                } else if near_sink {
                    self.prefetch.lock().await.finish();
                }
                out
            }
            Head::TimedOut { blocks, timeout_scale } => {
                tracing::warn!(blocks, timeout_scale, "prefetched VSPC window timed out; split it");
                self.health.update(|h| h.vspc_timeouts_total += 1);
                let msg = format!("VSPC window timed out (next: {blocks} chain blocks, timeout x{timeout_scale})");
                // The primary's window or its acceptance data for another node's: a secondary that times out is skipped
                // for the next node (`rpc::multi`).
                self.count_chain_failure(msg.clone());
                self.set_state(FollowerState::CatchingUp, None);
                StepOutcome::Retry(msg)
            }
            Head::Discarded(why) => {
                tracing::info!(reason = %why, "prefetched windows dropped; one step from the cursor");
                self.step_sequential().await
            }
        }
    }

    /// The chain proofs of a batch `raw` from `start` (`rpc::proof`), before it is parsed and
    /// applied. A batch that fails is not applied: the node behind `origin` is reported
    /// (`ChainSource::chain_refused`) and the step is retried. A proof the node could not serve
    /// is retried without blame. The batch comes back either way, cut to the piece that was proven.
    async fn prove(&self, start: Hash32, raw: RawVspcResponse, origin: Origin) -> (RawVspcResponse, Result<(), StepOutcome>) {
        let (raw, proved, confirmed) = self.check_batch(start, raw, origin, false).await;
        if let Err(o) = proved {
            return (raw, Err(o));
        }
        // The authority's copies of KOB transactions against the cross-checking node's (finding C-H1).
        let confirmed = confirmed.map_err(|why| {
            let msg = format!("not applied: {why}");
            tracing::warn!(reason = %why, "the chain authority's batch was not applied");
            self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
            StepOutcome::Retry(msg)
        });
        (raw, confirmed)
    }

    /// The chain blocks of `raw` that are at least [`TIP_REORG_CONFIRMATIONS`] blue score below its last one, when the
    /// node answered the lane proof at that last block that it left the selected parent chain. `None`: the tip reorg
    /// was elsewhere, or no chain block lies that deep.
    ///
    /// Only the chain is asked again for them, at the new end: the bodies, the anchor's lanes and the merged blocks
    /// are those already fetched. The cut batch is proven as any batch ending there is.
    fn below_the_lost_end(&self, raw: &RawVspcResponse) -> Option<usize> {
        let lost = self.lost_end.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        if raw.added_chain_block_hashes.last() != Some(&lost) {
            return None;
        }
        let blocks = &raw.chain_block_accepted_transactions;
        let bound = blocks.last()?.chain_block_header.blue_score.checked_sub(TIP_REORG_CONFIRMATIONS)?;
        blocks.iter().rposition(|b| b.chain_block_header.blue_score <= bound).map(|i| i + 1)
    }

    /// The comparison of a batch from `origin` with another node: a window from another node with
    /// the primary (`confirm`, [`Follower::confirm_with_primary`]), the chain authority's own with
    /// the cross-checking node ([`Follower::confirm_with_cross`]).
    async fn confirm(&self, start: Hash32, raw: &RawVspcResponse, origin: Origin, confirm: bool) -> Result<(), String> {
        if confirm {
            self.confirm_with_primary(start, raw, origin).await
        } else if origin.trusted {
            self.confirm_with_cross(start, raw).await
        } else {
            Ok(())
        }
    }

    /// The chain proofs of a batch `raw` from `start` ([`Follower::prove`]) and, with `confirm`,
    /// its comparison with the primary ([`Follower::confirm_with_primary`]), run at once.
    ///
    /// Both only read `raw` and ask the primary, so a window from another node waits for the
    /// longer of the two, not for their sum: each is a few round trips, about 0.3 s each to a
    /// remote node. A batch whose local checks (headers, proof of work, ids) fail is not compared.
    /// The first result is that of the proofs, the second that of the comparison (`Ok` when not
    /// asked for).
    async fn check_batch(
        &self,
        start: Hash32,
        raw: RawVspcResponse,
        origin: Origin,
        confirm: bool,
    ) -> (RawVspcResponse, Result<(), StepOutcome>, Result<(), String>) {
        let Some(proof) = self.proof.clone() else {
            let confirmed = self.confirm(start, &raw, origin, confirm).await;
            return (raw, Ok(()), confirmed);
        };
        let mut raw = raw;
        // The user lanes to prove: those on which the window spends an order output whose template does not pin the native
        // lane (`super::trust::TrustContext::user_lanes`). Every other user lane is neither folded nor proven.
        let keys = super::trust::WindowKeys::of(&raw.chain_block_accepted_transactions);
        let user_lanes =
            match self.blocking(move |i| super::trust::TrustContext::load(i.conn(), i.processor().tokens.clone(), &keys)).await {
                Ok(ctx) => ctx.user_lanes(&raw.chain_block_accepted_transactions),
                Err(e) => {
                    let verdict = self.proof_verdict(&proof, origin, Err(ProofError::Unavailable(format!("database: {e}")))).await;
                    self.fault(WAIT_OWN);
                    return (raw, verdict, Ok(()));
                }
            };
        #[cfg(test)]
        let user_lanes = if self.prove_every_lane.load(std::sync::atomic::Ordering::Relaxed) {
            raw.chain_block_accepted_transactions
                .iter()
                .flat_map(|b| &b.accepted_transactions)
                .filter(|t| super::record::user_lane(t).is_some())
                .filter_map(|t| t.subnetwork_id.as_ref().and_then(|s| <[u8; 20]>::try_from(s.0.as_slice()).ok()))
                .collect()
        } else {
            user_lanes
        };
        // More lanes than one step proves in time: the window is proven and applied in pieces, cut once on the raw
        // subnetwork ids before the check, resuming the piece whose end proofs are kept (finding R9C1-H1). kobd's own
        // bound: no refusal, no blame (finding R8C1-H1).
        if let Some(k) = self.piece_of(&raw, &user_lanes) {
            tracing::info!(
                chain_blocks = raw.added_chain_block_hashes.len(),
                first = k,
                "a window needs more lane proofs than one step makes in time: it is proven and applied in pieces"
            );
            raw.added_chain_block_hashes.truncate(k);
            raw.chain_block_accepted_transactions.truncate(k);
        }
        let p = proof.clone();
        // kobd's own CPU, not the authority's time.
        let (r, plan) = self
            .waiting_on(
                WAIT_OWN,
                tokio::task::spawn_blocking(move || {
                    let r = p.lock().unwrap_or_else(|e| e.into_inner()).check_local_for(start, &raw, &user_lanes);
                    (raw, r)
                }),
            )
            .await
            .expect("proof task panicked");
        let raw = r;
        let plan = match plan {
            Ok(p) => p,
            Err(e) => {
                let verdict = self.proof_verdict(&proof, origin, Err(e)).await;
                return (raw, verdict, Ok(()));
            }
        };
        // The lane proofs and merged blocks are asked of the authority while the cross-checking node
        // may be asked for its copies: that time is the authority's, not the other node's.
        let proved = self.waiting_on(WAIT_AUTHORITY, async {
            match plan {
                None => Ok(()),
                Some(plan) => self.prove_scripts(&proof, &raw, self.prove_lanes(&proof, plan)).await,
            }
        });
        let confirmed = self.confirm(start, &raw, origin, confirm);
        let (proved, confirmed) = tokio::join!(proved, confirmed);
        // The proofs were asked of the authority: a failure of theirs is its own, whatever the
        // cross copies awaited at the same time set.
        if proved.is_err() && self.fault.load(std::sync::atomic::Ordering::Relaxed) == WAIT_OTHER {
            self.fault(WAIT_AUTHORITY);
        }
        let verdict = self.proof_verdict(&proof, origin, proved).await;
        (raw, verdict, confirmed)
    }

    /// What a chain proof's result `r` makes of the step: nothing (`Ok`), or a retry after a proof
    /// the node could not serve, or after a refusal that reports the node behind `origin`.
    async fn proof_verdict(&self, proof: &Mutex<ChainProof>, origin: Origin, r: Result<(), ProofError>) -> Result<(), StepOutcome> {
        match r {
            Ok(()) => Ok(()),
            Err(ProofError::Unavailable(why)) => {
                let msg = format!("chain proof unavailable: {why}");
                tracing::warn!(reason = %why, "a chain proof could not be fetched: the batch waits");
                self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                Err(StepOutcome::Retry(msg))
            }
            Err(ProofError::Reorged(why)) => {
                tracing::debug!(reason = %why, "a block of the batch left the selected parent chain (a tip reorg): fetched again");
                Err(StepOutcome::Retry(format!("{TIP_REORG}: {why}")))
            }
            Err(ProofError::TooDeep(why)) => {
                if let Some(o) =
                    self.wait_unless_synced(&format!("{PROOF_TOO_DEEP} ({why}); nothing is halted until it is synced")).await
                {
                    return Err(o);
                }
                // Nothing a node says decides a state only the operator leaves (finding R8C1-M1). "Too deep"
                // can be true only of a cursor older than the network's pruning depth by its verified
                // header time. Of a younger one, or one whose time is not verified, it is the node's
                // failure: blamed, and the batch asked again (another node, or the same later).
                let horizon = pruning_horizon_ms(&self.cfg.network);
                let age = self.cursor_age_ms();
                if age.is_none_or(|a| a <= horizon) {
                    let msg = format!(
                        "chain proof refused: the node says the cursor is too deep ({why}), but the cursor block is {} old by its verified time, within the network's pruning depth of {} h",
                        age.map_or("of an unknown age".to_string(), |a| format!("{} s", a / 1_000)),
                        horizon / 3_600_000
                    );
                    tracing::warn!("{msg}");
                    self.source.chain_refused(Origin::PRIMARY, &msg);
                    self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                    return Err(StepOutcome::Retry(msg));
                }
                let msg = format!(
                    "{PROOF_TOO_DEEP}: {why}. The cursor is before the node's pruning point, and chain proofs apply no batch unproven: \
                     use a node that still proves it, or rebase the store (kobd db rebase). Turning [chain_proof] off instead would \
                     follow the node's word: no batch proven, and the cursor's time, which the chain authority is judged by, unverified"
                );
                tracing::error!("{msg}");
                // Shown as a gap, but asked again with the backoff: once a node serves the proof,
                // the batch applies and the gap is left by itself.
                self.health.update(|h| {
                    h.state = FollowerState::Gap;
                    h.gap_reason = Some(msg.clone());
                    h.last_error = Some(msg.clone());
                });
                Err(StepOutcome::Retry(msg))
            }
            // The batch's fault, or that of the node that served a proof for it.
            Err(ProofError::Refused(why)) => self.refuse_batch(proof, origin, why),
            Err(ProofError::BadProof(from, why)) => self.refuse_batch(proof, from, why),
        }
    }

    /// A batch refused for `why`: the node behind `blamed` is reported.
    fn refuse_batch(&self, proof: &Mutex<ChainProof>, blamed: Origin, why: String) -> Result<(), StepOutcome> {
        proof.lock().unwrap_or_else(|e| e.into_inner()).refused(&why);
        tracing::error!(node = blamed.node, reason = %why, "a batch failed its chain proof: refused, nothing applied, the node is backed off from");
        self.source.chain_refused(blamed, &why);
        let msg = format!("chain proof refused: {why}");
        self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
        Err(StepOutcome::Retry(msg))
    }

    /// Stores the floor's targets of the chain proofs, at most once a minute.
    async fn save_floor(&self) {
        let Some(s) = self.proof.as_ref().and_then(|p| p.lock().unwrap_or_else(|e| e.into_inner()).floor_due()) else { return };
        let r = self.blocking(move |i| super::db::meta_set(i.conn(), crate::rpc::proof::FLOOR_META_KEY, &s)).await;
        if let Err(e) = r {
            tracing::warn!(error = %e, "chain proofs: the difficulty floor could not be stored");
        }
    }

    /// A step that gave up on a batch after tip reorgs ([`TIP_REORG`]). The node answered, so the
    /// state is not `node_unavailable`. `following` and `catching_up` stay.
    ///
    /// After [`TIP_REORG_STALL_STEPS`] such steps in a row over [`TIP_REORG_STALL`] it is a failure
    /// of the chain authority instead: `node_unavailable`, and the source is told
    /// ([`ChainSource::authority_failing`]: an alarm or another node, a failover).
    fn tip_reorg_wait(&self, msg: String) -> StepOutcome {
        let stall = {
            let mut t = self.tip_reorgs.lock().unwrap_or_else(|e| e.into_inner());
            t.steps += 1;
            let since = *t.since.get_or_insert_with(std::time::Instant::now);
            let long = since.elapsed();
            (t.steps >= TIP_REORG_STALL_STEPS && long >= TIP_REORG_STALL).then(|| {
                let n = std::mem::take(&mut t.steps);
                t.since = None;
                t.stalled = true;
                (n, long)
            })
        };
        if let Some((n, long)) = stall {
            let why = format!(
                "the chain authority claimed a tip reorg in {n} steps in a row over {} s, the cursor does not move ({msg})",
                long.as_secs()
            );
            tracing::warn!(reason = %why, "tip reorgs without end: treated as a failure of the chain authority");
            {
                let mut g = self.chain_failures.lock().unwrap_or_else(|e| e.into_inner());
                g.0 = g.0.max(self.cfg.authority_failures.max(1));
                g.1 = why.clone();
            }
            self.set_state(FollowerState::NodeUnavailable, Some(why.clone()));
            return StepOutcome::Retry(why);
        }
        self.health.update(|h| {
            if matches!(h.state, FollowerState::NodeUnavailable | FollowerState::Starting) {
                h.state = FollowerState::CatchingUp;
            }
            h.last_poll_unix_ms = now_ms();
            h.last_error = Some(msg.clone());
        });
        StepOutcome::Retry(msg)
    }

    /// Sizes the next new piece from the measured time of `calls` lane-proof calls, [`PROOF_FETCHES`] in flight, that
    /// took `took`: the lanes whose two calls each (at the anchor and at the end) fit [`PIECE_PROOF_SHARE`], within
    /// [`LANE_BUDGET_MIN`] and `MAX_BATCH_LANES` (finding R9C1-H1). Never a figure in the source.
    fn measure_lane_calls(&self, calls: usize, took: Duration) {
        if calls < PROOF_FETCHES {
            return;
        }
        let per_call_ms = (took.as_millis() as u64).saturating_mul(PROOF_FETCHES as u64) / calls as u64;
        let fit = (PIECE_PROOF_SHARE.as_millis() as u64).saturating_mul(PROOF_FETCHES as u64) / per_call_ms.max(1).saturating_mul(2);
        let budget = (fit as usize).clamp(LANE_BUDGET_MIN, crate::rpc::proof::MAX_BATCH_LANES);
        self.lane_budget.store(budget, std::sync::atomic::Ordering::Relaxed);
    }

    /// The piece of `raw` a step proves and applies (finding R9C1-H1): the one whose end proofs are kept, when that
    /// end is in the window (work is never thrown away), else its longest prefix within [`Follower::lane_budget`] lanes
    /// counted on the raw subnetwork ids, at least one chain block. `None`: the whole window.
    fn piece_of(&self, raw: &RawVspcResponse, user_lanes: &std::collections::HashSet<[u8; 20]>) -> Option<usize> {
        let kept = self.end_proofs.lock().unwrap_or_else(|e| e.into_inner()).end;
        if let Some(i) = kept.and_then(|e| raw.added_chain_block_hashes.iter().position(|h| *h == e)) {
            return (i + 1 < raw.added_chain_block_hashes.len()).then_some(i + 1);
        }
        let budget = self.lane_budget.load(std::sync::atomic::Ordering::Relaxed);
        let coinbase = kaspa_consensus_core::subnets::SUBNETWORK_ID_COINBASE.as_bytes();
        let mut seen: std::collections::HashSet<&[u8]> =
            std::collections::HashSet::from([kaspa_consensus_core::subnets::SUBNETWORK_ID_NATIVE.as_bytes().as_slice()]);
        for (k, b) in raw.chain_block_accepted_transactions.iter().enumerate() {
            for t in &b.accepted_transactions {
                // the lanes proven: the native lane and the user lanes KOB reads (R9-K)
                if let Some(s) = t.subnetwork_id.as_ref().filter(|s| s.0.as_slice() != coinbase.as_slice()) {
                    let proven = <[u8; 20]>::try_from(s.0.as_slice()).is_ok_and(|b| b == [0u8; 20] || user_lanes.contains(&b));
                    if proven {
                        seen.insert(s.0.as_slice());
                    }
                }
            }
            if seen.len() > budget {
                let k = k.max(1);
                return (k < raw.added_chain_block_hashes.len()).then_some(k);
            }
        }
        None
    }

    /// The node part of the acceptance proof: the anchor's header when it moved, the lanes new at
    /// the anchor, and the lane proofs at the batch's last chain block.
    async fn prove_lanes(&self, proof: &Mutex<ChainProof>, plan: crate::rpc::proof::Plan) -> Result<(), ProofError> {
        let lock = || proof.lock().unwrap_or_else(|e| e.into_inner());
        *self.lost_end.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let unavailable = |what: &str, e: RpcError| {
            if e.left_selected_chain() {
                ProofError::Reorged(format!("{what}: {e}"))
            } else if e.kind() == NodeErrorKind::BlockTooDeep {
                ProofError::TooDeep(format!("{what}: {e}"))
            } else {
                ProofError::Unavailable(format!("{what}: {e}"))
            }
        };
        if lock().needs_anchor(&plan) {
            let (block, from) = self
                .source
                .block(plan.parent, false)
                .await
                .map_err(|e| unavailable("the header of the batch's parent", e))?
                .ok_or_else(|| ProofError::Refused(format!("the node does not know {}, the parent of its own batch", plan.parent)))?;
            lock().set_anchor(&plan, &block.header, from)?;
        }
        let anchor = lock().anchor().map(|a| a.hash).unwrap_or(plan.parent);
        let unknown = lock().unknown_lanes(&plan);
        let mut asked = std::pin::pin!(asked_in_order(unknown.iter().copied(), PROOF_FETCHES, |lane| {
            self.source.lane_proof(anchor, Hash32(lane.as_bytes()))
        }));
        for lane in unknown.iter().copied() {
            let (p, from) = asked.next().await.expect("one answer per lane").map_err(|e| {
                self.proof_failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                unavailable("a lane proof at the cursor", e)
            })?;
            lock().learn_lane(lane, &p, from)?;
            self.proofs_answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let expected = lock().expected(&plan)?;
        // At most `PROOF_FETCHES` at a time: a batch may need thousands of lanes (finding R8C1-H1). The answers are kept across
        // steps by the piece's end (a proof at a chain block is a fact of that block), so a step given up or failed in
        // the middle loses none of them and the next one asks only what is missing (finding R9C1-H1).
        let (end, lanes): (Hash32, Vec<_>) = (plan.end, expected.iter().map(|(lane, _)| *lane).collect());
        let missing: Vec<kaspa_hashes::Hash> = {
            let mut g = self.end_proofs.lock().unwrap_or_else(|e| e.into_inner());
            if g.end != Some(end) {
                *g = EndProofs { end: Some(end), want: lanes.len(), got: Default::default() };
            }
            lanes.iter().copied().filter(|l| !g.got.contains_key(l)).collect()
        };
        let t0 = tokio::time::Instant::now();
        let mut asked = std::pin::pin!(asked_in_order(missing.iter().copied(), PROOF_FETCHES, |lane| {
            self.source.lane_proof(end, Hash32(lane.as_bytes()))
        }));
        for lane in missing.iter().copied() {
            let answer = asked.next().await.expect("one answer per lane").map_err(|e| {
                self.proof_failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if e.left_selected_chain() {
                    *self.lost_end.lock().unwrap_or_else(|e| e.into_inner()) = Some(end);
                }
                unavailable("a lane proof at the batch's end", e)
            })?;
            self.end_proofs.lock().unwrap_or_else(|e| e.into_inner()).got.insert(lane, answer);
            self.proofs_answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.measure_lane_calls(missing.len(), t0.elapsed());
        let proofs: Vec<_> = {
            let g = self.end_proofs.lock().unwrap_or_else(|e| e.into_inner());
            let Some(p) = lanes.iter().map(|l| g.got.get(l).cloned()).collect::<Option<Vec<_>>>() else {
                return Err(ProofError::Unavailable("a kept lane proof of the piece's end is gone".into()));
            };
            p
        };
        let r = lock().finish(plan, &expected, &proofs);
        // Used up either way: proven, or refused (and its servers blamed).
        *self.end_proofs.lock().unwrap_or_else(|e| e.into_inner()) = EndProofs::default();
        r
    }

    /// The signature scripts of the batch's transactions that can matter to KOB
    /// (`super::trust`): each merged block holding one is fetched once and checked
    /// (`ChainProof::check_merged_block`).
    ///
    /// The blocks are asked for [`PROOF_FETCHES`] at a time while `lanes`, the acceptance proof
    /// of the batch, runs, and checked in order once it has passed. One after another, after the
    /// lanes, a busy batch (a block a second holding a KOB transaction on the TN10 soak) waited a
    /// round trip per block and held the follower to about chain speed. A failure of the lanes is
    /// reported before one of the blocks, as when they ran first.
    async fn prove_scripts(
        &self,
        proof: &Mutex<ChainProof>,
        raw: &RawVspcResponse,
        lanes: impl std::future::Future<Output = Result<(), ProofError>>,
    ) -> Result<(), ProofError> {
        let (lanes, fetched) = tokio::join!(lanes, self.merged_blocks(raw));
        if let Err(e) = lanes {
            // A tip reorg at the end, most often: the next proof of these chain blocks needs the same merged blocks.
            if let Ok(f) = fetched {
                self.keep_merged(f.into_iter().map(|(m, _, _, b)| (m, b)));
            }
            return Err(e);
        }
        for (m, chain_blocks, txs, (block, from)) in fetched? {
            proof.lock().unwrap_or_else(|e| e.into_inner()).check_merged_block(m, &block, &txs, from)?;
            // In the merge set of the chain block that accepted it.
            for b in chain_blocks {
                let chain = crate::rpc::proof::consensus_header(&raw.chain_block_accepted_transactions[b].chain_block_header)
                    .ok_or_else(|| ProofError::Refused(format!("the header of chain block #{b} is incomplete")))?;
                // The walk is kept across attempts: one longer than an attempt goes on where it stopped.
                let key = (Hash32(chain.hash.as_bytes()), m);
                let mut walk = self.merge_walks.lock().unwrap_or_else(|e| e.into_inner()).remove(&key).unwrap_or_default();
                let r = crate::rpc::proof::check_merged_into_from(&chain, &block.header, &*self.source, &mut walk).await;
                if matches!(r, Err(ProofError::Unavailable(_))) {
                    let mut g = self.merge_walks.lock().unwrap_or_else(|e| e.into_inner());
                    if g.len() >= 64 {
                        g.clear();
                    }
                    g.insert(key, walk);
                }
                r?;
            }
        }
        Ok(())
    }

    /// The merged blocks of the batch's transactions that can matter to KOB, with those
    /// transactions, in the order of their hashes. It stops at the first failure.
    async fn merged_blocks<'a>(&self, raw: &'a RawVspcResponse) -> Result<Vec<MergedBlock<'a>>, ProofError> {
        let keys = super::trust::WindowKeys::of(&raw.chain_block_accepted_transactions);
        let ctx = self
            .blocking(move |i| super::trust::TrustContext::load(i.conn(), i.processor().tokens.clone(), &keys))
            .await
            .map_err(|e| {
                self.fault(WAIT_OWN);
                ProofError::Unavailable(format!("database: {e}"))
            })?;
        let blocks = &raw.chain_block_accepted_transactions;
        let mut by_block: std::collections::BTreeMap<Hash32, (Vec<usize>, Vec<&crate::rpc::types::Tx>)> = Default::default();
        for (b, txs) in ctx.matters(blocks).into_iter().enumerate() {
            for k in txs {
                let t = &blocks[b].accepted_transactions[k];
                let Some(m) = t.verbose_data.block_hash else {
                    return Err(ProofError::Refused(format!(
                        "transaction {} has no merged block hash",
                        t.verbose_data.transaction_id
                    )));
                };
                let e = by_block.entry(m).or_default();
                if !e.0.contains(&b) {
                    e.0.push(b);
                }
                e.1.push(t);
            }
        }
        // Those kept from a proof of these chain blocks that did not finish are checked again, not fetched again.
        let mut kept = std::collections::HashMap::new();
        {
            let mut g = self.merged_kept.lock().unwrap_or_else(|e| e.into_inner());
            for (m, (block, spare)) in std::mem::take(&mut *g) {
                if by_block.contains_key(&m) {
                    kept.insert(m, block);
                } else if !spare {
                    g.insert(m, (block, true));
                }
            }
        }
        let missing: Vec<Hash32> = by_block.keys().filter(|m| !kept.contains_key(*m)).copied().collect();
        let mut asked = std::pin::pin!(asked_in_order(missing, PROOF_FETCHES, |m| self.source.block(m, true)));
        let mut out = Vec::with_capacity(by_block.len());
        for (m, (chain_blocks, txs)) in by_block {
            let block = match kept.remove(&m) {
                Some(b) => b,
                None => {
                    let answer = asked.next().await.expect("one answer per merged block");
                    let block = answer.map_err(|e| ProofError::Unavailable(format!("merged block {m}: {e}"))).and_then(|b| {
                        b.ok_or_else(|| {
                            ProofError::Refused(format!("the node does not know {m}, the merged block of its own transaction"))
                        })
                    });
                    match block {
                        Ok(b) => b,
                        Err(e) => {
                            // A merged block the node did not serve now: those it did are kept for the next attempt.
                            self.keep_merged(out.into_iter().map(|(m, _, _, b)| (m, b)).chain(kept));
                            return Err(e);
                        }
                    }
                }
            };
            out.push((m, chain_blocks, txs, block));
        }
        Ok(out)
    }

    /// Keeps merged blocks fetched for a proof that did not finish ([`Follower::merged_blocks`]).
    fn keep_merged(&self, blocks: impl IntoIterator<Item = (Hash32, KeptBlock)>) {
        self.merged_kept.lock().unwrap_or_else(|e| e.into_inner()).extend(blocks.into_iter().map(|(m, b)| (m, (b, false))));
    }

    /// Checks a window `raw` from another node against the primary, as far as it can matter to KOB.
    ///
    /// The window is already checked against the hashes and acceptance data of the primary
    /// (`rpc::verify`). Its chain blocks that hold a transaction that can matter to KOB
    /// (`super::trust`) are fetched from the primary and must agree with it in everything the
    /// indexer reads, signature scripts and spent outputs included. A difference drops the node
    /// (`ChainSource::report_lie`). Any failure leaves the window unapplied, and the `Err` says
    /// why.
    async fn confirm_with_primary(&self, start: Hash32, raw: &RawVspcResponse, origin: Origin) -> Result<(), String> {
        let keys = super::trust::WindowKeys::of(&raw.chain_block_accepted_transactions);
        let ctx = self
            .blocking(move |i| super::trust::TrustContext::load(i.conn(), i.processor().tokens.clone(), &keys))
            .await
            .map_err(|e| {
                self.fault(WAIT_OWN);
                format!("database: {e}")
            })?;
        let flags = ctx.flag(&raw.chain_block_accepted_transactions);
        let runs = flag_runs(&flags, start, &raw.added_chain_block_hashes);
        let flagged = flags.iter().filter(|f| **f).count() as u64;
        self.health.update(|h| {
            h.untrusted_windows_total += 1;
            h.untrusted_blocks_total += flags.len() as u64;
            h.confirmed_blocks_total += flagged;
        });
        if runs.is_empty() {
            return Ok(());
        }
        // The primary's sink once, and the blue score of the end of each run from its checked
        // header.
        let sink_blue = self.source.sink_blue_score().await.map_err(|e| {
            self.chain_failed("the primary's sink", &e);
            self.fault(WAIT_AUTHORITY);
            format!("the primary's sink: {e}")
        })?;
        let hashes = &raw.added_chain_block_hashes;
        let blocks = &raw.chain_block_accepted_transactions;
        let runs: Vec<crate::rpc::BodyRun> = runs
            .iter()
            .map(|&(prev, first, len)| {
                let last = first + len - 1;
                let req = WindowRequest {
                    min_confirmations: self.cfg.min_confirmations,
                    end_blue: Some(blocks[last].chain_block_header.blue_score),
                    sink_blue: Some(sink_blue),
                    ..WindowRequest::new(prev, hashes[last])
                };
                crate::rpc::BodyRun { req, first, len }
            })
            .collect();
        let answers = futures_util::future::join_all(runs.iter().map(|r| self.source.fetch_window_primary(r.req))).await;
        for (run, answer) in runs.iter().zip(answers) {
            let f = answer.map_err(|e| {
                self.chain_failed("its copy of a window", &e);
                format!("the primary's copy of {} chain blocks: {e}", run.len)
            })?;
            match crate::rpc::run_difference(raw, &f.raw, run).map_err(|e| format!("the primary: {e}"))? {
                None => {}
                Some(d) => {
                    // A third node may decide first.
                    self.source.window_contradicted(origin, start, raw, &runs, &d).await;
                    self.health.update(|h| h.lies_total += 1);
                    return Err(format!("node #{} contradicts the primary: {d}", origin.node));
                }
            }
        }
        Ok(())
    }

    /// Checks a window `raw` of the chain authority (`start`) against the cross-checking node, as
    /// far as it can matter to KOB (finding C-H1).
    ///
    /// The cross-checking node vouches for the chain blocks and their transaction ids
    /// (`rpc::multi`), and the chain proofs for the merged block each KOB transaction names. Neither
    /// covers which copy of a transaction was accepted: a real block may carry a same-id copy with
    /// other signature scripts. So the chain blocks that hold a transaction that can matter
    /// (`super::trust`) are fetched from the cross-checking node too, and must agree in everything the
    /// indexer reads (`ChainSource::confirm_bodies`, which blames on a difference). With no node to
    /// ask (a single node, or the authority alone after `single_after`) it passes.
    async fn confirm_with_cross(&self, start: Hash32, raw: &RawVspcResponse) -> Result<(), String> {
        if !self.source.cross_check().checked {
            // No cross-checking node vouched for this answer (single node, or alone): nobody to ask.
            return Ok(());
        }
        let keys = super::trust::WindowKeys::of(&raw.chain_block_accepted_transactions);
        let ctx = self
            .blocking(move |i| super::trust::TrustContext::load(i.conn(), i.processor().tokens.clone(), &keys))
            .await
            .map_err(|e| {
                self.fault(WAIT_OWN);
                format!("database: {e}")
            })?;
        let flags = ctx.flag(&raw.chain_block_accepted_transactions);
        let blocks = &raw.chain_block_accepted_transactions;
        let runs: Vec<crate::rpc::BodyRun> = flag_runs(&flags, start, &raw.added_chain_block_hashes)
            .into_iter()
            .map(|(prev, first, len)| {
                let last = first + len - 1;
                let req = WindowRequest {
                    min_confirmations: self.cfg.min_confirmations,
                    end_blue: Some(blocks[last].chain_block_header.blue_score),
                    ..WindowRequest::new(prev, raw.added_chain_block_hashes[last])
                };
                crate::rpc::BodyRun { req, first, len }
            })
            .collect();
        if runs.is_empty() {
            return Ok(());
        }
        // The cross-checking node's time, not the authority's: a node that stalls its copies is benched
        // and rotated for it, and must not get the authority deposed.
        self.waiting_on(WAIT_OTHER, self.source.confirm_bodies(start, raw, &runs)).await.map(|_| ()).map_err(|e| {
            // kobd's own verdict says whose the failure is, never its text (finding R7C1-M1).
            self.fault(if e.waiting { WAIT_OTHER } else { WAIT_AUTHORITY });
            e.why
        })
    }

    fn record_fetch(&self, batch: &VspcBatch, t_fetch: std::time::Duration) {
        let n_txs: usize = batch.added.iter().map(|b| b.txs.len()).sum();
        let wire_bytes = batch.wire_bytes as u64;
        self.health.update(|h| {
            h.wire_bytes_total += wire_bytes;
            h.txs_fetched_total += n_txs as u64;
            h.last_batch_blocks = batch.added.len() as u64;
            h.last_batch_txs = n_txs as u64;
            h.last_batch_bytes = wire_bytes;
            h.last_fetch_ms = t_fetch.as_millis() as u64;
        });
    }

    /// Applies one batch requested from `c.start` and publishes what it changed.
    async fn commit(&self, batch: VspcBatch, c: Committed) -> StepOutcome {
        self.record_fetch(&batch, c.t_fetch);
        let n_txs: usize = batch.added.iter().map(|b| b.txs.len()).sum();
        let wire_bytes = batch.wire_bytes as u64;
        let last_blue = batch.added.last().map(|b| (b.header.hash, b.header.blue_score));
        // The cursor's time as verified: the proven header's, or with chain proofs off only a
        // header that hashes to its block's hash. Else it is read from the block's header
        // (`learn_cursor_time`), and unknown until then.
        let proven = self.proof.is_some();
        let last_ts = batch
            .added
            .last()
            .filter(|b| proven || crate::rpc::verify::header_hash(&b.header) == Some(b.header.hash))
            .map(|b| (b.header.hash, b.header.timestamp));
        // A deposal waiting for its successor: this batch serves chain stamped more than the
        // tolerance after the cursor block and before the deposal, that is, chain that existed and
        // the deposed authority held back. A halted network has none (`Blame`).
        let tol = self.cfg.authority_lag_tolerance.as_millis() as u64;
        let span = self.rule().blame.as_ref().filter(|b| !b.withheld).and_then(|b| b.cursor_ts.map(|c| (c + tol, b.at_ms)));
        let withheld = span.is_some_and(|(lo, hi)| {
            batch.added.iter().any(|b| {
                b.header.timestamp > lo
                    && b.header.timestamp <= hi
                    && (proven || crate::rpc::verify::header_hash(&b.header) == Some(b.header.hash))
            })
        });
        let start = c.start;
        let t1 = std::time::Instant::now();
        let applied = self.blocking(move |i| i.apply_batch(start, &batch)).await;
        let t_commit = t1.elapsed();
        match applied {
            Ok(a) => {
                // The batch is in the store: its bookkeeping (the cursor's time, the health report,
                // the answer of the authority, the floor, the notices) is not given up half done.
                // Its awaits are the store's and small node calls (`SMALL_CALL_TIMEOUT`).
                let _keep = Counted::up(&self.no_abort);
                self.contradiction_unsynced.store(false, std::sync::atomic::Ordering::Relaxed);
                if withheld {
                    if let Some(b) = self.rule().blame.as_mut() {
                        b.withheld = true;
                    }
                }
                let window = {
                    let mut w = self.win();
                    if c.prefetched {
                        w.cursor_moved();
                    } else if a.added > 0 || a.removed_hashes > 0 {
                        w.on_success(c.t_fetch, c.by_window);
                    }
                    w.current()
                };
                let blue = last_blue.filter(|(_, b)| *b > 0).or(c.end_blue.zip(last_blue).map(|(b, (h, _))| (h, b)));
                if let Some((h, b)) = blue.filter(|(h, _)| *h == a.cursor.hash) {
                    *self.cursor_blue.lock().unwrap_or_else(|e| e.into_inner()) = Some((h, b));
                }
                if let Some(t) = last_ts.filter(|(h, _)| *h == a.cursor.hash) {
                    *self.cursor_ts.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
                }
                // The cursor and its time move together: every judgement in between (the ticks of the
                // awaits below) sees the new cursor with its time, never one with the other's.
                *self.cursor_seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(a.cursor.hash);
                let now = now_ms();
                // Per-batch detail is logged at DEBUG (`RUST_LOG=kobd=debug`). The status line
                // every `--status-secs` says how the indexer is doing, as kaspad's "Processed N
                // blocks in the last 10s" does.
                if a.added >= 100 || c.by_window {
                    tracing::debug!(
                        added = a.added,
                        removed = a.removed_hashes,
                        txs = n_txs,
                        relevant = a.relevant_txs,
                        bytes = wire_bytes,
                        window_blue = (c.by_window && !c.prefetched).then_some(window),
                        prefetched = c.prefetched,
                        fetch_ms = c.t_fetch.as_millis() as u64,
                        parse_ms = c.t_parse.as_millis() as u64,
                        check_ms = c.t_check.as_millis() as u64,
                        commit_ms = t_commit.as_millis() as u64,
                        "applied batch"
                    );
                } else {
                    tracing::debug!(
                        added = a.added,
                        removed = a.removed_hashes,
                        fetch_ms = c.t_fetch.as_millis() as u64,
                        check_ms = c.t_check.as_millis() as u64,
                        "applied batch"
                    );
                }
                self.refresh_status().await;
                // A batch that the window ended leaves chain behind it. Else the cursor block's
                // verified age decides (more than `caught_up_daa` at 10 DAA a second), never the
                // node's claimed position.
                let age = last_ts.filter(|(h, _)| *h == a.cursor.hash).map(|(_, t)| self.wall_ms() as i64 - t as i64);
                // The verified age decides when it is known; the window (which the node's sink claim bounds) only when
                // it is not.
                let more = match age {
                    Some(ms) => ms > self.cfg.caught_up_daa as i64 * 100,
                    None => c.by_window || a.added > 0,
                };
                let orders_total =
                    if a.new_orders > 0 || a.reverted_rows_blocks > 0 { self.blocking(|i| i.order_count().ok()).await } else { None };
                let records_next = self.blocking(|i| i.records_next()).await;
                // The update notice is read again only when a placement of the batch announced a
                // newer release.
                if a.release_noticed {
                    if let Ok(Some(n)) = self.blocking(|i| i.newer_release_seen()).await {
                        super::release::publish(&self.health, n);
                    }
                }
                let state = if a.added == 0 || !more { FollowerState::Following } else { FollowerState::CatchingUp };
                // An answer. Whether it is progress is the progress rule's, by the cursor block's
                // time and the local clock alone, whatever the state or the node's position (module
                // documentation, *Progress*): it runs at the end of the step.
                self.chain_answered();
                let cursor_time =
                    self.cursor_ts.lock().unwrap_or_else(|e| e.into_inner()).filter(|(h, _)| *h == a.cursor.hash).map(|(_, t)| t);
                self.health.update(|h| {
                    h.state = state;
                    h.cursor_hash = Some(a.cursor.hash);
                    h.cursor_daa = a.cursor.daa;
                    h.cursor_time_unix_ms = cursor_time;
                    if !c.prefetched {
                        h.batch_window_blue = Some(window);
                    }
                    h.last_error = None;
                    h.last_poll_unix_ms = now_ms();
                    // The first poll sets the baseline; the progress rule stamps the rest.
                    if h.last_progress_unix_ms == 0 {
                        h.last_progress_unix_ms = now;
                    }
                    // A commit went through, so there is no storage error any more, and no gap.
                    h.halt_reason = None;
                    h.gap_reason = None;
                    if a.removed_hashes > 0 {
                        h.reorgs_total += 1;
                    }
                    if a.unknown_removed > 0 {
                        h.deep_reorgs_total += 1;
                    }
                    h.reverted_blocks_total += a.reverted_rows_blocks as u64;
                    h.blocks_applied_total += a.added as u64;
                    h.relevant_txs_total += a.relevant_txs;
                    if let Some(t) = orders_total {
                        h.orders_total = t;
                    }
                    if let Some(n) = records_next {
                        h.records_next_n = n;
                    }
                });
                self.note_catch_up();
                self.save_floor().await;
                if !a.event.is_empty() {
                    let _ = self.events.send(Arc::new(a.event));
                }
                if a.added == 0 && a.removed_hashes == 0 {
                    StepOutcome::Idle
                } else {
                    StepOutcome::Applied { added: a.added, removed: a.removed_hashes, more }
                }
            }
            Err(IngestError::EmptyAfterReorg) => {
                let msg = "node reported a reorg with no added blocks; waiting".to_string();
                self.set_state(FollowerState::Following, Some(msg.clone()));
                StepOutcome::Retry(msg)
            }
            Err(e @ IngestError::InconsistentRemoved(_)) => {
                let mut msg = format!("stored chain contradicts the node: {e}");
                // A public node that answers inconsistently is given up for another, and the
                // follower asks that one. Once two public nodes on different hosts agree with each
                // other against the store, the store halts (`rpc::multi`).
                match self.source.authority_contradicted(start, &msg) {
                    crate::rpc::StoreContradiction::Replaced => {
                        let msg = format!("{msg}; the public node was given up for another, asking it");
                        self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                        return StepOutcome::Retry(msg);
                    }
                    crate::rpc::StoreContradiction::Halt(Some(why)) => msg = format!("{msg}; {why}"),
                    crate::rpc::StoreContradiction::Halt(None) => {}
                }
                // An unsynced node may answer from a chain it is still building: no halt on it.
                let put_off = &self.contradiction_unsynced;
                if let Some(o) = self.wait_unless_synced(&format!("{msg}; nothing is halted until it is synced")).await {
                    put_off.store(true, std::sync::atomic::Ordering::Relaxed);
                    return o;
                }
                // That answer may predate the sync: the batch is fetched again first.
                if put_off.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    let msg = format!("{ASK_AGAIN} {msg}");
                    tracing::info!("{msg}");
                    self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                    return StepOutcome::Retry(msg);
                }
                self.health.update(|h| {
                    h.state = FollowerState::Gap;
                    h.gap_reason = Some(msg.clone());
                    h.last_error = Some(msg.clone());
                });
                StepOutcome::Gap(msg)
            }
            Err(e @ IngestError::Log(_)) => self.halt(&e),
            Err(e) => match super::db::storage_problem(&e) {
                Some(what) => self.storage_error(what, &e),
                None => {
                    // Not a storage problem: no sign it is kobd's own, and the batch came from the
                    // authority, so the pause after it is the authority's time (finding R7C1-M1).
                    self.fault(WAIT_AUTHORITY);
                    let msg = format!("commit failed: {e}");
                    self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                    StepOutcome::Retry(msg)
                }
            },
        }
    }

    async fn on_rpc_error(&self, e: RpcError) -> StepOutcome {
        // Every caller asked the chain authority. Whatever it answered (an error, a timeout, an
        // answer that does not decode) is its failure, and the pause after it its time; only kobd's
        // own refusal to go on unvouched (`RpcError::Unvouched`, raised by `rpc::multi` itself) is
        // the cross-checking node's (finding R7C1-M1).
        self.fault(if matches!(e, RpcError::Unvouched(_)) { WAIT_OTHER } else { WAIT_AUTHORITY });
        self.chain_failed("a chain request", &e);
        let mut kind = e.kind();
        if matches!(kind, NodeErrorKind::UnknownHash | NodeErrorKind::RetentionRootMissing) {
            // The store is rewound or halted on this only when the source confirms it.
            let cursor = self.blocking(|i| i.cursor()).await.ok().flatten();
            if let Some(cursor) = cursor {
                match self.source.confirm_unknown_cursor(cursor.hash, &e).await {
                    Ok(k) => kind = k,
                    Err(why) => {
                        let msg = format!(
                            "the chain authority disowns the cursor {}, which is not confirmed ({why}): nothing is rewound or halted",
                            cursor.hash
                        );
                        self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                        return StepOutcome::Retry(msg);
                    }
                }
            }
            match self.still_disowned_when_synced(cursor.map(|c| c.hash), kind).await {
                Ok(k) => kind = k,
                Err(o) => return o,
            }
        }
        match kind {
            NodeErrorKind::UnknownHash => self.recover_unknown_cursor().await,
            NodeErrorKind::RetentionRootMissing => {
                let msg = format!("{PRUNED_GAP} the node's retention: {e}");
                self.health.update(|h| {
                    h.state = FollowerState::Gap;
                    h.gap_reason = Some(msg.clone());
                    h.last_error = Some(msg.clone());
                });
                StepOutcome::Gap(msg)
            }
            NodeErrorKind::TransitionalIbd | NodeErrorKind::BlockTooDeep | NodeErrorKind::Other => {
                let msg = e.to_string();
                self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                StepOutcome::Retry(msg)
            }
        }
    }

    /// `None` when the node is synced, else the retry that waits for it. A node that is not
    /// synced (reset, re-syncing) may not know the cursor yet, so nothing is rewound or halted on
    /// its word.
    async fn wait_unless_synced(&self, what: &str) -> Option<StepOutcome> {
        let why = match self.source.server_info().await {
            Ok(i) if i.is_synced => return None,
            Ok(_) => format!("{NOT_SYNCED}: {what}"),
            Err(e) => format!("{what}, and whether the node is synced is unknown (getServerInfo: {e})"),
        };
        self.set_state(FollowerState::NodeUnavailable, Some(why.clone()));
        Some(StepOutcome::Retry(why))
    }

    /// The node disowns the cursor `at` (`kind`). It counts only once the node is synced and,
    /// asked again, still disowns it. A cursor the node knows again is followed on, with no gap.
    async fn still_disowned_when_synced(&self, at: Option<Hash32>, kind: NodeErrorKind) -> Result<NodeErrorKind, StepOutcome> {
        let what = "it disowns the cursor; nothing is rewound or halted until it is synced";
        if let Some(o) = self.wait_unless_synced(what).await {
            return Err(o);
        }
        let Some(at) = at else { return Ok(kind) };
        match self.source.chain_hashes(at).await {
            Ok(_) => {
                let msg = format!("{KNOWN_AGAIN} {at}; following on, no gap");
                tracing::info!("{msg}");
                self.set_state(FollowerState::CatchingUp, Some(msg.clone()));
                Err(StepOutcome::Retry(msg))
            }
            Err(e) if matches!(e.kind(), NodeErrorKind::UnknownHash | NodeErrorKind::RetentionRootMissing) => {
                Ok(if e.kind() == kind { kind } else { NodeErrorKind::UnknownHash })
            }
            Err(e) => {
                let msg = format!("asking the synced node for the cursor {at} again: {e}; nothing is rewound or halted");
                self.set_state(FollowerState::NodeUnavailable, Some(msg.clone()));
                Err(StepOutcome::Retry(msg))
            }
        }
    }

    /// The node does not know the cursor: rewinds to the newest stored block it still knows.
    async fn recover_unknown_cursor(&self) -> StepOutcome {
        let limit = self.cfg.max_walkback_blocks as usize;
        let candidates = match self.blocking(move |i| i.stored_blocks_desc(limit)).await {
            Ok(c) => c,
            Err(e) => return self.own_failure(format!("database: {e}")),
        };
        // Knowledge is monotone along the chain, because a node that knows a block knows its
        // ancestors. So the newest known stored block is found by bisection: O(log n) node calls
        // for a long window.
        let mut found = None;
        if let Some(oldest) = candidates.last() {
            match self.source.block_exists(oldest.1).await {
                Ok(true) => {
                    let (mut lo, mut hi) = (0usize, candidates.len() - 1);
                    while lo < hi {
                        let mid = (lo + hi) / 2;
                        match self.source.block_exists(candidates[mid].1).await {
                            Ok(true) => hi = mid,
                            Ok(false) => lo = mid + 1,
                            Err(e) => return StepOutcome::Retry(format!("getBlock: {e}")),
                        }
                    }
                    found = Some(candidates[lo]);
                }
                Ok(false) => {}
                Err(e) => return StepOutcome::Retry(format!("getBlock: {e}")),
            }
        }
        if let Some((seq, hash, daa)) = found {
            let target = Cursor { hash, daa };
            return match self.blocking(move |i| i.rewind_to(seq, target)).await {
                Ok(a) => {
                    tracing::warn!(to = %hash, reverted = a.reverted_rows_blocks, "cursor unknown to the node: rewound");
                    *self.cursor_seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash);
                    self.chain_answered();
                    self.win().cursor_moved();
                    self.health.update(|h| {
                        h.cursor_hash = Some(hash);
                        h.cursor_daa = daa;
                        h.cursor_time_unix_ms = None;
                        h.reverted_blocks_total += a.reverted_rows_blocks as u64;
                        h.reorgs_total += 1;
                    });
                    if !a.event.is_empty() {
                        let _ = self.events.send(Arc::new(a.event));
                    }
                    StepOutcome::Rewound { blocks: a.reverted_rows_blocks }
                }
                Err(e @ IngestError::Log(_)) => self.halt(&e),
                Err(e) => self.own_failure(format!("rewind failed: {e}")),
            };
        }
        let msg = format!("{NOTHING_KNOWN}{PRUNED_GAP} pruning, or the node was reset");
        self.health.update(|h| {
            h.state = FollowerState::Gap;
            h.gap_reason = Some(msg.clone());
            h.last_error = Some(msg.clone());
        });
        StepOutcome::Gap(msg)
    }

    /// Runs until `shutdown` flips to true.
    ///
    /// A gap stops the following for good, with state `gap`, until it does.
    pub async fn run(&self, shutdown: watch::Receiver<bool>) {
        self.run_loop(shutdown, false).await;
    }

    /// Like [`Follower::run`], but a gap that the pruning of the node caused ends the run at once.
    ///
    /// A gap is such a gap when [`is_pruned_gap`] says so. The run does not wait for the shutdown.
    /// It returns the reason, and the state stays `gap`, for the caller to move the store past it
    /// ([`super::recovery`]). It returns `None` on the shutdown, or on a halt that needs the
    /// operator.
    pub async fn run_recovering(&self, shutdown: watch::Receiver<bool>) -> Option<String> {
        self.run_loop(shutdown, true).await
    }

    async fn run_loop(&self, mut shutdown: watch::Receiver<bool>, recover: bool) -> Option<String> {
        let mut failures = 0u32;
        if self.proof.is_none() {
            tracing::warn!("chain proofs are OFF ([chain_proof] enabled = false, or the node serves none): no batch is proven, and the time of the cursor's chain block, which the chain authority is judged by, is the node's word (checked against the block's hash only)");
        }
        // The store is open and the first request to the node goes out now (an operator's marker, and the stop test's).
        tracing::info!("following the node from the store's cursor");
        loop {
            if *shutdown.borrow() {
                break;
            }
            // A step waits on the node, and a window can take minutes to arrive, so the stop does
            // not wait for it. Dropping a step loses nothing: its commit is one blocking task that
            // runs to its end, and the next start resumes at the cursor.
            let outcome = tokio::select! {
                o = self.step() => o,
                _ = async { let _ = shutdown.wait_for(|s| *s).await; } => break,
            };
            self.lean_tick().await;
            self.disk_tick().await;
            self.quotes_tick().await;
            let delay = match &outcome {
                StepOutcome::Applied { more: true, .. } | StepOutcome::Rewound { .. } => {
                    failures = 0;
                    Duration::ZERO
                }
                // No progress yet, but a different request is due at once. This is bounded, because
                // the window doubles.
                StepOutcome::Widened { .. } => Duration::ZERO,
                // Another node is the chain authority now (the source warned): ask it at once.
                StepOutcome::Handover(r) => {
                    failures = 0;
                    tracing::info!("{r}");
                    Duration::ZERO
                }
                StepOutcome::Applied { .. } | StepOutcome::Idle => {
                    failures = 0;
                    self.cfg.poll_interval
                }
                StepOutcome::Retry(r) => {
                    failures = failures.saturating_add(1);
                    if retry_is_routine(r, failures, self.fault.load(std::sync::atomic::Ordering::Relaxed) == WAIT_OTHER) {
                        tracing::debug!(attempt = failures, "{r}");
                    } else {
                        tracing::warn!(attempt = failures, "{r}");
                    }
                    if is_tip_reorg(&outcome) || r.starts_with(KNOWN_AGAIN) || r.starts_with(ASK_AGAIN) {
                        // The node answers: poll again, without a growing backoff.
                        self.cfg.poll_interval
                    } else {
                        let d = self.cfg.backoff.saturating_mul(1u32 << failures.min(10).saturating_sub(1));
                        d.min(self.cfg.max_backoff)
                    }
                }
                StepOutcome::Gap(r) => {
                    if recover && is_pruned_gap(r) {
                        return Some(r.clone());
                    }
                    tracing::error!("indexer halted: {r}. See docs/ops/indexer.md (Part B, 7.4).");
                    Duration::from_secs(5)
                }
                StepOutcome::Halted(r) => {
                    tracing::error!("indexer halted: {r}. See docs/ops/indexer.md (Part B, 8).");
                    Duration::from_secs(5)
                }
            };
            self.health.update(|h| h.consecutive_failures = failures);
            if let StepOutcome::Gap(r) | StepOutcome::Halted(r) = &outcome {
                // Stay halted: do not poll the node again until the operator restarts after
                // bootstrapping. Say so again every `HALT_REMIND`, because an unattended executor
                // stays up and idle, and one line at the start is easily missed.
                loop {
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        _ = tokio::time::sleep(HALT_REMIND) => {
                            tracing::error!("indexer still halted, nothing is indexed or traded: {r}. See docs/ops/indexer.md (Part B, 7.4 and 8).");
                        }
                    }
                }
                break;
            }
            if delay.is_zero() {
                tokio::task::yield_now().await;
                continue;
            }
            // The pause is the time of whoever the step waited on last: after the follower's own
            // failure its own, after a cross-checking node's its, else the authority's (a poll
            // after a normal step, a backoff after the authority's failure).
            let whose = match &outcome {
                // Set by kobd at the failure itself, never read from its text (finding R7C1-M1).
                StepOutcome::Retry(_) => self.fault.load(std::sync::atomic::Ordering::Relaxed),
                _ => WAIT_AUTHORITY,
            };
            tokio::select! {
                _ = self.waiting_on(whose, self.ticked(true, tokio::time::sleep(delay))) => {}
                _ = shutdown.changed() => {}
            }
        }
        self.health.update(|h| {
            if h.state != FollowerState::Gap {
                h.state = FollowerState::Stopped;
            }
        });
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{asked_in_order, retry_is_routine, PROOF_FETCHES};
    use crate::rpc::multi::TIPS_DIFFER;
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::Duration;

    /// The proof requests of a batch: at most `PROOF_FETCHES` at once, the answers in the order
    /// of the requests whatever order they arrive in, and far less time than one after another.
    #[tokio::test(start_paused = true)]
    async fn proof_requests_go_out_together_and_answer_in_order() {
        let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let n = 40usize;
        let t0 = tokio::time::Instant::now();
        let got: Vec<usize> = asked_in_order(0..n, PROOF_FETCHES, |i| {
            let (now, peak) = (&now, &peak);
            async move {
                peak.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                // Later requests answer sooner.
                tokio::time::sleep(Duration::from_millis(10 * (n - i) as u64)).await;
                now.fetch_sub(1, SeqCst);
                i
            }
        })
        .collect()
        .await;
        assert_eq!(got, (0..n).collect::<Vec<_>>());
        assert_eq!(peak.load(SeqCst), PROOF_FETCHES);
        // One after another: 8.2 s. At once, about the slowest of each group in flight.
        let one_by_one: u64 = (1..=n as u64).map(|k| 10 * k).sum();
        assert!(t0.elapsed() < Duration::from_millis(one_by_one / 4), "{:?}", t0.elapsed());
        // One request: a round trip, as before.
        let t1 = tokio::time::Instant::now();
        let one: Vec<u8> = asked_in_order([7u8], PROOF_FETCHES, |x| async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            x
        })
        .collect()
        .await;
        assert_eq!((one, t1.elapsed()), (vec![7], Duration::from_millis(300)));
    }

    /// Nothing is asked before the first answer is wanted, and a caller that stops at a failure
    /// (it drops the stream) asks for nothing more.
    #[tokio::test(start_paused = true)]
    async fn a_proof_that_stops_asks_for_nothing_more() {
        let asked = AtomicUsize::new(0);
        let mut s = std::pin::pin!(asked_in_order(0..100usize, 4, |i| {
            let asked = &asked;
            async move {
                asked.fetch_add(1, SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                i
            }
        }));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(asked.load(SeqCst), 0, "nothing before the stream is polled");
        assert_eq!(s.next().await, Some(0));
        let after_first = asked.load(SeqCst);
        assert!(after_first <= 5, "{after_first}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(asked.load(SeqCst), after_first, "an idle stream asks for nothing more");
    }

    /// A flag every 5th chain block (cheap spam) gives one run each, so a window of
    /// thousands would ask hundreds of cross-check requests. Past `MAX_BODY_RUNS` they are one span.
    #[test]
    fn flagged_runs_are_bounded_per_window() {
        use super::flag_runs;
        use crate::hex::Hash32;
        let hashes: Vec<Hash32> = (0..2000u32).map(|i| Hash32([(i % 251) as u8; 32])).collect();
        let few: Vec<bool> = (0..2000).map(|i| i == 10 || i == 500).collect();
        assert_eq!(flag_runs(&few, Hash32([0xee; 32]), &hashes), vec![(hashes[9], 10, 1), (hashes[499], 500, 1)]);
        let spam: Vec<bool> = (0..2000).map(|i| i % 5 == 2).collect();
        let runs = flag_runs(&spam, Hash32([0xee; 32]), &hashes);
        assert_eq!(runs, vec![(hashes[1], 2, 1996)], "one span from the first flagged block to the last");
    }

    #[test]
    fn differing_tips_warn_only_when_they_repeat() {
        let r = format!("node error: {TIPS_DIFFER} (chain block #0 differs): nothing is indexed until they agree");
        assert!(retry_is_routine(&r, 1, false) && retry_is_routine(&r, 2, false));
        assert!(!retry_is_routine(&r, 3, false));
        assert!(!retry_is_routine("node error: the nodes disagree on the next chain block (x): nothing is indexed", 1, false));
        assert!(retry_is_routine("node error: anything", 1, true));
        assert!(!retry_is_routine("transport: closed", 1, false));
    }

    /// The follower runs the chain proofs on a real recorded batch (`rpc::proof` fixtures): the
    /// honest batch is applied, a tampered one is refused, nothing of it is applied, and the node
    /// is reported.
    mod chain_proof {
        use super::super::*;
        use crate::rpc::proof::tests::{fixture, Fixture, MAINNET, TN10};
        use crate::rpc::types::{AddressUtxo, ChainHashes, DagInfo, ServerInfo};
        use std::sync::atomic::Ordering::SeqCst;

        struct Recorded {
            fx: Fixture,
            tamper: fn(&mut RawVspcResponse),
            refused: Mutex<Vec<String>>,
            /// The round trip of each proof request (`getBlock`, `getSeqCommitLaneProof`).
            delay: Duration,
            /// Proof requests in flight now, and the most seen at once.
            in_flight: std::sync::atomic::AtomicUsize,
            peak: std::sync::atomic::AtomicUsize,
            /// Lane proofs at the batch's end still to answer that the block left the selected
            /// parent chain (a tip reorg after the batch was served).
            reorgs: std::sync::atomic::AtomicUsize,
            /// The `minConfirmationCount` of each VSPC request.
            asked: Mutex<Vec<Option<u64>>>,
            /// Lane proofs at the cursor answer "too deep" (the node pruned past it).
            too_deep: std::sync::atomic::AtomicBool,
            /// `getServerInfo` says not synced.
            unsynced: std::sync::atomic::AtomicBool,
            /// What the follower told the source of a failing authority.
            failing: Mutex<Vec<String>>,
            /// Who serves the proofs and blocks, and who was blamed for a refused batch.
            proof_origin: Mutex<Origin>,
            blamed: Mutex<Vec<Origin>>,
            /// Lane proofs that do not give the header's commitment.
            bad_proofs: std::sync::atomic::AtomicBool,
            /// User lanes added to the first chain block, each with a transaction of its own (finding R9C1-H1); their proofs
            /// are the native lane's (the tests leave the lane checks out).
            extra_lanes: std::sync::atomic::AtomicUsize,
            /// Lane proofs at any chain block of the batch answer as at its last one (the tests leave the lane checks out).
            inside: std::sync::atomic::AtomicBool,
            /// Fetches of the recorded merged block with its transactions.
            merged_fetches: std::sync::atomic::AtomicUsize,
        }

        impl Recorded {
            /// One proof request: in flight for the round trip.
            async fn round_trip(&self) {
                use std::sync::atomic::Ordering::SeqCst;
                let now = self.in_flight.fetch_add(1, SeqCst) + 1;
                self.peak.fetch_max(now, SeqCst);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                self.in_flight.fetch_sub(1, SeqCst);
            }

            fn last(&self) -> (Hash32, u64) {
                let r = self.fx.raw();
                let b = r.chain_block_accepted_transactions.last().unwrap();
                (b.chain_block_header.hash, b.chain_block_header.blue_score)
            }
        }

        impl ChainSource for Recorded {
            async fn vspc_v2(&self, req: VspcRequest) -> Result<RawVspcResponse, RpcError> {
                assert_eq!(req.data_verbosity_level, crate::rpc::types::Verbosity::Full, "the authority is asked at Full");
                self.asked.lock().unwrap().push(req.min_confirmation_count);
                let mut r = self.fx.raw();
                if req.start_hash != self.fx.start {
                    r.added_chain_block_hashes.clear();
                    r.chain_block_accepted_transactions.clear();
                }
                (self.tamper)(&mut r);
                let extra = self.extra_lanes.load(SeqCst);
                if extra > 0 && !r.chain_block_accepted_transactions.is_empty() {
                    let t0 = r
                        .chain_block_accepted_transactions
                        .iter()
                        .flat_map(|b| &b.accepted_transactions)
                        .find(|t| t.subnetwork_id.as_ref().is_some_and(|s| s.0 == [0; 20]) && !t.inputs.is_empty())
                        .cloned()
                        .expect("a native transaction");
                    for i in 0..extra {
                        let mut t = t0.clone();
                        let mut sub = [0u8; 20];
                        sub[..4].copy_from_slice(&[i as u8, (i >> 8) as u8, (i >> 16) as u8, 1]);
                        t.subnetwork_id = Some(crate::hex::HexBytes(sub.to_vec()));
                        t.payload.0.clear();
                        for o in &mut t.outputs {
                            o.covenant = None;
                        }
                        t.verbose_data.transaction_id = crate::rpc::verify::tx_id(&t).unwrap();
                        r.chain_block_accepted_transactions[0].accepted_transactions.push(t);
                    }
                }
                Ok(r)
            }
            async fn dag_info(&self) -> Result<DagInfo, RpcError> {
                let (sink, _) = self.last();
                Ok(DagInfo { network: self.fx.network.clone(), sink, pruning_point_hash: self.fx.start, virtual_daa_score: 0 })
            }
            async fn server_info(&self) -> Result<ServerInfo, RpcError> {
                Ok(ServerInfo {
                    server_version: "2.1.0".into(),
                    network_id: self.fx.network.clone(),
                    is_synced: !self.unsynced.load(SeqCst),
                    has_utxo_index: true,
                    virtual_daa_score: 0,
                })
            }
            async fn utxos_by_addresses(&self, _a: &[String]) -> Result<Vec<AddressUtxo>, RpcError> {
                Ok(vec![])
            }
            async fn block_exists(&self, _h: Hash32) -> Result<bool, RpcError> {
                Ok(true)
            }
            async fn sink_blue_score(&self) -> Result<u64, RpcError> {
                Ok(self.last().1)
            }
            async fn block_blue_score(&self, h: Hash32) -> Result<Option<u64>, RpcError> {
                if h == self.fx.start {
                    return Ok(Some(self.fx.start_header.blue_score));
                }
                Ok(self
                    .fx
                    .raw()
                    .chain_block_accepted_transactions
                    .iter()
                    .find(|b| b.chain_block_header.hash == h)
                    .map(|b| b.chain_block_header.blue_score))
            }
            async fn chain_hashes(&self, _s: Hash32) -> Result<ChainHashes, RpcError> {
                Ok(ChainHashes::default())
            }
            fn proves_chain(&self) -> bool {
                true
            }
            async fn lane_proof(
                &self,
                block: Hash32,
                lane: Hash32,
            ) -> Result<(kaspa_rpc_core::GetSeqCommitLaneProofResponse, Origin), RpcError> {
                // A node slower than the per-call bound: the call times out at the bound.
                if self.delay > crate::rpc::SMALL_CALL_TIMEOUT {
                    tokio::time::sleep(crate::rpc::SMALL_CALL_TIMEOUT).await;
                    return Err(RpcError::Timeout(crate::rpc::SMALL_CALL_TIMEOUT));
                }
                self.round_trip().await;
                let from = *self.proof_origin.lock().unwrap();
                let native = crate::rpc::proof::native_lane();
                let key = kaspa_hashes::Hash::from_bytes(lane.0);
                let key = if self.extra_lanes.load(SeqCst) > 0 && !self.fx.proofs.contains_key(&key) { native } else { key };
                let p = self.fx.proofs.get(&key).ok_or_else(|| RpcError::Node("no such lane".into()))?;
                let mut p = p.clone();
                if self.bad_proofs.load(SeqCst) {
                    p.1.payload_and_ctx_digest = kaspa_hashes::Hash::from_bytes([7; 32]);
                }
                match block {
                    b if b == self.fx.start && self.too_deep.load(SeqCst) => {
                        Err(RpcError::Node(format!("block {b} is too deep (before the current pruning point)")))
                    }
                    b if b == self.fx.start => Ok((p.0, from)),
                    b if b == self.last().0 && self.reorgs.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1)).is_ok() => {
                        Err(RpcError::Node(format!("block {b} is not in the selected parent chain")))
                    }
                    b if b == self.last().0 => Ok((p.1, from)),
                    b if self.inside.load(SeqCst) && self.fx.raw().added_chain_block_hashes.contains(&b) => Ok((p.1, from)),
                    _ => Err(RpcError::Node("not recorded".into())),
                }
            }
            async fn block(&self, hash: Hash32, txs: bool) -> Result<Option<(kaspa_consensus_core::block::Block, Origin)>, RpcError> {
                self.round_trip().await;
                if hash.0 == self.fx.merged.header.hash.as_bytes() {
                    self.merged_fetches.fetch_add(usize::from(txs), SeqCst);
                    return Ok(Some((self.fx.merged.clone(), *self.proof_origin.lock().unwrap())));
                }
                Ok((hash == self.fx.start).then(|| {
                    (kaspa_consensus_core::block::Block::new(self.fx.start_header.clone(), vec![]), *self.proof_origin.lock().unwrap())
                }))
            }
            fn chain_refused(&self, origin: Origin, why: &str) {
                self.refused.lock().unwrap().push(why.to_string());
                self.blamed.lock().unwrap().push(origin);
            }
            async fn authority_failing(&self, _at: Hash32, why: &str) -> bool {
                self.failing.lock().unwrap().push(why.to_string());
                false
            }
        }

        fn follower(
            text: &str,
            tamper: fn(&mut RawVspcResponse),
        ) -> (Follower<Recorded>, Arc<Recorded>, Arc<Mutex<Ingest>>, Arc<HealthState>) {
            follower_with(text, tamper, Duration::ZERO)
        }

        fn follower_with(
            text: &str,
            tamper: fn(&mut RawVspcResponse),
            delay: Duration,
        ) -> (Follower<Recorded>, Arc<Recorded>, Arc<Mutex<Ingest>>, Arc<HealthState>) {
            follower_tracking(text, tamper, delay, &[])
        }

        /// [`follower_with`], with `tracked` added to the token allowlist: a transaction with an output bound to one of
        /// them can matter to KOB whatever templates the fixture was recorded under.
        fn follower_tracking(
            text: &str,
            tamper: fn(&mut RawVspcResponse),
            delay: Duration,
            tracked: &[&str],
        ) -> (Follower<Recorded>, Arc<Recorded>, Arc<Mutex<Ingest>>, Arc<HealthState>) {
            let fx = fixture(text);
            let network = fx.network.clone();
            let start = fx.start;
            let source = Arc::new(Recorded {
                fx,
                tamper,
                refused: Mutex::new(vec![]),
                delay,
                in_flight: Default::default(),
                peak: Default::default(),
                reorgs: Default::default(),
                asked: Mutex::new(vec![]),
                too_deep: Default::default(),
                unsynced: Default::default(),
                failing: Mutex::new(vec![]),
                proof_origin: Mutex::new(Origin::PRIMARY),
                blamed: Mutex::new(vec![]),
                bad_proofs: Default::default(),
                extra_lanes: Default::default(),
                inside: Default::default(),
                merged_fetches: Default::default(),
            });
            let conn = crate::indexer::db::open_memory(&network).unwrap();
            let ingest =
                Arc::new(Mutex::new(Ingest::new(conn, processor_tracking(tracked), None).with_config(crate::testkit::wide_window())));
            let health = Arc::new(HealthState::new(&network));
            let (events, _) = broadcast::channel(8);
            let mut cfg = FollowerConfig::from_indexer(&crate::config::IndexerConfig { network, ..Default::default() });
            cfg.start = StartMode::Hash(start);
            cfg.fetch_parallel = 1;
            assert!(cfg.chain_proof.is_some(), "on by default");
            let f = Follower::new(source.clone(), ingest.clone(), cfg, health.clone(), events);
            (f, source, ingest, health)
        }

        /// The TN10 fixture's KOB placements were recorded under older order templates, which no longer place an order,
        /// so the covenants their outputs bind are tracked instead: those transactions still matter to KOB, and the
        /// fixture's merged block is fetched for them.
        const TN10_PLACED: [&str; 5] = [
            "55aac2b50751678b3795e5c7fbbf0bd7b3e076d77c1ecbcbcf4f8ecc773e07bf",
            "c064d410a49d48d6ae926187f50d8caf6889141b017701301d66ee8164e69493",
            "e4c48b9d279add209de5dd316d8d8f66eb558bfde622b3258f19a473e56a9056",
            "7cb0ffe9c3a4f667418922d0f6271bea79db5d28d96c0cbe5bce4f158197be7c",
            "9c049f2eef00ff76e3e9a7175adae310da3a079bde102b783e91f446a482e99d",
        ];

        fn processor_tracking(tracked: &[&str]) -> crate::indexer::processor::Processor {
            let mut p = crate::testkit::processor();
            if !tracked.is_empty() {
                let base = |c: [u8; 32]| p.tokens.get(&Hash32(c)).cloned().expect("a testkit token");
                let mut entries = vec![base(crate::testkit::TOKEN_COV), base(crate::testkit::TOKEN_COV_KRON)];
                for (k, id) in tracked.iter().enumerate() {
                    let mut e = entries[0].clone();
                    e.ticker = format!("FX{k}");
                    e.covenant_id = Hash32(kob_protocol::json::hex32(id).unwrap());
                    entries.push(e);
                }
                p.tokens = Arc::new(crate::tokens::TokenAllowlist::from_entries(entries));
            }
            p
        }

        /// One chain block with thousands of lanes against a node whose lane proofs take long (finding R9C1-H1). Every lane proof
        /// answered is kept across steps (a step the progress rule gives up resumes where it stopped), and a period in
        /// which the proofs answered rise is progress although the cursor waits for them. So the block is applied:
        /// at 0.4 s a call with 4,000 lanes in one chain block (8,000 calls, more than two periods of the rule), and at
        /// 28 s a call (just under the 30 s per-call bound) with 300. The recorded node proves only at its last chain
        /// block, so a piece cannot end inside the window here. The cursor is an hour behind with its time known, so the
        /// rule judges from the first step. A node over the bound times its calls out, which no proof count excuses:
        /// nothing is applied and the health says failing. Before, the end proofs were dropped at every abort and the
        /// 0.4 s block was never applied within 30 minutes.
        #[tokio::test(start_paused = true)]
        async fn a_lane_heavy_chain_block_is_proven_across_steps_against_a_slow_node() {
            for (delay_ms, lanes, applies, within_s) in
                [(400u64, 4_000usize, true, 1_800u64), (28_000, 300, true, 3 * 3_600), (31_000, 300, false, 1_800)]
            {
                let (mut f, src, ingest, health) = follower_with(MAINNET, |_| {}, Duration::from_millis(delay_ms));
                src.extra_lanes.store(lanes, SeqCst);
                // the expensive case of R9-K: every lane holds a spend of a tracked output
                f.prove_every_lane.store(true, SeqCst);
                // an hour behind, its time known from the start: the progress rule judges the first step too
                f.set_clock_at(src.fx.start_header.timestamp + 3_600_000);
                *f.cursor_ts.lock().unwrap() = Some((src.fx.start, src.fx.start_header.timestamp));
                {
                    let p = f.proof.as_ref().unwrap();
                    let mut g = p.lock().unwrap();
                    let old = std::mem::replace(&mut *g, ChainProof::new(ChainProofConfig::default(), "mainnet"));
                    *g = old.skipping(crate::rpc::proof::skip::LANES);
                }
                let (stop, rx) = watch::channel(false);
                let start = src.fx.start;
                let watcher = async {
                    let t0 = tokio::time::Instant::now();
                    while t0.elapsed() < Duration::from_secs(within_s) {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        if cursor(&ingest) != start {
                            break;
                        }
                    }
                    let _ = stop.send(true);
                    t0.elapsed()
                };
                let ((), took) = tokio::join!(f.run(rx), watcher);
                let moved = cursor(&ingest) != start;
                assert_eq!(moved, applies, "{delay_ms} ms a call, {lanes} lanes: applied after {took:?}");
                if !applies {
                    let h = health.snapshot();
                    assert_eq!(h.authority_pace.map(|p| p.state), Some(PaceState::Failing), "a node over the bound fails");
                }
            }
        }

        /// R9-K: the same 4,000-lane chain block against the same 0.4 s node, its lanes holding nothing the store
        /// tracks: no user lane is proven, so the block is applied after the native lane's proofs alone, in seconds,
        /// where proving every lane took 405 s (the test above).
        #[tokio::test(start_paused = true)]
        async fn a_junk_lane_flood_costs_no_lane_proofs() {
            let (mut f, src, ingest, _health) = follower_with(MAINNET, |_| {}, Duration::from_millis(400));
            src.extra_lanes.store(4_000, SeqCst);
            f.set_clock_at(src.fx.start_header.timestamp + 3_600_000);
            *f.cursor_ts.lock().unwrap() = Some((src.fx.start, src.fx.start_header.timestamp));
            {
                let p = f.proof.as_ref().unwrap();
                let mut g = p.lock().unwrap();
                let old = std::mem::replace(&mut *g, ChainProof::new(ChainProofConfig::default(), "mainnet"));
                *g = old.skipping(crate::rpc::proof::skip::LANES);
            }
            let (stop, rx) = watch::channel(false);
            let start = src.fx.start;
            let watcher = async {
                let t0 = tokio::time::Instant::now();
                while t0.elapsed() < Duration::from_secs(600) {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if cursor(&ingest) != start {
                        break;
                    }
                }
                let _ = stop.send(true);
                t0.elapsed()
            };
            let ((), took) = tokio::join!(f.run(rx), watcher);
            assert_ne!(cursor(&ingest), start, "applied");
            assert!(took < Duration::from_secs(60), "applied after {took:?}");
            let answered = f.proofs_answered.load(SeqCst);
            assert!(answered < 16, "the native lanes' proofs only, not 8,000: {answered}");
        }

        fn cursor(ingest: &Mutex<Ingest>) -> Hash32 {
            ingest.lock().unwrap().cursor().unwrap().unwrap().hash
        }

        #[tokio::test]
        async fn an_honest_batch_is_applied_and_a_tampered_one_is_refused() {
            for text in [TN10, MAINNET] {
                let (f, src, ingest, health) = follower(text, |_| {});
                let (last, _) = src.last();
                let n = src.fx.raw().added_chain_block_hashes.len();
                let o = f.step().await;
                assert!(matches!(o, StepOutcome::Applied { added, .. } if added == n), "{o:?}");
                assert_eq!(cursor(&ingest), last);
                let p = health.snapshot().chain_proof.unwrap();
                assert_eq!((p.blocks_total, p.refused_total), (n as u64, 0));
                assert!(src.refused.lock().unwrap().is_empty());
                assert!(!health.snapshot().cross_checked, "a single node is not cross-checked");

                // A native transaction hidden by the node: refused, nothing applied, the node reported. (A user-lane
                // transaction that spends nothing tracked is not proven, R9-K: the native lane always is.)
                let (f, src, ingest, health) = follower(text, |r| {
                    let native = |t: &crate::rpc::types::Tx| t.subnetwork_id.as_ref().is_some_and(|s| s.0 == [0u8; 20]);
                    let b = r.chain_block_accepted_transactions.iter_mut().find(|b| b.accepted_transactions.iter().any(native));
                    if let Some(b) = b {
                        let k = b.accepted_transactions.iter().rposition(native).expect("a native transaction");
                        b.accepted_transactions.remove(k);
                    }
                });
                let o = f.step().await;
                assert!(matches!(&o, StepOutcome::Retry(m) if m.contains("chain proof refused")), "{o:?}");
                assert_eq!(cursor(&ingest), src.fx.start, "nothing applied");
                assert_eq!(src.refused.lock().unwrap().len(), 1);
                let p = health.snapshot().chain_proof.unwrap();
                assert_eq!((p.blocks_total, p.refused_total), (0, 1));
                assert!(health.snapshot().status_line().contains("chain proofs refused 1"));
            }
        }

        /// A lane proof the node can no longer serve at the cursor (`BlockTooDeep`) is no
        /// `node_unavailable` for ever: nothing while the node is not synced, then, the cursor
        /// being older than the pruning depth by its verified time, a gap shown in the health that
        /// is left by itself once a node serves the proof (finding R8C1-M1). Nothing is applied unproven.
        #[tokio::test]
        async fn a_lane_proof_too_deep_shows_a_gap_once_the_node_is_synced() {
            let (f, src, ingest, health) = follower(TN10, |_| {});
            ingest.lock().unwrap().init_cursor(&Cursor { hash: src.fx.start, daa: 0 }).unwrap();
            src.too_deep.store(true, SeqCst);
            src.unsynced.store(true, SeqCst);
            let o = f.step().await;
            assert!(matches!(&o, StepOutcome::Retry(m) if m.starts_with(NOT_SYNCED) && m.contains(PROOF_TOO_DEEP)), "{o:?}");
            assert_eq!(health.snapshot().state, FollowerState::NodeUnavailable);
            src.unsynced.store(false, SeqCst);
            let o = f.step().await;
            let StepOutcome::Retry(why) = &o else { panic!("{o:?}") };
            assert!(why.starts_with(PROOF_TOO_DEEP) && why.contains("too deep") && !is_pruned_gap(why), "{why}");
            let h = health.snapshot();
            assert_eq!((h.state, h.gap_reason.as_deref()), (FollowerState::Gap, Some(why.as_str())));
            assert_eq!(cursor(&ingest), src.fx.start, "nothing applied");
            assert_eq!(h.chain_proof.unwrap().refused_total, 0, "the node is not blamed");
            // A node serves the proof again: the batch applies and the gap is left.
            src.too_deep.store(false, SeqCst);
            let o = f.step().await;
            assert!(matches!(o, StepOutcome::Applied { .. }), "{o:?}");
            let h = health.snapshot();
            assert!(h.state != FollowerState::Gap && h.gap_reason.is_none(), "{:?} {:?}", h.state, h.gap_reason);
        }

        /// "too deep" of a cursor younger than the pruning depth by its verified time is a
        /// lie of the node: no gap, the node is blamed, and the batch is asked again (finding R8C1-M1).
        #[tokio::test]
        async fn a_too_deep_from_the_node_at_a_recent_cursor_is_no_gap() {
            let (mut f, src, ingest, health) = follower(TN10, |_| {});
            f.set_clock_at(src.fx.start_header.timestamp + 60_000);
            ingest.lock().unwrap().init_cursor(&Cursor { hash: src.fx.start, daa: 0 }).unwrap();
            src.too_deep.store(true, SeqCst);
            for _ in 0..3 {
                let o = f.step().await;
                assert!(matches!(&o, StepOutcome::Retry(m) if m.contains("within the network's pruning depth")), "{o:?}");
                let h = health.snapshot();
                assert!(h.state != FollowerState::Gap && h.gap_reason.is_none(), "{:?}", h.state);
            }
            assert_eq!(cursor(&ingest), src.fx.start, "nothing applied");
        }

        /// The proofs of a batch wait one round trip per kind of request, not one per request: the
        /// lanes new at the anchor go out together (two on the mainnet fixture), as the lanes at the
        /// batch's end do, and the merged blocks are fetched meanwhile. One by one, a batch waited a
        /// round trip per lane at the anchor and per merged block, after the lanes.
        #[tokio::test(start_paused = true)]
        async fn the_proof_requests_of_a_batch_go_out_together() {
            let rtt = Duration::from_millis(300);
            let mut merged = 0;
            for text in [MAINNET, TN10] {
                let tracked: &[&str] = if text == TN10 { &TN10_PLACED } else { &[] };
                let (f, src, ingest, health) = follower_tracking(text, |_| {}, rtt, tracked);
                // every lane of the fixture, as if each held a spend of a tracked output (R9-K): the point is that the
                // requests go out together
                f.prove_every_lane.store(true, SeqCst);
                let lanes = src.fx.proofs.len();
                let t0 = tokio::time::Instant::now();
                let o = f.step().await;
                let took = t0.elapsed();
                assert!(matches!(o, StepOutcome::Applied { .. }), "{o:?}");
                assert_eq!(cursor(&ingest), src.last().0);
                let p = health.snapshot().chain_proof.unwrap();
                assert_eq!(p.refused_total, 0);
                assert!(src.refused.lock().unwrap().is_empty());
                // The anchor's header, the lanes at the anchor, the lanes at the end. The merged
                // blocks of the transactions that can matter to KOB arrive meanwhile.
                let rounds = 3;
                merged += p.merged_blocks_total;
                assert!(took >= rtt * rounds && took < rtt * (rounds + 1), "{took:?} for {rounds} round trips, {lanes} lanes");
                assert!(src.peak.load(SeqCst) >= lanes, "the lanes were asked together");
            }
            // The mainnet fixture has two lanes: one by one they took a round trip more, and the
            // merged block one more after them.
            assert_eq!(fixture(MAINNET).proofs.len(), 2);
            assert!(merged > 0, "a merged block was checked");
        }

        /// A tip reorg takes the batch's last block off the chain between the batch and its lane
        /// proofs (TN10 soak: several times a minute). A batch with no chain block
        /// `TIP_REORG_CONFIRMATIONS` below its end (the TN10 fixture spans 6 blue score) is fetched
        /// again at once, ending below the tip, and proven in full in the same step. Its merged
        /// block is checked again, not fetched again. Nothing is refused and the state never reads
        /// `node_unavailable`.
        #[tokio::test]
        async fn a_tip_reorg_at_the_batch_end_is_fetched_again_at_once() {
            let (f, src, ingest, health) = follower_tracking(TN10, |_| {}, Duration::ZERO, &TN10_PLACED);
            src.reorgs.store(1, SeqCst);
            let n = src.fx.raw().added_chain_block_hashes.len();
            let o = f.step().await;
            assert!(matches!(o, StepOutcome::Applied { added, .. } if added == n), "{o:?}");
            assert_eq!(cursor(&ingest), src.last().0);
            assert_eq!(*src.asked.lock().unwrap(), vec![None, Some(TIP_REORG_CONFIRMATIONS)]);
            let h = health.snapshot();
            assert_ne!(h.state, FollowerState::NodeUnavailable);
            let p = h.chain_proof.unwrap();
            assert_eq!((p.refused_total, p.merged_blocks_total), (0, 1));
            assert_eq!(src.merged_fetches.load(SeqCst), 1, "the merged block is fetched once");
            assert!(src.refused.lock().unwrap().is_empty(), "the node is not blamed");
        }

        /// A tip reorg at the end of a batch that reaches deeper: the chain blocks at least `TIP_REORG_CONFIRMATIONS`
        /// below its end (9 of the mainnet fixture's 10) are proven again at their own end and applied in the same
        /// step, with no second fetch of the window. The chain block cut off comes with the next step.
        #[tokio::test]
        async fn a_tip_reorg_at_the_batch_end_applies_the_blocks_below_it_without_a_fetch() {
            let (f, src, ingest, health) = follower(MAINNET, |_| {});
            {
                let p = f.proof.as_ref().unwrap();
                let mut g = p.lock().unwrap();
                let old = std::mem::replace(&mut *g, ChainProof::new(ChainProofConfig::default(), "mainnet"));
                *g = old.skipping(crate::rpc::proof::skip::LANES);
            }
            src.inside.store(true, SeqCst);
            src.reorgs.store(1, SeqCst);
            let raw = src.fx.raw();
            let blues: Vec<u64> = raw.chain_block_accepted_transactions.iter().map(|b| b.chain_block_header.blue_score).collect();
            let bound = blues.last().unwrap() - TIP_REORG_CONFIRMATIONS;
            let k = blues.iter().rposition(|b| *b <= bound).unwrap() + 1;
            assert_eq!((k, blues.len()), (9, 10), "the fixture's shape");
            let o = f.step().await;
            assert!(matches!(o, StepOutcome::Applied { added, .. } if added == k), "{o:?}");
            assert_eq!(cursor(&ingest), raw.added_chain_block_hashes[k - 1]);
            assert_eq!(*src.asked.lock().unwrap(), vec![None], "one fetch of the window");
            assert_eq!(f.proof_failures.load(SeqCst), 1, "the lane proof at the lost end");
            let h = health.snapshot();
            assert_ne!(h.state, FollowerState::NodeUnavailable);
            assert_eq!(h.chain_proof.unwrap().refused_total, 0);
            assert!(src.refused.lock().unwrap().is_empty(), "the node is not blamed");
        }

        /// Tip reorgs that go on past the fetches of one step: the step gives up for one poll.
        /// Nothing is applied or refused, and the state is `catching_up`, not `node_unavailable`.
        /// Once the chain settles, the next step applies the batch.
        #[tokio::test]
        async fn repeated_tip_reorgs_wait_one_poll_without_blaming_the_node() {
            let (f, src, ingest, health) = follower(TN10, |_| {});
            src.reorgs.store(usize::MAX, SeqCst);
            let o = f.step().await;
            assert!(matches!(&o, StepOutcome::Retry(m) if m.starts_with(TIP_REORG)), "{o:?}");
            assert!(retry_is_routine(
                match &o {
                    StepOutcome::Retry(m) => m,
                    _ => unreachable!(),
                },
                1,
                false
            ));
            assert_eq!(src.asked.lock().unwrap().len(), 1 + TIP_REORG_REFETCHES as usize);
            assert_eq!(cursor(&ingest), src.fx.start, "nothing applied");
            let h = health.snapshot();
            assert_eq!(h.state, FollowerState::CatchingUp);
            assert!(!h.status_line().contains("waiting for the node"), "{}", h.status_line());
            assert_eq!(h.chain_proof.unwrap().refused_total, 0);
            assert!(src.refused.lock().unwrap().is_empty(), "the node is not blamed");

            src.reorgs.store(0, SeqCst);
            let o = f.step().await;
            assert!(matches!(o, StepOutcome::Applied { .. }), "{o:?}");
            assert_eq!(cursor(&ingest), src.last().0);
        }

        /// A lane proof that fails on its own blames the node that served it, not the node
        /// that served the batch.
        #[tokio::test]
        async fn a_bad_proof_blames_the_node_that_served_it() {
            let other = Origin { node: 1, trusted: false, tier: 0 };
            let (f, src, ingest, _health) = follower(TN10, |_| {});
            *src.proof_origin.lock().unwrap() = other;
            src.bad_proofs.store(true, SeqCst);
            let o = f.step().await;
            assert!(matches!(&o, StepOutcome::Retry(m) if m.contains("chain proof refused")), "{o:?}");
            assert_eq!(cursor(&ingest), src.fx.start, "nothing applied");
            assert_eq!(*src.blamed.lock().unwrap(), vec![other], "the proof's server, not the batch's");
            // A batch that its valid proofs contradict blames the batch's node.
            let (f, src, _ingest, _health) = follower(TN10, |r| {
                let b = r.chain_block_accepted_transactions.iter_mut().find(|b| b.accepted_transactions.len() > 1).unwrap();
                b.accepted_transactions.pop();
            });
            *src.proof_origin.lock().unwrap() = other;
            let _ = f.step().await;
            assert_eq!(*src.blamed.lock().unwrap(), vec![Origin::PRIMARY]);
        }

        /// A node that answers every lane proof "not in the selected parent chain" no longer
        /// stalls the follower for ever without blame. After `TIP_REORG_STALL_STEPS` steps over
        /// `TIP_REORG_STALL` it is a failure of the chain authority: `node_unavailable`, and the
        /// source is told (an alarm, another node, a failover).
        #[tokio::test]
        async fn endless_tip_reorgs_count_as_a_failing_authority() {
            let (f, src, ingest, health) = follower(TN10, |_| {});
            src.reorgs.store(usize::MAX, SeqCst);
            for _ in 1..TIP_REORG_STALL_STEPS {
                let o = f.step().await;
                assert!(matches!(&o, StepOutcome::Retry(m) if m.starts_with(TIP_REORG)), "{o:?}");
            }
            // Steps alone are not enough: the stall must last.
            let o = f.step().await;
            assert!(matches!(&o, StepOutcome::Retry(m) if m.starts_with(TIP_REORG)), "{o:?}");
            assert!(src.failing.lock().unwrap().is_empty());
            f.tip_reorgs.lock().unwrap().since = std::time::Instant::now().checked_sub(TIP_REORG_STALL);
            let o = f.step().await;
            assert!(matches!(&o, StepOutcome::Retry(m) if m.contains("claimed a tip reorg")), "{o:?}");
            assert_eq!(health.snapshot().state, FollowerState::NodeUnavailable);
            let told = src.failing.lock().unwrap().clone();
            assert_eq!(told.len(), 1, "the source is told once");
            assert!(told[0].contains("claimed a tip reorg"), "{told:?}");
            assert_eq!(cursor(&ingest), src.fx.start, "nothing applied");
            // The cursor moves: the count begins again.
            src.reorgs.store(0, SeqCst);
            assert!(matches!(f.step().await, StepOutcome::Applied { .. }));
            assert_eq!(f.tip_reorgs.lock().unwrap().steps, 0);
        }
    }
}

#[cfg(test)]
#[path = "pace_tests.rs"]
mod pace_tests;
