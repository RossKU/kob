//! `kob recover`: find the orders of a maker on the node, and optionally cancel them.
//!
//! The orders come from a backup, an export or an indexer view, and the search needs no indexer.
//! `--cancel` cancels the live ones.
//!
//! # What is trusted
//!
//! Only the availability of the node is trusted. Every state is decoded canonically under its
//! pinned template, and its P2SH script is derived here. An order is live only when the node holds
//! an unspent output at exactly that script that carries the covenant id of the order.
//!
//! # The search over amounts
//!
//! A partial fill splices a new `amountLeft` into the script, which gives a new address. Any
//! amount of at least `minFill` base units may have been filled, so the search is not exhaustive.
//! It tries, in this order:
//! - The known states.
//! - The amounts that the maker names with `--amount-left`, taken from an indexer view.
//! - A bounded fallback of `amountLeft - k x minFill`.
//!
//! Ask-side custody is rebuilt from the live state, which owns `amountLeft` base units by the
//! covenant id, and is verified the same way. An order of a template that this build does not pin
//! is `unsupported`.

use std::path::PathBuf;

use kaspa_consensus_core::tx::ScriptPublicKey;
use kob_protocol::artifacts::{token_template_by_hash, TemplateId};
use kob_protocol::build::{build, Action, CancelOrder};
use kob_protocol::json::{hex32, to_hex};
use kob_protocol::state::{AnyState, TokenState};
use kob_protocol::tx::{FeeMode, FeeOptions, OrderUtxo, TokenUtxo, MIN_FEE_RATE};
use kob_protocol::Family;
use serde_json::{json, Value};

use crate::common::{
    amount_is_the_only_mutable_field, amount_left_in, build_funded, decode_state, encode_state, kas, lookup, order_script,
    outpoint_str, parse_amount, script_is_fixed, sign_validate_send, spk_bytes, utxo_of, with_amount_left, write_json, Funding,
    OrderScript, Signer,
};
use crate::inputs::{self, Entry, Rejected};
use crate::token::{default_key, key_option, KeySource};
use crate::wrpc::NodeUtxo;

/// Usage text of `kob recover`.
pub const USAGE: &str = "\
kob recover: find orders on the node from a backup, a recovery / export file or an indexer view, and optionally cancel them

USAGE
  kob recover --from <FILE>... --node ws://HOST:PORT [--network NET] [--maker <PUBKEY>] [--out <report.json>]
              [--amount-left [<COVENANT ID>=]<AMOUNT>]...
              [--cancel (--key-file <PATH> | --key-env <NAME>) [--yes | --dry-run] [--fee-rate N] [--priority-fee] [--out-dir <DIR>]]

INPUT
  --from        repeatable. The web wallet's backup ({\"format\":\"kob-backup\",..}), the indexer recovery / export file
                ({\"version\":1|2,\"orders\":[..]}, `kobd db export-orders`, the web's indexer export), or an
                indexer order view (GET /v1/orders/{id}) or page of views ({\"items\":[..]}). Orders are deduplicated by
                covenant id; every state a file names is a search candidate, nothing in a file is trusted.
  --node        the node: a JSON wRPC endpoint (18110 mainnet, 18210 testnet-10), a Borsh one (ws://HOST:17110, wss://.../borsh) or `resolver`; default $KOB_NODE_WRPC, else the public nodes the Kaspa resolvers name (a pair on two hosts that must agree on what a transaction is planned from)
                (`getUtxosByAddresses` needs --utxoindex; a URL with a password or an API key belongs in $KOB_NODE_WRPC:
                arguments are visible in `ps`)
  --network     network of the files and the addresses: mainnet (default, or the network of a deployment build) or
                testnet-10 (--testnet, --netsuffix=10)
  --maker       only this maker's orders (64-hex x-only pubkey or kaspa address); others are reported `other_maker`
  --amount-left the amount the order has left after partial fills, as an indexer view shows it (`amount_left`):
                base units, or a decimal amount of whole tokens with at most the token's decimals (`1.5` with 8
                decimals = 150000000; a plain integer is base units). Repeatable; `<covenant id>=<amount>` names one
                order, a bare amount applies to every order of the run. It is tried right after the states the files
                name. Needed after a partial fill the fallback below does not reach.

SEARCH
  For each order: its template (pinned by this build), the candidate states and the P2SH address of each; the order is `live` when the node holds an unspent output at that
  exact script carrying the order's covenant id. Candidates, in this order: the last proven state and the given state;
  each with `amountLeft` = the --amount-left hints (and what a fill of the difference writes besides: a Collected
  order's `bought`, a stop-buy's arming, a pair buy's B escrow); each with `amountLeft` = original - k x minFill for k = 1, 2, ...
  (at most 200 candidates in all). A partial fill splices the new `amountLeft` into the script, and any amount of at
  least `minFill` may have been filled, so this search is NOT exhaustive: an order partly filled by another amount is
  reported `not_found` unless you pass its amount with --amount-left. Ask-side kinds: the
  custody (`amountLeft` base units owned by the covenant id) is rebuilt and looked up the same way: `verified`,
  `missing`, or `unknown` (KCC-20 whose state pins no extension commitment). `not_found`: spent, or a state the
  search did not reach (see above; kinds with a stop, an armed band or repeat fields also change other fields).
  `unsupported`: the template is neither pinned by this build nor in its cancel-only table, or the state does not
  decode. An order under a RETIRED template of the cancel-only table (an older contract version) is searched under that
  template's own script, and --cancel cancels it through that template's cancel entry (nothing else is built for it); an
  order of any other template this build does not pin is ended by its maker with the KOB release it was placed with.

OUTPUT
  --out         write the JSON report here (default: stdout); a summary goes to stderr. Each live order carries
                `amount_left` (base units; a bid: its remaining buying power), `scale`, `min_fill` and `found_by`
                (`known state`, `--amount-left` or `fallback search`).

CANCEL
  --cancel      build the maker's cancel of every live order of the key's maker (custody verified when it has one): the
                custody, a Collected order's bought tokens (its bought-custody, verified on the node) and the order's KAS back to
                the maker, one transaction per order. The custody is the one the order's state pins, at any outpoint of its
                script. Strays the node cannot list are not taken and are lost with the order (sweep them with
                `kob sweep --view FILE` first); before it asks, the cancel shows the decoded transaction and its fee.
                The fee comes from the order's released KAS; if that is not enough, the smallest sufficient plain KAS UTXO
                of the maker on the node is added.
  --key-file    the maker's signing key: a file holding the 64-hex secret
  --key-env     ... or the environment variable holding it (default $KOB_KEY); a key that is not the order's maker is
                refused. (`--key` was removed: a key on the
                command line is visible to other users.)
  --yes, -y     sign and submit without asking. Without it, each cancel is described and a terminal asks (type yes);
                without a terminal the cancel is refused (status `refused`, exit 1) and nothing is signed.
  --dry-run     build, sign and engine-validate, write, never submit (excludes --yes)
  --fee-rate    sompi per gram (default 100)
  --allow-high-fee  pay a fee above the ceiling (default: a cancel paying more than 4 times the node's fee estimate on its mass is
                refused: status `refused`, code FEE_ABOVE_CEILING, exit 1)
  --max-fee     the most the cancel may pay in fees, in KAS (default 0.5KAS; no node estimate raises it)
  --priority-fee  also pay for the storage mass (KIP-9), as the web app's \"Pay the priority fee\": a higher fee, worth it only when blocks are
                contended (charged at --fee-rate on the storage-inclusive mass)
  --out-dir     write <covenant id>.cancel.json (the signed transaction and its submitRequest) here
";

/// Most candidate states per order.
pub const MAX_CANDIDATES: usize = 200;

/// Parsed arguments.
#[derive(Debug, Clone)]
pub struct Args {
    /// Input files.
    pub from: Vec<PathBuf>,
    /// Node URL.
    pub node: String,
    /// Network.
    pub network: String,
    /// Maker filter.
    pub maker: Option<[u8; 32]>,
    /// `--amount-left` hints: the covenant id they are for (`None` is every order), and the amount.
    pub amount_left: Vec<(Option<[u8; 32]>, String)>,
    /// Report path.
    pub out: Option<PathBuf>,
    /// Cancel live orders.
    pub cancel: bool,
    /// Key source.
    pub key: Option<KeySource>,
    /// Never submit.
    pub dry_run: bool,
    /// Submit without asking.
    pub yes: bool,
    /// Fee rate.
    pub fee_rate: u64,
    /// The storage-inclusive priority fee instead of the relay floor.
    pub priority_fee: bool,
    /// Where the signed cancels go.
    pub out_dir: Option<PathBuf>,
    /// `--allow-high-fee`: no fee ceiling.
    pub allow_high_fee: bool,
}

/// One `--amount-left` value: `<amount>` or `<covenant id>=<amount>`.
///
/// Only its shape is checked here. The amount is checked against the scale of the order when the
/// order is searched, because a decimal amount needs the decimals of the token.
fn parse_hint(v: &str) -> Result<(Option<[u8; 32]>, String), String> {
    let (cov, amount) = match v.split_once('=') {
        Some((c, a)) => (Some(hex32(c).map_err(|e| format!("--amount-left covenant id: {e}"))?), a),
        None => (None, v),
    };
    let shape_ok = !amount.is_empty()
        && amount.matches('.').count() <= 1
        && amount != "."
        && amount.chars().all(|c| c.is_ascii_digit() || c == '.');
    if !shape_ok {
        return Err(format!("--amount-left must be base units or a decimal amount, got `{amount}`"));
    }
    Ok((cov, amount.to_string()))
}

/// Parse the arguments after `kob recover`.
pub fn parse_args(args: &[String]) -> Result<Args, String> {
    parse_args_with(args, default_key())
}

/// [`parse_args`] with the key that `--cancel` falls back to when none is named (`$KOB_KEY`).
pub fn parse_args_with(args: &[String], fallback_key: Option<KeySource>) -> Result<Args, String> {
    let mut a = Args {
        from: vec![],
        node: String::new(),
        network: String::new(),
        maker: None,
        amount_left: vec![],
        out: None,
        cancel: false,
        key: None,
        dry_run: false,
        yes: false,
        fee_rate: MIN_FEE_RATE,
        priority_fee: false,
        out_dir: None,
        allow_high_fee: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut val = |what: &str| -> Result<String, String> { it.next().cloned().ok_or_else(|| format!("{what} needs a value")) };
        match flag.as_str() {
            "--from" => a.from.push(PathBuf::from(val("--from")?)),
            "--node" => a.node = val("--node")?,
            "--network" => a.network = val("--network")?,
            "--maker" => a.maker = Some(crate::token::parse_pubkey(&val("--maker")?)?),
            "--out" => a.out = Some(PathBuf::from(val("--out")?)),
            "--amount-left" => a.amount_left.push(parse_hint(&val("--amount-left")?)?),
            "--cancel" => a.cancel = true,
            k if crate::token::is_removed_key_flag(k) => return Err(crate::token::KEY_FLAG_REMOVED.into()),
            "--key-file" | "--key-env" => a.key = Some(key_option(flag, &val(flag)?, a.key.is_some())?),
            "--max-fee" => crate::feecap::max_fee_arg(Some(&val("--max-fee")?))?,
            "--allow-high-fee" => a.allow_high_fee = true,
            "--dry-run" => a.dry_run = true,
            "--yes" | "-y" => a.yes = true,
            "--fee-rate" => {
                let v = val("--fee-rate")?;
                a.fee_rate = v.parse().map_err(|_| format!("--fee-rate must be a positive integer, got `{v}`"))?;
            }
            "--priority-fee" => a.priority_fee = true,
            "--out-dir" => a.out_dir = Some(PathBuf::from(val("--out-dir")?)),
            other => return Err(format!("unknown argument `{other}` (see `kob recover --help`)")),
        }
    }
    if a.from.is_empty() {
        return Err("at least one --from file is required".into());
    }
    a.network = crate::common::resolve_network(&a.network)?;
    a.node = crate::wrpc::node_for(Some(std::mem::take(&mut a.node)), &a.network);
    if a.cancel && a.key.is_none() {
        a.key = fallback_key;
    }
    if a.cancel && a.key.is_none() {
        return Err("--cancel needs a key: give --key-file PATH or --key-env NAME, or set the environment variable KOB_KEY".into());
    }
    if !a.cancel && (a.key.is_some() || a.dry_run || a.yes || a.out_dir.is_some() || a.priority_fee || a.allow_high_fee) {
        return Err(
            "--key-file, --key-env, --yes, --dry-run, --priority-fee, --allow-high-fee and --out-dir belong to --cancel".into()
        );
    }
    if a.yes && a.dry_run {
        return Err("--yes and --dry-run exclude each other".into());
    }
    if a.fee_rate < MIN_FEE_RATE {
        return Err(format!("--fee-rate must be at least {MIN_FEE_RATE}"));
    }
    Ok(a)
}

/// A candidate that is a state the files name.
pub const VIA_KNOWN: &str = "known state";
/// A candidate with the amount left (a mode-1 order: the bought amount) the maker gave with `--amount-left`.
pub const VIA_HINT: &str = "--amount-left";
/// A candidate from the bounded fallback `amountLeft - k x minFill`, or `bought = k x minFill` (not exhaustive).
pub const VIA_FALLBACK: &str = "fallback search";

/// One candidate state and its script.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The state.
    pub state: AnyState,
    /// Its P2SH script public key.
    pub spk: ScriptPublicKey,
    /// How the state came to be a candidate (`VIA_*`).
    pub via: &'static str,
}

/// The candidate states of an order: distinct scripts only, at most [`MAX_CANDIDATES`].
///
/// The candidates come in this order:
/// 1. The known states, latest first.
/// 2. Each known state with `amountLeft` set to each of the maker's `hints`, in base units.
/// 3. Each known state with `amountLeft = original - k x minFill`, for k = 1, 2, ... while the
///    result is positive.
///
/// A partial fill splices the new `amountLeft` into the script, and any amount of at least
/// `minFill` may have been filled. The third group is therefore a bounded guess and not
/// exhaustive. A mode-1 order (it keeps what it buys) also splices `bought` with every fill:
/// its hints are tried as `bought` too, and the fallback is `bought = k x minFill`, k = 0, 1, ...
#[cfg(test)]
pub fn candidates(tpl: TemplateId, known: &[AnyState], hints: &[i64]) -> Vec<Candidate> {
    candidates_under(OrderScript::Pinned(tpl), known, hints)
}

/// [`candidates`] under a pinned or a retired template.
///
/// A retired template's orders have their own scripts.
pub fn candidates_under(script: OrderScript, known: &[AnyState], hints: &[i64]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = vec![];
    let push = |s: AnyState, via: &'static str, out: &mut Vec<Candidate>| {
        if out.len() >= MAX_CANDIDATES {
            return;
        }
        if let Ok(spk) = script.spk(&s) {
            if !out.iter().any(|c| c.spk == spk) {
                out.push(Candidate { state: s, spk, via });
            }
        }
    };
    for s in known {
        push(s.clone(), VIA_KNOWN, &mut out);
    }
    for s in known {
        for h in hints {
            if let Some(c) = with_amount_left(s, *h) {
                push(c, VIA_HINT, &mut out);
            }
        }
    }
    // A mode-1 pair sell changes both: amountLeft by the A it sold, bought by the B it received,
    // at least ceil(sold x price / scale(A)) and a few base units more from rounding over several
    // fills (finding R2A-1).
    for s in known {
        for h in hints {
            for b in pair_sell_boughts(s, *h) {
                if let Some(c) = with_amount_left(s, *h).and_then(|c| c.with_bought(b)) {
                    push(c, VIA_HINT, &mut out);
                }
            }
        }
    }
    // A buy that keeps an amount left changes more than it: a mode-1 stop-buy also its bought
    // amount, and its arming fill `armed`; a pair buy its B escrow (finding R3A-1).
    for s in known {
        for h in hints {
            for c in buy_fill_states(s, *h) {
                push(c, VIA_HINT, &mut out);
            }
        }
    }
    // A mode-1 order: the bought amount, as a bid has no amount left and a conditional one both.
    for s in known.iter().filter(|s| s.delivery().is_some_and(|d| d.mode == kob_protocol::state::MODE_ACCUMULATE)) {
        for h in hints {
            if let Some(c) = s.with_bought(*h) {
                push(c, VIA_HINT, &mut out);
            }
        }
        let m = s.min_fill();
        for k in 0..if m > 0 { MAX_CANDIDATES as i64 } else { 0 } {
            if let Some(c) = k.checked_mul(m).and_then(|b| s.with_bought(b)) {
                push(c, VIA_FALLBACK, &mut out);
            }
        }
    }
    for s in known {
        if let Some(n) = s.amount_left() {
            let m = s.min_fill();
            if m > 0 {
                for k in 1..=MAX_CANDIDATES as i64 {
                    let Some(left) = k.checked_mul(m).and_then(|d| n.checked_sub(d)).filter(|a| *a >= 1) else { break };
                    if let Some(c) = with_amount_left(s, left) {
                        push(c, VIA_FALLBACK, &mut out);
                    }
                }
            }
        }
    }
    out
}

/// Rounding units over the fills a mode-1 pair sell's `bought` is searched for, above the least B
/// its sold amount brings.
const PAIR_SELL_ROUNDING: i64 = 8;

/// The `bought` values a mode-1 pair sell `s` can hold once its amount left is `left`: the B the
/// sold A brings at each price a leg can fill at, plus rounding. Empty for any other order.
fn pair_sell_boughts(s: &AnyState, left: i64) -> Vec<i64> {
    let (bought, sold, quotes) = match s {
        AnyState::KobPair(x) if x.is_ask() && x.mode == kob_protocol::state::MODE_ACCUMULATE => {
            let q = [x.price, x.price_end].into_iter().filter(|p| *p > 0).filter_map(|p| x.t_out_min(x.amount_left - left, p));
            (x.bought, x.amount_left - left, q.collect::<Vec<_>>())
        }
        AnyState::KobCondPair(x) if x.is_ask() && x.mode == kob_protocol::state::MODE_ACCUMULATE => {
            let ps = [x.tp_price, x.stop_price, if x.stop_price > 0 { x.stop_worst() } else { 0 }];
            let q = ps.into_iter().filter(|p| *p > 0).filter_map(|p| x.t_out_min(x.amount_left - left, p));
            (x.bought, x.amount_left - left, q.collect::<Vec<_>>())
        }
        _ => return vec![],
    };
    if sold <= 0 {
        return vec![];
    }
    let mut out: Vec<i64> =
        quotes.into_iter().flat_map(|q| (0..=PAIR_SELL_ROUNDING).filter_map(move |j| bought.checked_add(q)?.checked_add(j))).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// The states a buy `s` with an amount left can hold once `left` is left, beyond the amount
/// itself, as its contract writes a fill (finding R3A-1):
/// - a mode-1 `KobCondBid`: `bought + n`, with `armed` as it was or 1 (an unarmed stop leg arms in
///   its own fill; an armed band's origin is a DAA the search cannot know);
/// - a `KobPair` or `KobCondPair` bid: its B escrow `custody - floor(n x p / scale(A))` at each price
///   a leg fills at, plus rounding over several fills, and in mode 1 `bought + n`; a
///   `KobCondPair` with `armed` as it was or 1.
///
/// Empty for any other order. Not exhaustive: a decayed price, a band, a re-arm are not tried.
fn buy_fill_states(s: &AnyState, left: i64) -> Vec<AnyState> {
    use kob_protocol::state::MODE_ACCUMULATE;
    let mut out = vec![];
    match s {
        AnyState::KobCondBid(x) | AnyState::KobCondBidKron(x) if x.mode == MODE_ACCUMULATE => {
            let n = x.amount_left - left;
            let Some(bought) = x.bought.checked_add(n).filter(|_| n > 0 && left >= 1) else { return out };
            for armed in [x.armed, 1] {
                let mut t = s.clone();
                if let AnyState::KobCondBid(y) | AnyState::KobCondBidKron(y) = &mut t {
                    (y.amount_left, y.bought, y.armed) = (left, bought, armed);
                }
                out.push(t);
            }
        }
        AnyState::KobPair(x) if !x.is_ask() => {
            let n = x.amount_left - left;
            if n <= 0 || left < 1 {
                return out;
            }
            let bought = if x.mode == MODE_ACCUMULATE { x.bought.checked_add(n) } else { Some(x.bought) };
            for p in [x.price, x.price_end].into_iter().filter(|p| *p > 0) {
                for custody in escrows_after(x.custody, x.s_out(n, p)) {
                    let mut y = x.clone();
                    (y.amount_left, y.custody) = (left, custody);
                    if let Some(b) = bought {
                        y.bought = b;
                        out.push(AnyState::KobPair(y));
                    }
                }
            }
        }
        AnyState::KobCondPair(x) if !x.is_ask() => {
            let n = x.amount_left - left;
            if n <= 0 || left < 1 {
                return out;
            }
            let bought = if x.mode == MODE_ACCUMULATE { x.bought.checked_add(n) } else { Some(x.bought) };
            let ps = [x.tp_price, x.stop_price, if x.stop_price > 0 { x.stop_worst() } else { 0 }];
            for p in ps.into_iter().filter(|p| *p > 0) {
                for custody in escrows_after(x.custody, x.s_out(n, p)) {
                    for armed in [x.armed, 1] {
                        let mut y = x.clone();
                        (y.amount_left, y.custody, y.armed) = (left, custody, armed);
                        if let Some(b) = bought {
                            y.bought = b;
                            out.push(AnyState::KobCondPair(y));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// A pair bid's escrow after paying `spent` (one fill's rounding down) over one or more fills:
/// each fill rounds down on its own, so up to [`PAIR_SELL_ROUNDING`] base units more stay.
fn escrows_after(custody: i64, spent: Option<i64>) -> Vec<i64> {
    let Some(left) = spent.and_then(|s| custody.checked_sub(s)) else { return vec![] };
    (0..=PAIR_SELL_ROUNDING).filter_map(|j| left.checked_add(j)).filter(|c| *c >= 0 && *c <= custody).collect()
}

/// Custody of a live order.
#[derive(Debug, Clone)]
pub enum Custody {
    /// The kind (or an empty entry) holds no custody.
    None,
    /// Found on the node.
    Verified(NodeUtxo, TokenState),
    /// Not on the node.
    Missing(TokenState),
    /// Cannot be rebuilt.
    Unknown(String),
}

/// A custody a live state implies: its token state, its script and the token covenant id.
pub type CustodyTarget = (TokenState, ScriptPublicKey, [u8; 32]);

/// A custody part of a state: token covenant id, amount, token program template hash, extension.
type CustodyPart = ([u8; 32], i64, [u8; 32], Option<[u8; 32]>);

/// The custody state and script that a live state implies.
///
/// `Ok(None)` means that none is needed. A pair order gives its first custody.
#[cfg(test)]
pub fn custody_target(state: &AnyState, covenant_id: [u8; 32]) -> Result<Option<(TokenState, ScriptPublicKey)>, String> {
    Ok(custody_targets(state, covenant_id)?.into_iter().next().map(|(st, spk, _)| (st, spk)))
}

/// Every custody that a live state holds, in record order, with its state, script and token id.
///
/// A KAS kind has its one custody. A pair order has one custody for each of `AnyState::custodies`,
/// under the program of that token. A sell-first `KobIfdPair` has its A custody, then its B
/// prefund. Each custody's whole state, its extension commitment included, is the one the order's
/// own state pins (`AnyState::custody_ext`), never what an indexer view or a file names: a unit of
/// another class owned by the order is a stray, and a cancel that spent it as the custody would
/// strand the real one for ever (finding R8F3c-1).
pub fn custody_targets(state: &AnyState, covenant_id: [u8; 32]) -> Result<Vec<CustodyTarget>, String> {
    let parts: Vec<CustodyPart> = match state {
        s if s.is_pair() => {
            let t = s.pair_tokens().ok_or("no pair tokens")?;
            s.custodies()
                .into_iter()
                .map(|(tok, amount)| {
                    let tpl = if tok == t.a.cov_id { t.a.tpl_hash } else { t.b.tpl_hash };
                    (tok, amount, tpl, s.custody_ext(tok))
                })
                .collect()
        }
        _ => match state.custody_amount() {
            Some(a) if a > 0 => {
                vec![(
                    state.token_cov_id(),
                    a,
                    state.token_tpl_hash().ok_or("no token program")?,
                    state.custody_ext(state.token_cov_id()),
                )]
            }
            _ => vec![],
        },
    };
    let mut out = vec![];
    for (tok, amount, hash, ext) in parts {
        if amount <= 0 {
            continue;
        }
        let tt = token_template_by_hash(&hash).ok_or_else(|| format!("token program {} is not supported", to_hex(&hash)))?;
        let ext = match tt.family {
            Family::Kron => [0; 32],
            Family::Kcc20 => ext.ok_or("unknown (the order's state pins no extension commitment)")?,
        };
        let st = TokenState::custody(tt.family, amount, covenant_id, ext);
        let spk = st.spk_with(tt);
        out.push((st, spk, tok));
    }
    Ok(out)
}

/// The state with its token named, as the custody lookups and the builders read it.
///
/// An unbound curve (created in its token's genesis, `tokenCovId` zero) names no token: it takes
/// its custody's. That custody is the output of the curve's own transaction (its genesis) that the
/// view names, as its amend, first fill and cancel take it (`current` is the curve's outpoint
/// transaction, which an unbound curve never leaves). Any other state is returned as it is.
pub fn named_state(
    state: &AnyState,
    current: Option<[u8; 32]>,
    custody: Option<&crate::inputs::TokenView>,
) -> Result<AnyState, String> {
    match state {
        AnyState::KobCurveAsk(c) if c.is_unbound() => {
            let k = custody.ok_or("the view names no custody for this unbound curve (its token is its custody's)")?;
            if current != Some(k.txid) {
                return Err(
                    "the view's custody of this unbound curve is not an output of the curve's own transaction (its token's genesis)"
                        .into(),
                );
            }
            Ok(AnyState::KobCurveAsk(kob_protocol::state::CurveAskState { token_cov_id: k.token, ..c.clone() }))
        }
        s => Ok(s.clone()),
    }
}

/// Status of one order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Unspent on the node.
    Live,
    /// Not found.
    NotFound,
    /// Template or state not usable.
    Unsupported,
    /// Filtered out by `--maker`.
    OtherMaker,
}

impl Status {
    /// Report label.
    pub fn label(&self) -> &'static str {
        match self {
            Status::Live => "live",
            Status::NotFound => "not_found",
            Status::Unsupported => "unsupported",
            Status::OtherMaker => "other_maker",
        }
    }
}

/// What the search found for one order.
#[derive(Debug, Clone)]
pub struct Found {
    /// The merged entry.
    pub entry: Entry,
    /// The order kind of its template, if this build pins it or keeps it in its cancel-only table.
    pub tpl: Option<TemplateId>,
    /// The template: pinned, or retired (cancel only).
    pub script: Option<OrderScript>,
    /// Status.
    pub status: Status,
    /// Explanation.
    pub note: String,
    /// The decoded known state (first that decodes).
    pub known: Option<AnyState>,
    /// Candidates searched.
    pub searched: usize,
    /// Live UTXO and its state.
    pub live: Option<(NodeUtxo, AnyState)>,
    /// How the live state was found (`VIA_*`).
    pub via: Option<&'static str>,
    /// Custody of a live order (a pair order: its first custody).
    pub custody: Custody,
    /// A pair order's second custody, the B prefund of a sell-first `KobIfdPair`.
    ///
    /// It is `Custody::None` for every other order.
    pub prefund: Custody,
    /// A mode-1 order's bought-custody (`bought > 0`), looked up from its state. `Custody::None`
    /// for every other order.
    pub bought: Custody,
    /// Further UTXOs of exactly a custody's (or the bought-custody's) state, owned by the order: twins that a
    /// cancel takes along as strays, since nothing can spend them once the order's covenant id has ended.
    pub twins: Vec<TokenUtxo>,
    /// The cancel outcome (`--cancel`).
    pub cancel: Option<Value>,
}

/// The `--amount-left` hints that apply to the order `covenant_id`.
///
/// They are parsed with the `scale` of the order, because a decimal amount needs it. The ones that
/// do not parse are returned as notes.
fn hints_for(hints: &[(Option<[u8; 32]>, String)], covenant_id: [u8; 32], scale: Option<i64>) -> (Vec<i64>, String) {
    let mut amounts = vec![];
    let mut notes = String::new();
    for (_, text) in hints.iter().filter(|(c, _)| c.is_none_or(|c| c == covenant_id)) {
        match parse_amount(text, scale) {
            Ok(n) => amounts.push(n),
            Err(e) => notes += &format!("--amount-left ignored: {e}; "),
        }
    }
    (amounts, notes)
}

fn prepare(e: Entry, maker: Option<[u8; 32]>, hints: &[(Option<[u8; 32]>, String)]) -> (Found, Vec<Candidate>) {
    let mut f = Found {
        entry: e.clone(),
        tpl: order_script(&e.template_hash).map(|s| s.kind()),
        script: order_script(&e.template_hash),
        status: Status::Unsupported,
        note: String::new(),
        known: None,
        searched: 0,
        live: None,
        via: None,
        custody: Custody::None,
        prefund: Custody::None,
        bought: Custody::None,
        twins: vec![],
        cancel: None,
    };
    let (Some(tpl), Some(script)) = (f.tpl, f.script) else {
        f.note = "template is neither pinned by this build nor in its cancel-only table".into();
        return (f, vec![]);
    };
    let mut known: Vec<AnyState> = vec![];
    let mut errors = vec![];
    for s in &e.spans {
        match decode_state(tpl, s) {
            Ok(st) => known.push(st),
            Err(err) => errors.push(err),
        }
    }
    let Some(first) = known.first().cloned() else {
        f.note = if errors.is_empty() {
            "the file names no proven state of this order".into()
        } else {
            format!("state does not decode: {}", errors.join("; "))
        };
        return (f, vec![]);
    };
    // Every known state must be the same order: kind, maker and token.
    known.retain(|s| s.template_id() == first.template_id() && s.maker() == first.maker() && s.token_cov_id() == first.token_cov_id());
    // An unbound curve's first fill writes its token (its custody's covenant id) into the state.
    // With the token the file names, its bound states come first: they are the later ones.
    if let Some(t) = e.token {
        let bound: Vec<AnyState> = known
            .iter()
            .filter_map(|s| match s {
                AnyState::KobCurveAsk(c) if c.is_unbound() => {
                    Some(AnyState::KobCurveAsk(kob_protocol::state::CurveAskState { token_cov_id: t, ..c.clone() }))
                }
                _ => None,
            })
            .collect();
        known.splice(0..0, bound);
    }
    f.known = Some(first.clone());
    if let Some(k) = &e.claimed_kind {
        if k != first.template_id().name() {
            f.note = format!("the file says {k}, the template says {}; ", first.template_id().name());
        }
    }
    if let Some(m) = e.claimed_maker.filter(|m| *m != first.maker()) {
        f.note += &format!("the file names maker {}, the state {}; ", to_hex(&m), to_hex(&first.maker()));
    }
    if maker.is_some_and(|m| m != first.maker()) {
        f.status = Status::OtherMaker;
        f.note += "another maker's order (--maker)";
        return (f, vec![]);
    }
    let (amounts, notes) = hints_for(hints, e.covenant_id, Some(first.scale()));
    f.note += &notes;
    let c = candidates_under(script, &known, &amounts);
    f.searched = c.len();
    f.status = Status::NotFound;
    (f, c)
}

/// Why nothing was found, and how far the search could see.
///
/// The wording follows what the script of the kind can change.
fn not_found_note(known: Option<&AnyState>, searched: usize) -> String {
    match known {
        Some(k) if script_is_fixed(k) => format!("spent: no unspent output at the order's script ({searched} candidate)"),
        Some(a) if amount_is_the_only_mutable_field(a.template_id()) => format!(
            "spent, or partly filled to an amount the search did not reach ({searched} candidates: the known states, the --amount-left hints, then amountLeft - k x minFill; that search is not exhaustive: pass the order's amount left from an indexer view with --amount-left)"
        ),
        _ => format!(
            "spent, or a state the search did not reach ({searched} candidates over the amount left and the bought amount; a moved stop, an armed band or repeat fields change the script too)"
        ),
    }
}

/// Search every entry on the node, in two rounds.
///
/// The first round looks for the order scripts and the second for the custody scripts of the live
/// orders. `hints` are the `--amount-left` values.
pub fn search(
    entries: Vec<Entry>,
    maker: Option<[u8; 32]>,
    hints: &[(Option<[u8; 32]>, String)],
    node: &str,
    network: &str,
) -> Result<Vec<Found>, String> {
    let prepared: Vec<(Found, Vec<Candidate>)> = entries.into_iter().map(|e| prepare(e, maker, hints)).collect();
    let spks: Vec<ScriptPublicKey> = prepared.iter().flat_map(|(_, c)| c.iter().map(|c| c.spk.clone())).collect();
    let at = lookup(node, network, &spks)?;
    let mut found = vec![];
    for (mut f, cands) in prepared {
        if f.status == Status::NotFound {
            let hit = cands.iter().find_map(|c| {
                at.get(&spk_bytes(&c.spk))
                    .and_then(|v| v.iter().find(|u| u.covenant_id == Some(f.entry.covenant_id)))
                    .map(|u| (u.clone(), c.state.clone(), c.via))
            });
            match hit {
                Some((u, state, via)) => {
                    f.status = Status::Live;
                    f.live = Some((u, state));
                    f.via = Some(via);
                }
                None => f.note += &not_found_note(f.known.as_ref(), f.searched),
            }
        }
        found.push(f);
    }
    // Custodies of the live token-holding orders. A pair order has one per token it holds.
    let mut targets: Vec<Vec<CustodyTarget>> = vec![];
    for f in found.iter_mut() {
        let t = match &f.live {
            Some((_, st)) => match custody_targets(st, f.entry.covenant_id) {
                Ok(t) => t,
                Err(e) => {
                    f.custody = Custody::Unknown(e);
                    vec![]
                }
            },
            None => vec![],
        };
        targets.push(t);
    }
    // A mode-1 order's bought-custody, from its state: a cancel must move it (finding R3A-1).
    let mut boughts: Vec<Option<CustodyTarget>> = vec![];
    for f in found.iter_mut() {
        let b = match &f.live {
            Some((_, st)) => match crate::trade::data::bought_target(st, f.entry.covenant_id) {
                Ok(b) => b,
                Err(e) => {
                    f.bought = Custody::Unknown(e);
                    None
                }
            },
            None => None,
        };
        boughts.push(b);
    }
    let spks: Vec<ScriptPublicKey> = targets.iter().flatten().chain(boughts.iter().flatten()).map(|(_, s, _)| s.clone()).collect();
    let at = if spks.is_empty() { Default::default() } else { lookup(node, network, &spks)? };
    for (f, b) in found.iter_mut().zip(boughts) {
        if let Some((st, spk, token)) = b {
            let all: Vec<crate::wrpc::NodeUtxo> = at
                .get(&spk_bytes(&spk))
                .map(|v| v.iter().filter(|u| u.covenant_id == Some(token)).cloned().collect())
                .unwrap_or_default();
            f.twins.extend(all.iter().skip(1).map(|u| TokenUtxo { utxo: utxo_of(u), state: st.clone() }));
            let hit = all.into_iter().next();
            f.bought = match hit {
                Some(u) => Custody::Verified(u, st),
                None => Custody::Missing(st),
            };
        }
    }
    for (f, t) in found.iter_mut().zip(targets) {
        // An unbound curve names no token: its custody is the output of its own transaction (its
        // token's genesis) at the custody script, and its token is that output's covenant id.
        let unbound_in = match &f.live {
            Some((u, AnyState::KobCurveAsk(c))) if c.is_unbound() => Some(u.txid),
            _ => None,
        };
        for (k, (st, spk, token)) in t.into_iter().enumerate() {
            let mine = |u: &&crate::wrpc::NodeUtxo| match unbound_in {
                Some(txid) => u.txid == txid && u.covenant_id.is_some(),
                None => u.covenant_id == Some(token),
            };
            let all: Vec<crate::wrpc::NodeUtxo> =
                at.get(&spk_bytes(&spk)).map(|v| v.iter().filter(mine).cloned().collect()).unwrap_or_default();
            // any UTXO at the script is exactly the custody's state: the first is the custody, the rest leave with it
            f.twins.extend(all.iter().skip(1).map(|u| TokenUtxo { utxo: utxo_of(u), state: st.clone() }));
            let hit = all.into_iter().next();
            let c = match hit {
                Some(u) => Custody::Verified(u, st),
                None => Custody::Missing(st),
            };
            if k == 0 {
                f.custody = c;
            } else {
                f.prefund = c;
            }
        }
    }
    Ok(found)
}

fn custody_json(c: &Custody) -> Value {
    match c {
        Custody::None => json!({"status": "none"}),
        Custody::Verified(u, st) => json!({
            "status": "verified",
            "outpoint": outpoint_str(&u.txid, u.index),
            "amount": st.amount().to_string(),
            "value": u.amount.to_string(),
        }),
        Custody::Missing(st) => json!({"status": "missing", "amount": st.amount().to_string()}),
        Custody::Unknown(why) => json!({"status": "unknown", "reason": why}),
    }
}

/// The report entry of one order.
pub fn order_json(f: &Found) -> Value {
    let state = f.live.as_ref().map(|(_, s)| s).or(f.known.as_ref());
    let mut v = json!({
        "covenant_id": to_hex(&f.entry.covenant_id),
        "kind": state.map(|s| s.template_id().name()),
        "template": f.script.map(|s| s.describe()),
        "template_hash": to_hex(&f.entry.template_hash),
        "maker": state.map(|s| to_hex(&s.maker())),
        "status": f.status.label(),
        "note": f.note,
        "source": f.entry.source,
        "candidates": f.searched,
    });
    if let Some((u, s)) = &f.live {
        v["outpoint"] = json!(outpoint_str(&u.txid, u.index));
        v["value"] = json!(u.amount.to_string());
        v["utxo_daa"] = json!(u.daa.to_string());
        v["state"] = json!(f.tpl.and_then(|t| encode_state(t, s).ok()).map(|b| to_hex(&b)));
        // Base-unit quantities are strings, like every other 64-bit value of the report.
        v["amount_left"] = json!(amount_left_in(s, u.amount).map(|a| a.to_string()));
        v["scale"] = json!(s.scale().to_string());
        v["min_fill"] = json!(s.min_fill().to_string());
        v["found_by"] = json!(f.via);
        v["custody"] = custody_json(&f.custody);
        if !matches!(f.prefund, Custody::None) {
            v["prefund"] = custody_json(&f.prefund);
        }
        if !matches!(f.bought, Custody::None) {
            v["bought"] = custody_json(&f.bought);
        }
    }
    if let Some(c) = &f.cancel {
        v["cancel"] = c.clone();
    }
    v
}

/// The whole report.
pub fn report_json(a: &Args, found: &[Found], rejected: &[Rejected]) -> Value {
    let count = |s: Status| found.iter().filter(|f| f.status == s).count();
    json!({
        "network": a.network,
        "node": crate::wrpc::shown(&a.node),
        "orders": found.iter().map(order_json).collect::<Vec<_>>(),
        "rejected": rejected.iter().map(|r| json!({"source": r.source, "reason": r.reason})).collect::<Vec<_>>(),
        "summary": {
            "live": count(Status::Live),
            "not_found": count(Status::NotFound),
            "unsupported": count(Status::Unsupported),
            "other_maker": count(Status::OtherMaker),
            "rejected": rejected.len(),
        },
    })
}

/// Cancel one live order of the maker: build, sign, validate, write and, if not a dry run, submit.
fn cancel_one(f: &Found, signer: &Signer, a: &Args) -> Result<Value, String> {
    let (u, state) = f.live.as_ref().ok_or("not live")?;
    let maker = state.maker();
    if maker != signer.pubkey {
        return Err(format!("the key is not this order's maker ({})", to_hex(&maker)));
    }
    let custody = match &f.custody {
        Custody::None => None,
        Custody::Verified(c, st) => Some(TokenUtxo { utxo: utxo_of(c), state: st.clone() }),
        Custody::Missing(_) => return Err("the node shows no custody of the state this order pins; nothing was built".into()),
        Custody::Unknown(why) => return Err(format!("custody {why}: not cancelled")),
    };
    // The B prefund of a sell-first pair entry, which is its second custody.
    let prefund = match &f.prefund {
        Custody::None => None,
        Custody::Verified(c, st) => Some(TokenUtxo { utxo: utxo_of(c), state: st.clone() }),
        Custody::Missing(_) => return Err("the B prefund custody was not found on the node: not cancelled".into()),
        Custody::Unknown(why) => return Err(format!("prefund custody {why}: not cancelled")),
    };
    // A collected order's bought tokens go to the maker with the cancel (finding R3A-1).
    let bought: Vec<TokenUtxo> = match &f.bought {
        Custody::None => vec![],
        Custody::Verified(c, st) => vec![TokenUtxo { utxo: utxo_of(c), state: st.clone() }],
        Custody::Missing(_) => return Err("the bought-custody was not found on the node: not cancelled".into()),
        Custody::Unknown(why) => return Err(format!("bought-custody {why}: not cancelled")),
    };
    // Twins within the token inputs one transaction takes, as `kob cancel` caps them; the rest stay with the
    // ended covenant id and are said, so that nothing an outsider sends stops a node-only cancel.
    let (twins, twins_left) = cap_twins(
        state,
        &[custody.as_ref(), prefund.as_ref()].into_iter().flatten().chain(bought.iter()).cloned().collect::<Vec<_>>(),
        &f.twins,
    );
    let utxo = utxo_of(u);
    let fee = FeeOptions { fee_rate: Some(a.fee_rate), fee_mode: if a.priority_fee { FeeMode::Priority } else { FeeMode::Relay } };
    let (built, funding) = build_funded(true, &a.node, &a.network, &maker, |funding| {
        build(&Action::CancelOrder(CancelOrder {
            retired: f.script.and_then(|s| s.retired()),
            order: OrderUtxo { utxo: utxo.clone(), state: state.clone() },
            custody: custody.clone(),
            prefund: prefund.clone(),
            // every UTXO of exactly a custody's state goes back with it: nothing spends it once the id has ended
            strays: bought.iter().chain(twins.iter()).cloned().collect(),
            foreign: vec![],
            tokens: vec![],
            funding,
            change: None,
            replace: None,
            lock_time: 0,
            records: vec![],
            fee: fee.clone(),
        }))
    })?;
    let cov = to_hex(&f.entry.covenant_id);
    // The fee ceiling, as for every sending command.
    if let Some(m) = crate::feecap::Ceiling::read(&a.node, a.allow_high_fee).violation_of(&built) {
        return Ok(json!({"status": "refused", "code": crate::feecap::CODE, "reason": m}));
    }
    let info = json!({"action": "cancel", "covenant_id": cov, "kind": state.template_id().name()});
    if !a.dry_run {
        // The same rule as every other submitting command: `--yes`, or a terminal asks, else
        // nothing is signed.
        if crate::trade::opts::would_ask(a.yes) {
            // what is signed, decoded as every other signing command shows it, with its fee
            let units = crate::trade::show::Units::new();
            for l in crate::trade::show::lines(&crate::trade::show::decode(&built, &signer.pubkey, &units), &units, &built.tx.id) {
                eprintln!("  {l}");
            }
            eprintln!(
                "cancel {cov} ({}): ends the order; returns its custody and its KAS to the maker; fee paid by {}",
                state.template_id().name(),
                match &funding {
                    Funding::Own => "the order's own KAS".to_string(),
                    Funding::Key(k) => format!("the maker's UTXO {}", outpoint_str(&k.utxo.transaction_id, k.utxo.index)),
                }
            );
            // the node cannot list strays by script, so the ones it does not know of end with the order
            if twins_left > 0 {
                eprintln!("  note: {twins_left} UTXO(s) of exactly a custody's state are more than one transaction takes: they stay owned by the ended covenant id and are lost");
            }
            eprintln!("  note: tokens sent to this order that the node cannot list (strays) stay owned by the ended covenant id and are lost: if an indexer lists them, `kob sweep --view FILE` first");
        }
        if let Err(e) = crate::trade::opts::confirm_with(a.yes, &a.network, &format!("the cancel of {cov}")) {
            return Ok(json!({"status": "refused", "reason": e}));
        }
    }
    let sent =
        sign_validate_send(&built, signer, a.out_dir.as_deref(), &format!("{cov}.cancel.json"), info, a.dry_run, &a.node, &a.network)?;
    Ok(json!({
        "status": if sent.submitted.is_some() { "submitted" } else { "signed" },
        "txid": sent.txid,
        "fee": sent.fee.to_string(),
        "funding": match funding {
            Funding::Own => json!("order"),
            Funding::Key(k) => json!(outpoint_str(&k.utxo.transaction_id, k.utxo.index)),
        },
        "file": sent.file.map(|p| p.display().to_string()),
        "engine_validated": true,
        "twins_left": twins_left,
    }))
}

/// The custody twins a cancel takes: per token, at most the program's token inputs of one transaction (for the order's
/// own family also its cap) less the custodies of that token; the count left is returned.
fn cap_twins(state: &AnyState, held: &[TokenUtxo], twins: &[TokenUtxo]) -> (Vec<TokenUtxo>, usize) {
    let cap = |token: [u8; 32]| -> usize {
        let hash = match state.pair_tokens() {
            Some(t) if token == t.b.cov_id => t.b.tpl_hash,
            Some(t) => t.a.tpl_hash,
            None => state.token_tpl_hash().unwrap_or_default(),
        };
        let slots = token_template_by_hash(&hash).map(|tt| tt.slots.0.min(tt.family.max_tok_in())).unwrap_or(usize::MAX);
        slots.saturating_sub(held.iter().filter(|h| h.utxo.covenant_id == Some(token)).count())
    };
    let mut out: Vec<TokenUtxo> = vec![];
    let mut left = 0;
    for t in twins {
        let token = t.utxo.covenant_id.unwrap_or_default();
        if out.iter().filter(|o| o.utxo.covenant_id == Some(token)).count() < cap(token) {
            out.push(t.clone());
        } else {
            left += 1;
        }
    }
    (out, left)
}

/// Run the search and the cancels.
///
/// Returns the report and whether every attempted cancel succeeded.
pub fn execute(a: &Args) -> Result<(Value, bool), String> {
    let mut entries = vec![];
    let mut rejected = vec![];
    for path in &a.from {
        let p = inputs::read_file(path, &a.network)?;
        entries.extend(p.entries);
        entries.extend(p.views.iter().map(|v| v.entry()));
        rejected.extend(p.rejected);
    }
    let (entries, notes) = inputs::merge(entries);
    rejected.extend(notes);
    let mut found = search(entries, a.maker, &a.amount_left, &a.node, &a.network)?;
    let mut ok = true;
    if a.cancel {
        let signer = Signer::load(a.key.as_ref().expect("checked"))?;
        for f in found.iter_mut() {
            if f.status != Status::Live {
                continue;
            }
            if f.live.as_ref().is_some_and(|(_, s)| s.maker() != signer.pubkey) {
                f.cancel = Some(json!({"status": "skipped", "reason": "another maker's order (not the key's)"}));
                continue;
            }
            f.cancel = Some(match cancel_one(f, &signer, a) {
                Ok(v) => {
                    if v["status"] == "refused" {
                        ok = false;
                    }
                    v
                }
                Err(e) => {
                    ok = false;
                    json!({"status": "failed", "reason": e})
                }
            });
        }
    }
    Ok((report_json(a, &found, &rejected), ok))
}

fn summary(report: &Value, a: &Args) {
    for o in report["orders"].as_array().into_iter().flatten() {
        let mut line = format!(
            "{:<11} {} {} ({})",
            o["status"].as_str().unwrap_or(""),
            o["covenant_id"].as_str().unwrap_or(""),
            o["kind"].as_str().unwrap_or("?"),
            o["template"].as_str().unwrap_or("template neither pinned by this build nor in its cancel-only table")
        );
        if let Some(op) = o["outpoint"].as_str() {
            let v = o["value"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
            line += &format!(" at {op}, {} KAS, custody {}", kas(v), o["custody"]["status"].as_str().unwrap_or("?"));
        }
        if let Some(n) = o["note"].as_str().filter(|n| !n.is_empty()) {
            line += &format!(": {n}");
        }
        eprintln!("{line}");
        if let Some(c) = o.get("cancel") {
            eprintln!(
                "  cancel {} {}{}",
                c["status"].as_str().unwrap_or(""),
                c["txid"].as_str().unwrap_or(""),
                c["reason"].as_str().map(|r| format!(": {r}")).unwrap_or_default()
            );
        }
    }
    for r in report["rejected"].as_array().into_iter().flatten() {
        eprintln!(
            "rejected    {}: {}",
            crate::text::clean_long(r["source"].as_str().unwrap_or(""), 400),
            crate::text::clean_long(r["reason"].as_str().unwrap_or(""), 400)
        );
    }
    let s = &report["summary"];
    eprintln!(
        "{} live, {} not found, {} unsupported, {} other maker, {} rejected",
        s["live"], s["not_found"], s["unsupported"], s["other_maker"], s["rejected"]
    );
    if a.cancel {
        eprintln!(
            "strays, if any, are not swept: use `kob sweep` (or `kob cancel`) first{}",
            if a.dry_run { "; dry run: nothing submitted" } else { "" }
        );
    }
}

/// Run `kob recover`; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    if let Some(code) = crate::help::help_or_usage(args, &[USAGE], false) {
        return code;
    }
    let a = match parse_args(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    match execute(&a) {
        Ok((report, ok)) => {
            summary(&report, &a);
            match &a.out {
                Some(p) => {
                    if let Err(e) = write_json(p, &report) {
                        eprintln!("error: {e}");
                        return 1;
                    }
                }
                None => println!("{}", crate::text::json(&report)),
            }
            if ok {
                0
            } else {
                1
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
