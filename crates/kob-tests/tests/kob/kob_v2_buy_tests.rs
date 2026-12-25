//! Buy-side tests of the KOB protocol v2.2 orders, run against the reference KCC-20 in rusty-kaspa
//! v2.1.0's TxScriptEngine.
//!
//! Covered orders:
//! - KobCondBid: buy-stop, buy-stop-limit, trailing buy and OCO.
//! - KobIfdAsk: sell-first IFD/IFO entry with partial fills, each creating a fresh KobCondBid exit.
//!
//! Both are triggered by a plain KobAsk / KobBid fill in the same transaction (touch, v2.6). Every
//! order executes at its own all-in limit or better. The helpers are copied from kob_v2_tests.rs.
//!
//! Run: cargo test --release -p kob-tests --test kob_v2_buy_tests -- --nocapture --test-threads=1
#![allow(dead_code)]

#[path = "../common/mod.rs"]
mod common;

use std::collections::BTreeMap;

use kaspa_consensus_core::hashing::covenant_id::covenant_id;
use kaspa_consensus_core::hashing::sighash::{calc_schnorr_signature_hash, SigHashReusedValuesUnsync};
use kaspa_consensus_core::hashing::sighash_type::SigHashType;
use kaspa_consensus_core::mass::{transaction_estimated_serialized_size, MassCalculator};
use kaspa_consensus_core::tx::{
    CovenantBinding, MutableTransaction, PopulatedTransaction, ScriptPublicKey, Transaction, TransactionId, TransactionInput,
    TransactionOutpoint, TransactionOutput, UtxoEntry,
};
use kaspa_consensus_core::Hash;
use kaspa_txscript::caches::Cache;
use kaspa_txscript::covenants::CovenantsContext;
use kaspa_txscript::opcodes::codes::{OpCheckSig, OpData32, OpTrue};
use kaspa_txscript::{pay_to_script_hash_script, EngineCtx, EngineFlags, TxScriptEngine};
use kaspa_txscript_errors::TxScriptError;
use kob_protocol::state::{quote_of, Round};
use rand::{thread_rng, RngCore};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use silverscript_abi::{ArtifactValue, SilAbiArtifact};
use silverscript_lang::compiler::CompileOptions;

use common::{
    bytecode, compile_contract, compiled_template_parts_and_hash, encode_entry_sig_script, push_redeem_script, state_layout,
};

const KAS: i64 = 100_000_000;
const TOKEN_COV: Hash = Hash::from_bytes([0x70; 32]);
const OTHER_COV: Hash = Hash::from_bytes([0x71; 32]);
const FAKE_COV: Hash = Hash::from_bytes([0x66; 32]);
const EXT: [u8; 32] = [0xee; 32];
const SCHEME_P2PK: u8 = 0x00;
const SCHEME_COVID: u8 = 0x04;
const SIGOP_SCRIPT_UNITS: u64 = 100_000;
const FREE_UNITS: u64 = 9_999;
const UNITS_PER_BUDGET: u64 = 10_000;
const MIN_FEE_PER_GRAM: u64 = 100;

const CARRIER: i64 = 10 * KAS;
const DC: i64 = 10 * KAS; // bid delivery carrier
const SCALE: i64 = 1_000; // base units of a whole token (10^3, a 3-decimal token): the price denominator
const UNIT: i64 = SCALE; // alias: base units in one whole token (the evidence `unit` field is a per-order scale)
const WHOLE: i64 = SCALE; // base units in one whole token
const DEFAULT_MIN_FILL: i64 = WHOLE; // the default smallest fill: one whole token
const TIP: i64 = 100_000; // default priority tip, sompi per whole token (0.001 KAS)
const EXPIRY: i64 = 400_000_000;
const NO_EXPIRY: i64 = 499_999_999_999;
const REFUND_TIP: i64 = 3_000_000;
const MAX_IDLE: i64 = 77_760_000;
const NOW: u64 = 1_000_000; // lockTime of fills (DAA type)
const NET_FEE: i64 = KAS / 10;
/// How far above its start price a rising evidence bid may climb (its cap): small enough that the evidence bid's terminal fill
/// leaves less than REFUND_MIN beyond its delivery carrier (the evidence fill then needs no refund output).
const EV_RISE: i64 = 1_000_000;
/// The smallest remainder (beyond the delivery carrier) a terminal bid fill returns to the maker in its own output.
const REFUND_MIN: i64 = KAS;

fn src(name: &str) -> String {
    common::contract_source(name)
}
fn keypair() -> Keypair {
    let secp = Secp256k1::new();
    let mut rng = thread_rng();
    let mut sk = [0u8; 32];
    loop {
        rng.fill_bytes(&mut sk);
        if let Ok(s) = SecretKey::from_slice(&sk) {
            return Keypair::from_secret_key(&secp, &s);
        }
    }
}
fn pk(kp: &Keypair) -> [u8; 32] {
    kp.x_only_public_key().0.serialize()
}
fn p2pk_spk(pk: &[u8; 32]) -> ScriptPublicKey {
    let mut s = vec![OpData32];
    s.extend_from_slice(pk);
    s.push(OpCheckSig);
    ScriptPublicKey::new(0, s.into())
}
fn cov(b: u8) -> Hash {
    Hash::from_bytes([b; 32])
}
fn bytes(v: &[u8]) -> ArtifactValue {
    v.to_vec().into()
}
fn int(v: i64) -> ArtifactValue {
    ArtifactValue::Int(v)
}

// ---------------------------------------------------------------- economics (mirrors the contracts)

/// Quote value (base units `n`, rate per whole token) rounded UP (maker receives), mirroring every covenant's quoteOf
/// and cross-checked against kob_protocol::state::quote_of.
fn q_up(n: i64, rate: i64) -> i64 {
    let v = quote_up(n, rate);
    assert_eq!(Some(v), quote_of(n, rate, SCALE, Round::Up), "q_up mismatch kob_protocol");
    v
}
/// Quote value rounded DOWN (maker pays).
fn q_dn(n: i64, rate: i64) -> i64 {
    let v = quote_dn(n, rate);
    assert_eq!(Some(v), quote_of(n, rate, SCALE, Round::Down), "q_dn mismatch kob_protocol");
    v
}
/// The covenant split formula, c = scale - 1 (ceil).
fn quote_up(n: i64, rate: i64) -> i64 {
    let (q, m) = (n / SCALE, n % SCALE);
    q * rate + m * (rate / SCALE) + (m * (rate % SCALE) + SCALE - 1) / SCALE
}
/// The covenant split formula, c = 0 (floor).
fn quote_dn(n: i64, rate: i64) -> i64 {
    let (q, m) = (n / SCALE, n % SCALE);
    q * rate + m * (rate / SCALE) + (m * (rate % SCALE)) / SCALE
}
/// All-in minimum an ask (quote `p`, tip `tip`) receives for `n` WHOLE tokens (= ceil of n*WHOLE base units).
fn ask_all_in(n: i64, p: i64, tip: i64) -> i64 {
    n * (p - tip)
}
/// All-in maximum a bid (quote `p`, tip `tip`) pays for `n` WHOLE tokens (= floor of n*WHOLE base units).
fn bid_all_in(n: i64, p: i64, tip: i64) -> i64 {
    n * (p + tip)
}
/// Decayed ask / rising bid quote at time t (slope per 1000 DAA from activeFrom).
fn decay_down(start: i64, end: i64, slope: i64, from: i64, t: i64) -> i64 {
    (start - slope * ((t - from) / 1000)).max(end)
}
fn rise_up(start: i64, end: i64, slope: i64, from: i64, t: i64) -> i64 {
    (start + slope * ((t - from) / 1000)).min(end)
}
/// Stop-leg price of a conditional sell (band below the stop).
fn stop_leg(stop: i64, slip_bps: i64) -> i64 {
    stop - stop * slip_bps / 10_000
}

// ---------------------------------------------------------------- order parameters

#[derive(Clone)]
struct AskP {
    maker: [u8; 32],
    price: i64,
    tip: i64,
    tif: i64,
    active_from: i64,
    expiry: i64,
    interval: i64,
    max_fill: i64,
    slope: i64,
    price_end: i64,
    decay_step: i64,
    qty: i64,
    /// token covenant id and unit (the evidence tests quote another token or unit)
    token: Hash,
    unit: i64,
}
impl AskP {
    fn new(maker: [u8; 32], price: i64) -> Self {
        AskP {
            maker,
            price,
            tip: TIP,
            tif: 0,
            active_from: 0,
            expiry: EXPIRY,
            interval: 0,
            max_fill: 0,
            slope: 0,
            price_end: 0,
            decay_step: 0,
            qty: 10,
            token: TOKEN_COV,
            unit: UNIT,
        }
    }
}
#[derive(Clone)]
struct BidP {
    maker: [u8; 32],
    price: i64,
    tip: i64,
    tif: i64,
    active_from: i64,
    expiry: i64,
    interval: i64,
    max_fill: i64,
    slope: i64,
    price_end: i64,
    decay_step: i64,
    token: Hash,
    unit: i64,
}
impl BidP {
    fn new(maker: [u8; 32], price: i64) -> Self {
        BidP {
            maker,
            price,
            tip: TIP,
            tif: 0,
            active_from: 0,
            expiry: EXPIRY,
            interval: 0,
            max_fill: 0,
            slope: 0,
            price_end: 0,
            decay_step: 0,
            token: TOKEN_COV,
            unit: UNIT,
        }
    }
    /// Budget one whole consumes (all-in at the quote, or at the cap of a rising bid).
    fn token_max(&self) -> i64 {
        let pmax = if self.slope != 0 && self.price_end > self.price { self.price_end } else { self.price };
        pmax + self.tip
    }
}
/// How the evidence order is spent in the transaction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EvMode {
    /// filled in full (its fill entry, n > 0): genuine evidence
    Fill,
    /// cancelled by its maker (the sigscript starts with a signature push, not n)
    Cancel,
    /// refunded (KobAsk settle with n = 0, KobBid refund)
    Refund,
    /// a KobBid fill entry with n = 0 (refused by the bid itself: the attacked order must refuse it too)
    ZeroFill,
    /// a look-alike: a P2SH script carrying a real order's state under another template
    Forged,
    /// H1: a KobBid refund whose sigscript starts with 0x08 || n (its `custIn` pushed as 8 bytes)
    RefundPush,
    /// the real redeem script pushed by an input whose script public key is not its P2SH
    NotP2sh,
}
/// Trigger evidence (touch, v2.6): a plain resting KobAsk (ask) or KobBid of maker C, of which the
/// matcher fills all `qty` in the same transaction. Exposed at its quote since max(daa + interval,
/// activeFrom, custody DAA (ask)).
#[derive(Clone)]
struct Ev {
    ask: bool,
    price: i64,
    qty: i64,
    daa: u64,
    tok_daa: u64,
    active_from: i64,
    interval: i64,
    slope: i64,
    unit: i64,
    token: Hash,
    cov: Hash,
    mode: EvMode,
}
impl Ev {
    /// A resting ask (cov 0x9a) of 5 qty quoting `price`, placed at DAA 1000 (exposed long before NOW).
    fn ask(price: i64) -> Self {
        Ev {
            ask: true,
            price,
            qty: 5,
            daa: 1_000,
            tok_daa: 1_000,
            active_from: 0,
            interval: 0,
            slope: 0,
            unit: UNIT,
            token: TOKEN_COV,
            cov: cov(0x9a),
            mode: EvMode::Fill,
        }
    }
    /// A resting bid (cov 0x9b) funded for exactly 5 qty quoting `price` (the fill exhausts it).
    fn bid(price: i64) -> Self {
        Ev { ask: false, cov: cov(0x9b), ..Ev::ask(price) }
    }
    fn with(&self, f: impl FnOnce(&mut Ev)) -> Ev {
        let mut e = self.clone();
        f(&mut e);
        e
    }
}
#[derive(Clone)]
struct CondP {
    maker: [u8; 32],
    tip: i64,
    active_from: i64,
    expiry: i64,
    tp: i64,
    stop: i64,
    slip_bps: i64,
    step: i64,
    gap: i64,
    wait: i64,
    min_units: i64,
    min_rest: i64,
    armed: i64,
    band_daa: i64,
    keeper_tip: i64,
    qty: i64,
}
impl CondP {
    /// OCO: take-profit at 3.00, stop 2.00 with the default 3% band (stop leg 1.94), evidence fills of
    /// >= 1 unit exposed >= 600 DAA.
    fn oco(maker: [u8; 32]) -> Self {
        CondP {
            maker,
            tip: TIP,
            active_from: 0,
            expiry: EXPIRY,
            tp: 300_000_000,
            stop: 200_000_000,
            slip_bps: 300,
            step: 0,
            gap: 0,
            wait: 0,
            min_units: 1,
            min_rest: 600,
            armed: 0,
            band_daa: 0,
            keeper_tip: 0,
            qty: 10,
        }
    }
}
#[derive(Clone)]
struct Tpl {
    pre: Vec<u8>,
    suf: Vec<u8>,
    hash: Vec<u8>,
}
fn tpl_of(a: &SilAbiArtifact) -> Tpl {
    let (pre, suf, hash) = compiled_template_parts_and_hash(a);
    Tpl { pre, suf, hash }
}

/// A network deployment: the token plus every KOB template (network constants resolved).
struct Net {
    t: Token,
    ask_tpl: Tpl,
    bid_tpl: Tpl,
    cond_tpl: Tpl,
}
impl Net {
    fn new() -> Self {
        Self::with_token(Token::new())
    }
    fn with_token(t: Token) -> Self {
        let empty = || Tpl { pre: vec![], suf: vec![], hash: vec![] };
        let mut n = Net { t, ask_tpl: empty(), bid_tpl: empty(), cond_tpl: empty() };
        n.ask_tpl = tpl_of(&n.ask(&AskP::new([1; 32], 1)));
        n.bid_tpl = tpl_of(&n.bid(&BidP::new([1; 32], 1)));
        n.cond_tpl = tpl_of(&n.cond(&CondP::oco([1; 32])));
        n
    }
    fn tok_args(&self) -> Vec<ArtifactValue> {
        self.tok_args_of(TOKEN_COV)
    }
    fn tok_args_of(&self, token: Hash) -> Vec<ArtifactValue> {
        vec![bytes(&token.as_bytes()), bytes(&self.t.hash), int(self.t.prefix.len() as i64), int(self.t.suffix.len() as i64)]
    }
    /// The evidence templates a conditional order / stop entry inlines (KobAsk, then KobBid: hash,
    /// prefix and suffix length), as in contracts/orders/KobCondBid.ctor.json.
    fn ev_consts(&self) -> Vec<ArtifactValue> {
        let mut a = self.tpl_consts(&self.ask_tpl);
        a.extend(self.tpl_consts(&self.bid_tpl));
        a
    }
    fn tpl_consts(&self, t: &Tpl) -> Vec<ArtifactValue> {
        vec![bytes(&t.hash), int(t.pre.len() as i64), int(t.suf.len() as i64)]
    }
    fn ask(&self, p: &AskP) -> SilAbiArtifact {
        let mut a = vec![bytes(&p.maker)];
        a.extend(self.tok_args_of(p.token));
        a.extend([
            int(p.unit), // scale (base units per whole token)
            int(p.unit), // minFill: one whole token (evidence asks fill in full, so it is never binding)
            int(p.price),
            int(p.tip),
            int(p.tif),
            int(p.active_from),
            int(p.expiry),
            int(REFUND_TIP),
            int(p.interval),
            int(p.max_fill),
            int(p.slope),
            int(p.price_end),
            int(p.decay_step),
            int(p.qty * p.unit), // amountLeft in base units (= custody)
            bytes(&EXT),         // extensionCommitment of the custody
        ]);
        compile_contract(&src("KobAsk"), &a, CompileOptions::default()).expect("compile KobAsk")
    }
    fn bid(&self, p: &BidP) -> SilAbiArtifact {
        let mut a = vec![bytes(&p.maker)];
        a.extend(self.tok_args_of(p.token));
        a.extend([
            bytes(&EXT),
            int(p.unit), // scale
            int(p.unit), // minFill: one whole token (> 0 as KobBid requires)
            int(p.price),
            int(p.tip),
            int(p.tif),
            int(p.active_from),
            int(p.expiry),
            int(REFUND_TIP),
            int(0), // reserve
            int(DC),
            int(p.interval),
            int(p.max_fill),
            int(p.slope),
            int(p.price_end),
            int(p.decay_step),
        ]);
        // KobBid with the delivery block: the evidence bid delivers in mode 0 (mode, recvThreshold, topupTip, bought)
        let code = src("KobBid");
        if code.contains("init_bought") {
            a.extend([int(0), int(0), int(0), int(0)]);
        }
        compile_contract(&code, &a, CompileOptions::default()).expect("compile KobBid")
    }
    fn cond(&self, p: &CondP) -> SilAbiArtifact {
        let mut a = self.ev_consts();
        a.push(bytes(&p.maker));
        a.extend(self.tok_args());
        a.extend([
            int(UNIT),             // scale
            int(DEFAULT_MIN_FILL), // minFill
            int(p.tip),
            int(p.active_from),
            int(p.expiry),
            int(REFUND_TIP),
            int(p.tp),
            int(p.stop),
            int(p.slip_bps),
            int(p.step),
            int(p.gap),
            int(p.wait),
            int(p.min_units * UNIT), // minTouch in base units
            int(p.min_rest),
            int(p.armed),
            int(p.band_daa),
            int(p.keeper_tip),
            int(p.qty * UNIT), // amountLeft in base units
            bytes(&[0; 32]),
            int(0),
            int(0),
            bytes(&EXT), // extensionCommitment of the custody
        ]);
        compile_contract(&src("KobCondAsk"), &a, CompileOptions::default()).expect("compile KobCondAsk")
    }
    /// Encoded KobCondAsk state span of an exit order (what KobIfdBid commits to).
    fn cond_state(&self, p: &CondP) -> Vec<u8> {
        let a = self.cond(p);
        let l = state_layout(&a);
        bytecode(&a)[l.start..l.start + l.len].to_vec()
    }
}

// ---------------------------------------------------------------- token (reference KCC-20, 3/3)

struct Token {
    /// The program's name (source name, or the pinned template's): printed with every attack verdict, so an ablation run
    /// shows which program a scenario ran on.
    name: String,
    art: SilAbiArtifact,
    /// The contract of `art` whose entries a holder calls: None for a single-contract artifact compiled from source, the
    /// actor's name for a pinned multi-contract program (the public-mint build's `KCC20`).
    contract: Option<String>,
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    hash: Vec<u8>,
    /// slot limits of the program: token inputs (leader + MAX_DELEGATES) and token outputs (MAX_TOKEN_OUTPUTS) of one
    /// covenant per transaction (3 / 3 for KCC20Ref, 8 / 8 for KCC20Ref_8x8)
    max_in: usize,
    max_out: usize,
}
/// `int constant <name> = <v>;` of a contract source.
fn sil_const(src: &str, name: &str) -> usize {
    let pat = format!("int constant {name} = ");
    let at = src.find(&pat).unwrap_or_else(|| panic!("{name} not in the token source")) + pat.len();
    src[at..].split(';').next().unwrap().trim().parse().expect("integer constant")
}
fn tok_state_bytes(amount: i64, owner: &[u8; 32], scheme: u8, borrow: u8) -> Vec<u8> {
    let mut v = vec![0x08];
    v.extend_from_slice(&amount.to_le_bytes());
    v.push(0x20);
    v.extend_from_slice(owner);
    v.extend_from_slice(&[0x01, scheme, 0x01, borrow, 0x20]);
    v.extend_from_slice(&[0u8; 32]);
    v.push(0x20);
    v.extend_from_slice(&EXT);
    v
}
impl Token {
    fn new() -> Self {
        match common::kcc20_33_program() {
            kob_protocol::artifacts::TemplateId::Kcc20Ref => Self::named("KCC20Ref"),
            p => Self::pinned(p),
        }
    }
    /// A 3 / 3 KCC-20 program by its pinned template (`KOB_KCC20_PROGRAM=KCC20PublicMint`: the published public-mint build,
    /// whose prefix carries the compiler-owned context push before the standard 112-byte state).
    fn pinned(id: kob_protocol::artifacts::TemplateId) -> Self {
        let t = kob_protocol::artifacts::template(id);
        let slots = kob_protocol::artifacts::token_template(id).slots;
        assert_eq!(t.state_len, tok_state_bytes(0, &[0; 32], 0, 0).len(), "{}: the standard KCC-20 state", id.name());
        let (max_in, max_out) = slots;
        Token {
            name: id.name().to_string(),
            art: t.artifact.clone(),
            contract: Some(t.contract_name.clone()),
            prefix: t.prefix.clone(),
            suffix: t.suffix.clone(),
            hash: t.hash.to_vec(),
            max_in,
            max_out,
        }
    }
    /// Signature script of a holder entry (`transfer`, `transfer_delegator`) of this program, without the redeem push.
    fn entry_ss(&self, entry: &str, args: &[ArtifactValue]) -> Vec<u8> {
        match &self.contract {
            None => encode_entry_sig_script(&self.art, entry, args),
            Some(c) => silverscript_abi::encode_contract_entry_sig_script(&self.art, c, entry, args),
        }
        .unwrap_or_else(|e| panic!("token {entry}: {e}"))
    }
    /// A KCC-20 program by source name (e.g. the 8/8 slot-limit variant "KCC20Ref_8x8").
    fn named(name: &str) -> Self {
        let code = src(name);
        let art = compile_contract(
            &code,
            &[int(1000), bytes(&[3u8; 32]), ArtifactValue::Byte(SCHEME_COVID), ArtifactValue::Byte(0), bytes(&[0u8; 32]), bytes(&EXT)],
            CompileOptions::default(),
        )
        .expect("compile KCC20Ref");
        let (prefix, suffix, hash) = compiled_template_parts_and_hash(&art);
        let (max_in, max_out) = (sil_const(&code, "MAX_DELEGATES") + 1, sil_const(&code, "MAX_TOKEN_OUTPUTS"));
        let t = Token { name: name.to_string(), art, contract: None, prefix, suffix, hash, max_in, max_out };
        assert_eq!(t.redeem(1000, &[3u8; 32], SCHEME_COVID, 0), bytecode(&t.art));
        t
    }
    fn redeem(&self, amount: i64, owner: &[u8; 32], scheme: u8, borrow: u8) -> Vec<u8> {
        [self.prefix.clone(), tok_state_bytes(amount, owner, scheme, borrow), self.suffix.clone()].concat()
    }
    fn spk(&self, amount: i64, owner: &[u8; 32], scheme: u8) -> ScriptPublicKey {
        pay_to_script_hash_script(&self.redeem(amount, owner, scheme, 0))
    }
}
fn tok_state(amount: i64, owner: &[u8; 32], scheme: u8) -> ArtifactValue {
    BTreeMap::from([
        ("amount".to_string(), int(amount)),
        ("owner".to_string(), bytes(owner)),
        ("owner_scheme".to_string(), ArtifactValue::Byte(scheme)),
        ("borrow_scheme".to_string(), ArtifactValue::Byte(0)),
        ("borrow_guard".to_string(), bytes(&[0u8; 32])),
        ("extension_commitment".to_string(), bytes(&EXT)),
    ])
    .into()
}

fn spk_of(a: &SilAbiArtifact) -> ScriptPublicKey {
    pay_to_script_hash_script(&bytecode(a))
}

// ---------------------------------------------------------------- scenario model

#[derive(Clone)]
enum Arg {
    V(ArtifactValue),
    Sig(Keypair, u8),
    /// A signature ground (fresh aux randomness per try) until its first 8 bytes read as a positive script
    /// number: a cancel whose sigscript bytes [1..9) look like a fill's n > 0.
    SigPos(Keypair, u8),
}
fn nb(n: i64) -> Arg {
    Arg::V(bytes(&n.to_le_bytes()))
}
fn iv(i: i64) -> Arg {
    Arg::V(int(i))
}
#[derive(Clone)]
enum Wit {
    CovId,
    P2pk(Keypair),
    /// borrow path of an amount-threshold (receive) UTXO: the path byte 0x01 alone (leader only; a delegate gives nothing)
    Borrow,
}
#[derive(Clone)]
enum Role {
    Call {
        art: SilAbiArtifact,
        entry: &'static str,
        args: Vec<Arg>,
        name: &'static str,
    },
    TokLeader {
        redeem: Vec<u8>,
        next: Vec<ArtifactValue>,
        wit: Wit,
    },
    TokDelegate {
        redeem: Vec<u8>,
        wit: Wit,
    },
    P2pk {
        kp: Keypair,
    },
    /// A covenant UTXO with an OpTrue script (an attacker-controlled covenant).
    Raw,
    /// Arbitrary signature script (a crafted P2SH input).
    RawSs {
        ss: Vec<u8>,
        name: &'static str,
    },
}
#[derive(Clone)]
struct Inp {
    entry: UtxoEntry,
    role: Role,
    seq: u64,
}
#[derive(Clone)]
struct Scn {
    name: String,
    inputs: Vec<Inp>,
    outputs: Vec<TransactionOutput>,
    lock_time: u64,
    payload: Vec<u8>,
}

fn utxo(value: i64, spk: ScriptPublicKey, cov: Hash, daa: u64) -> UtxoEntry {
    UtxoEntry::new(value as u64, spk, daa, false, Some(cov))
}
fn out(value: i64, spk: ScriptPublicKey, cov: Option<(u16, Hash)>) -> TransactionOutput {
    assert!(value >= 0, "negative output value {value}");
    TransactionOutput {
        value: value as u64,
        script_public_key: spk,
        covenant: cov.map(|(a, c)| CovenantBinding { authorizing_input: a, covenant_id: c }),
    }
}
#[allow(clippy::too_many_arguments)]
fn call(art: &SilAbiArtifact, entry: &'static str, args: Vec<Arg>, name: &'static str, value: i64, c: Hash, daa: u64) -> Inp {
    Inp { entry: utxo(value, spk_of(art), c, daa), role: Role::Call { art: art.clone(), entry, args, name }, seq: 0 }
}
#[allow(clippy::too_many_arguments)]
fn tok_in(
    t: &Token,
    value: i64,
    amount: i64,
    owner: &[u8; 32],
    scheme: u8,
    c: Hash,
    leader: Option<Vec<ArtifactValue>>,
    wit: Wit,
    daa: u64,
) -> Inp {
    let redeem = t.redeem(amount, owner, scheme, 0);
    let entry = utxo(value, pay_to_script_hash_script(&redeem), c, daa);
    let role = match leader {
        Some(next) => Role::TokLeader { redeem, next, wit },
        None => Role::TokDelegate { redeem, wit },
    };
    Inp { entry, role, seq: 0 }
}
fn p2pk_in(kp: &Keypair, value: i64) -> Inp {
    Inp { entry: UtxoEntry::new(value as u64, p2pk_spk(&pk(kp)), 0, false, None), role: Role::P2pk { kp: *kp }, seq: 0 }
}

fn sign(tx: &Transaction, entries: &[UtxoEntry], idx: usize, kp: &Keypair, ht: u8) -> Vec<u8> {
    let mt = MutableTransaction::with_entries(tx.clone(), entries.to_vec());
    let reused = SigHashReusedValuesUnsync::new();
    let hty = SigHashType::from_u8(ht).expect("sighash type");
    let h = calc_schnorr_signature_hash(&mt.as_verifiable(), idx, hty, &reused);
    let msg = secp256k1::Message::from_digest_slice(h.as_bytes().as_slice()).expect("msg");
    let mut s = kp.sign_schnorr(msg).as_ref().to_vec();
    s.push(ht);
    s
}
fn push(data: &[u8]) -> Vec<u8> {
    push_redeem_script(data)
}
fn entry_ss(art: &SilAbiArtifact, entry: &str, args: &[ArtifactValue]) -> Vec<u8> {
    let mut s = encode_entry_sig_script(art, entry, &common::pad_args(art, entry, args)).expect("encode entry");
    s.extend_from_slice(&push(&bytecode(art)));
    s
}

fn build(net: &Net, s: &Scn, budgets: &[u16]) -> (Transaction, Vec<UtxoEntry>) {
    let entries: Vec<UtxoEntry> = s.inputs.iter().map(|i| i.entry.clone()).collect();
    let inputs: Vec<TransactionInput> = s
        .inputs
        .iter()
        .enumerate()
        .map(|(k, inp)| {
            TransactionInput::new_with_compute_budget(
                TransactionOutpoint { transaction_id: TransactionId::from_bytes([k as u8 + 1; 32]), index: k as u32 },
                vec![],
                inp.seq,
                budgets.get(k).copied().unwrap_or(0),
            )
        })
        .collect();
    let mut tx = Transaction::new(1, inputs, s.outputs.clone(), s.lock_time, Default::default(), 0, s.payload.clone());
    let unsigned = tx.clone();
    for (k, inp) in s.inputs.iter().enumerate() {
        let sig_of = |kp: &Keypair, ht: u8| sign(&unsigned, &entries, k, kp, ht);
        let ss = match &inp.role {
            Role::Call { art, entry, args, .. } => {
                let vals: Vec<ArtifactValue> = args
                    .iter()
                    .map(|a| match a {
                        Arg::V(v) => v.clone(),
                        Arg::Sig(kp, ht) => sig_of(kp, *ht).into(),
                        Arg::SigPos(kp, ht) => (0..256)
                            .map(|_| sig_of(kp, *ht))
                            .find(|s| s[7] & 0x80 == 0 && s[..8].iter().any(|&b| b != 0))
                            .expect("a signature reading as n > 0")
                            .into(),
                    })
                    .collect();
                entry_ss(art, entry, &vals)
            }
            Role::TokLeader { redeem, next, wit } => {
                let w = match wit {
                    Wit::CovId => vec![0x00],
                    Wit::P2pk(kp) => [vec![0x00], sig_of(kp, 0x01)].concat(),
                    Wit::Borrow => vec![0x01],
                };
                let mut s = net.t.entry_ss("transfer", &[ArtifactValue::Array(next.clone()), w.into()]);
                s.extend_from_slice(&push(redeem));
                s
            }
            Role::TokDelegate { redeem, wit } => {
                let w = match wit {
                    Wit::CovId | Wit::Borrow => vec![],
                    Wit::P2pk(kp) => sig_of(kp, 0x01),
                };
                let mut s = net.t.entry_ss("transfer_delegator", &[w.into()]);
                s.extend_from_slice(&push(redeem));
                s
            }
            Role::P2pk { kp } => push(&sig_of(kp, 0x01)),
            Role::Raw => vec![],
            Role::RawSs { ss, .. } => ss.clone(),
        };
        tx.inputs[k].signature_script = ss;
    }
    (tx, entries)
}

fn execute(tx: &Transaction, entries: &[UtxoEntry]) -> Result<Vec<Result<u64, TxScriptError>>, String> {
    let populated = PopulatedTransaction::new(tx, entries.to_vec());
    let cov_ctx = CovenantsContext::from_tx(&populated).map_err(|e| format!("covenant context: {e:?}"))?;
    let reused = SigHashReusedValuesUnsync::new();
    let cache = Cache::new(10_000);
    Ok((0..tx.inputs.len())
        .map(|i| {
            let input = tx.inputs[i].clone();
            let mut vm = TxScriptEngine::from_transaction_input(
                &populated,
                &input,
                i,
                &entries[i],
                EngineCtx::new(&cache).with_reused(&reused).with_covenants_ctx(&cov_ctx),
                EngineFlags { sigop_script_units: SIGOP_SCRIPT_UNITS.into() },
            );
            vm.execute().map(|_| vm.used_script_units().0)
        })
        .collect())
}

fn role_name(r: &Role) -> &'static str {
    match r {
        Role::Call { name, .. } => name,
        Role::TokLeader { .. } => "kcc20.transfer",
        Role::TokDelegate { .. } => "kcc20.delegator",
        Role::P2pk { .. } => "p2pk",
        Role::Raw => "attacker.cov",
        Role::RawSs { name, .. } => name,
    }
}

/// Positive scenario: every input must pass. Prints per-input units and tx size / mass / fee.
fn run_ok(net: &Net, s: &Scn) -> u64 {
    let (tx, entries) = build(net, s, &[]);
    let res = execute(&tx, &entries).unwrap_or_else(|e| panic!("{}: {e}", s.name));
    let mut budgets = vec![];
    for (i, r) in res.iter().enumerate() {
        match r {
            Ok(u) => budgets.push(u.saturating_sub(FREE_UNITS).div_ceil(UNITS_PER_BUDGET) as u16),
            Err(e) => {
                if std::env::var_os("KOB_ABLATION").is_some() {
                    // mutation run: a weakened contract may reject a positive scenario; report and go on
                    println!("ABLATION-POS-FAIL {} (input {i}: {e:?})", s.name);
                    return 0;
                }
                panic!("{}: input {i} ({}) failed: {e:?}", s.name, role_name(&s.inputs[i].role))
            }
        }
    }
    let (tx, entries) = build(net, s, &budgets);
    let res = execute(&tx, &entries).expect("ctx");
    assert!(res.iter().all(|r| r.is_ok()), "{}: second pass failed", s.name);
    let mc = MassCalculator::new(1, 10, 1_000_000_000_000);
    let nc = mc.calc_non_contextual_masses(&tx);
    let populated = PopulatedTransaction::new(&tx, entries.clone());
    let storage = mc.calc_contextual_masses(&populated).map(|c| c.storage_mass).unwrap_or(u64::MAX);
    let size = transaction_estimated_serialized_size(&tx);
    let fee_mass = nc.compute_mass.max(2 * size);
    println!("SCENARIO {}  [PASS]", s.name);
    for (i, r) in res.iter().enumerate() {
        println!(
            "  in[{i}] {:<16} sigscript={:>5} B  script_units={:>7}  compute_budget={}",
            role_name(&s.inputs[i].role),
            tx.inputs[i].signature_script.len(),
            r.as_ref().unwrap(),
            budgets[i]
        );
    }
    println!(
        "  inputs={} outputs={} payload={} B  tx_size={} B  compute_mass={}  storage_mass={}  => min_fee={} sompi ({:.5} KAS)",
        tx.inputs.len(),
        tx.outputs.len(),
        tx.payload.len(),
        size,
        nc.compute_mass,
        storage,
        fee_mass * MIN_FEE_PER_GRAM,
        (fee_mass * MIN_FEE_PER_GRAM) as f64 / 1e8
    );
    fee_mass * MIN_FEE_PER_GRAM
}

/// Negative scenario: input `expect` must fail.
fn run_bad(net: &Net, s: &Scn, expect: usize) {
    let (tx, entries) = build(net, s, &[]);
    match execute(&tx, &entries) {
        Err(e) => panic!("{}: tx-level failure {e} (expected input {expect} to reject)", s.name),
        Ok(res) => {
            let r = &res[expect];
            if r.is_ok() && std::env::var_os("KOB_ABLATION").is_some() {
                // mutation run (a check removed from a contract): report instead of failing
                println!("ABLATION-PASS {} @{} all_inputs_ok={}", s.name, net.t.name, res.iter().all(|r| r.is_ok()));
                return;
            }
            assert!(r.is_err(), "{}: expected input {expect} ({}) to REJECT but it passed", s.name, role_name(&s.inputs[expect].role));
            let others: Vec<String> =
                res.iter().enumerate().filter(|(i, r)| *i != expect && r.is_err()).map(|(i, _)| i.to_string()).collect();
            println!(
                "NEGATIVE {} @{}  [REJECTED at in[{expect}] {}: {:?}]{}",
                s.name,
                net.t.name,
                role_name(&s.inputs[expect].role),
                r.as_ref().unwrap_err(),
                if others.is_empty() { String::new() } else { format!(" (also failing: {})", others.join(",")) }
            );
        }
    }
}
/// Negative scenario rejected before script execution (covenant context).
fn run_bad_ctx(net: &Net, s: &Scn) {
    let (tx, entries) = build(net, s, &[]);
    match execute(&tx, &entries) {
        Err(e) => println!("NEGATIVE {} @{}  [REJECTED by covenant context: {e}]", s.name, net.t.name),
        Ok(res) => {
            panic!("{}: expected covenant-context rejection, got {:?}", s.name, res.iter().map(|r| r.is_ok()).collect::<Vec<_>>())
        }
    }
}

/// Appends the refunds of terminal bid fills (KobBid / KobCondBid) as the LAST outputs: `refunds[i]` (value, maker) belongs to
/// the bid at input i (the bids come first in input order). The refund of input 0 is the last output, and each fill names
/// its own. A refund's value is what the bid owes, rounded up to the next one with its input index modulo 256. While a slot
/// would be the positional output of an input that is another covenant's order (the refundTo aliasing guard), a spare
/// zero-value P2PK output is put in front of the refunds, as the builder does.
fn push_refunds(s: &mut Scn, refunds: &[(i64, [u8; 32])]) {
    if refunds.is_empty() {
        return;
    }
    let k = refunds.len();
    let mut spares = 0;
    loop {
        let m = s.outputs.len() + spares + k;
        let clash = (0..k).any(|i| {
            let r = m - 1 - i;
            r < s.inputs.len() && matches!(s.inputs[r].entry.covenant_id, Some(c) if c != TOKEN_COV)
        });
        if !clash {
            break;
        }
        spares += 1;
    }
    for _ in 0..spares {
        s.outputs.push(out(0, p2pk_spk(&refunds[0].1), None));
    }
    for (i, (v, maker)) in refunds.iter().enumerate().rev() {
        set_refund_out(s, i, s.outputs.len() as i64);
        s.outputs.push(out(kob_protocol::tx::refund_value(i, *v as u64) as i64, p2pk_spk(maker), None));
    }
}
/// Names output `at` as the refund of the bid at input `bid`: the last argument of its fill.
fn set_refund_out(s: &mut Scn, bid: usize, at: i64) {
    if let Role::Call { art, entry, args, .. } = &mut s.inputs[bid].role {
        let want = common::entry_by_name(art, entry).expect("a bid's fill").params.len();
        args.resize_with(want, || iv(0));
        args[want - 1] = iv(at);
    }
}

fn with_name(mut s: Scn, name: &str) -> Scn {
    s.name = name.into();
    s
}
fn set_arg(s: &mut Scn, idx: usize, pos: usize, a: Arg) {
    if let Role::Call { args, .. } = &mut s.inputs[idx].role {
        args[pos] = a;
    }
}
/// Moves the UTXO of input idx to DAA score daa (its age / idle clock).
fn set_daa(s: &mut Scn, idx: usize, daa: u64) {
    let e = &s.inputs[idx].entry;
    s.inputs[idx].entry = UtxoEntry::new(e.amount, e.script_public_key.clone(), daa, false, e.covenant_id);
}
/// Expiry scenarios: order UTXO recent enough that the 90-day idle bound is later than expiry.
fn fresh(mut s: Scn) -> Scn {
    set_daa(&mut s, 0, (EXPIRY - 1_000) as u64);
    s
}
fn set_leader_next(s: &mut Scn, idx: usize, new_next: Vec<ArtifactValue>) {
    if let Role::TokLeader { next, .. } = &mut s.inputs[idx].role {
        *next = new_next;
    }
}

// ---------------------------------------------------------------- fixtures

struct Fx {
    net: Net,
    maker_a: Keypair,
    maker_b: Keypair,
    maker_c: Keypair,
    taker: Keypair,
    matcher: Keypair,
}
fn fx() -> Fx {
    Fx { net: Net::new(), maker_a: keypair(), maker_b: keypair(), maker_c: keypair(), taker: keypair(), matcher: keypair() }
}

const P250: i64 = 250_000_000; // 2.50 KAS per unit
const P255: i64 = 255_000_000;
const P260: i64 = 260_000_000;
const P245: i64 = 245_000_000;

// ---------------------------------------------------------------- trigger evidence (touch, v2.6)

/// Appends a token input of covenant `token` (the reference program). If `s` already has a token input of
/// that covenant (its first one leads the group), the new input delegates and `new_states` (the states of
/// token outputs the caller appends after every existing output) join the leader's next states; else the new
/// input leads with `new_states`. Returns the leader's index.
#[allow(clippy::too_many_arguments)]
fn push_tok(
    f: &Fx,
    s: &mut Scn,
    value: i64,
    amount: i64,
    owner: &[u8; 32],
    scheme: u8,
    token: Hash,
    wit: Wit,
    daa: u64,
    new_states: Vec<ArtifactValue>,
) -> usize {
    let leader = s.inputs.iter().position(|i| i.entry.covenant_id == Some(token));
    let mut inp = tok_in(&f.net.t, value, amount, owner, scheme, token, None, wit, daa);
    match leader {
        Some(l) => {
            match &mut s.inputs[l].role {
                Role::TokLeader { next, .. } => next.extend(new_states),
                _ => panic!("the first token input of the group does not lead"),
            }
            s.inputs.push(inp);
            l
        }
        None => {
            if let Role::TokDelegate { redeem, wit } = inp.role {
                inp.role = Role::TokLeader { redeem, next: new_states, wit };
            }
            s.inputs.push(inp);
            s.inputs.len() - 1
        }
    }
}

/// A look-alike evidence order: a P2SH script of the real redeem script's length whose state span holds the
/// real order's state (the push header of its data overwrites the first two state bytes, which no touch check
/// reads) under another template ("PUSHDATA2 data, drop, drop, true"). Its sigscript starts with 0x08 || n.
fn forged_ev(real: &[u8], n: i64, value: i64, c: Hash, daa: u64) -> Inp {
    let data_len = real.len() - 6;
    let mut redeem = vec![0x4d, (data_len & 0xff) as u8, (data_len >> 8) as u8];
    redeem.extend_from_slice(&real[3..3 + data_len]);
    redeem.extend([0x75, 0x75, 0x51]);
    assert_eq!(redeem.len(), real.len());
    let mut ss = vec![0x08];
    ss.extend(n.to_le_bytes());
    ss.extend(push(&redeem));
    Inp {
        entry: UtxoEntry::new(value as u64, pay_to_script_hash_script(&redeem), daa, false, Some(c)),
        role: Role::RawSs { ss, name: "ev.forged" },
        seq: 0,
    }
}

/// H1: a KobBid refund whose sigscript starts with 0x08 || n, as a fill's would. With `refund(int custIn)` that is its
/// first argument pushed as 8 bytes (never read while bought == 0); with `refund()` an extra push the entry must refuse.
fn refund_push_ev(art: &SilAbiArtifact, n: i64, value: i64, c: Hash, daa: u64) -> Inp {
    let params = common::entry_by_name(art, "refund").map(|e| e.params.len()).unwrap_or(0);
    let head = encode_entry_sig_script(art, "refund", &vec![int(0); params]).expect("encode refund");
    let mut ss = vec![0x08];
    ss.extend(n.to_le_bytes());
    // custIn = 0 is the one-byte OP_0, replaced by the 8-byte push
    ss.extend_from_slice(if params > 0 { &head[1..] } else { &head[..] });
    ss.extend(push(&bytecode(art)));
    Inp { entry: utxo(value, spk_of(art), c, daa), role: Role::RawSs { ss, name: "ev.bid.refund8" }, seq: 0 }
}
/// The real redeem script of an evidence order pushed (after 0x08 || n) by an input whose script public key
/// is not its P2SH ("2DROP TRUE"): the state is genuine, the UTXO is not that order.
fn not_p2sh_ev(real: &[u8], n: i64, value: i64, c: Hash, daa: u64) -> Inp {
    let mut ss = vec![0x08];
    ss.extend(n.to_le_bytes());
    ss.extend(push(real));
    Inp {
        entry: UtxoEntry::new(value as u64, ScriptPublicKey::new(0, vec![0x6d, 0x51].into()), daa, false, Some(c)),
        role: Role::RawSs { ss, name: "ev.not_p2sh" },
        seq: 0,
    }
}

/// Adds the evidence `e` after every existing input and output of `s`, so no index of the scenario moves:
/// input ei is the evidence order and output ei its positional payout (ask: maker C's KAS; bid: maker C's
/// tokens), ei = max(inputs, outputs) (missing inputs are padded with matcher P2PK inputs, missing outputs
/// with zero-value matcher outputs). An ask's custody is input ei + 1 (its tokens go to the matcher, who funds
/// the fill); a bid buys the matcher's tokens (input ei + 1). The matcher takes the change, so the evidence
/// part balances by itself. Returns (ev, tk) as the conditional orders take them (tk = -1 for a bid).
fn add_ev(f: &Fx, s: &mut Scn, e: &Ev) -> (i64, i64) {
    let t = &f.net.t;
    let mc = pk(&f.maker_c);
    let matcher = pk(&f.matcher);
    let (in0, out0) = (s.inputs.len(), s.outputs.len());
    while s.inputs.len() < s.outputs.len() {
        s.inputs.push(p2pk_in(&f.matcher, KAS));
    }
    while s.outputs.len() < s.inputs.len() {
        s.outputs.push(out(0, p2pk_spk(&matcher), None));
    }
    let ei = s.inputs.len();
    let whole = e.unit;
    let n = e.qty;
    let decay = e.slope != 0;
    let origin = if e.interval > 0 { e.active_from.max(e.daa as i64 + e.interval) } else { e.active_from };
    let t_arg = if decay { origin } else { 0 };
    let expiry = if matches!(e.mode, EvMode::Refund | EvMode::RefundPush | EvMode::ZeroFill) { NOW as i64 } else { EXPIRY };
    let look = matches!(e.mode, EvMode::Forged | EvMode::NotP2sh);
    let owner = if e.mode == EvMode::Cancel { mc } else { matcher };
    if e.ask {
        let ap = AskP {
            qty: n,
            active_from: e.active_from,
            expiry,
            interval: e.interval,
            slope: e.slope,
            price_end: if decay { e.price / 2 } else { 0 },
            decay_step: if decay { 1 } else { 0 },
            token: e.token,
            unit: e.unit,
            ..AskP::new(mc, e.price)
        };
        let art = f.net.ask(&ap);
        let tk = ei as i64 + 1;
        let mut inp = match e.mode {
            EvMode::Fill => {
                call(&art, "settle", vec![nb(n * whole), iv(tk), iv(0), iv(t_arg)], "ev.ask.settle", CARRIER, e.cov, e.daa)
            }
            EvMode::Refund | EvMode::RefundPush | EvMode::ZeroFill => {
                call(&art, "settle", vec![nb(0), iv(tk), iv(0), iv(0)], "ev.ask.refund", CARRIER, e.cov, e.daa)
            }
            EvMode::Cancel => call(&art, "cancel", vec![Arg::SigPos(f.maker_c, 0x01)], "ev.ask.cancel", CARRIER, e.cov, e.daa),
            EvMode::Forged => forged_ev(&bytecode(&art), n * whole, CARRIER, e.cov, e.daa),
            EvMode::NotP2sh => not_p2sh_ev(&bytecode(&art), n * whole, CARRIER, e.cov, e.daa),
        };
        inp.seq = e.interval as u64;
        s.inputs.push(inp);
        if matches!(e.mode, EvMode::Refund | EvMode::RefundPush | EvMode::ZeroFill) {
            // the unsold tokens go back to maker C at the ask's own index
            let st = vec![tok_state(n * whole, &mc, SCHEME_P2PK)];
            let l = push_tok(f, s, CARRIER, n * whole, &e.cov.as_bytes(), SCHEME_COVID, e.token, Wit::CovId, e.tok_daa, st);
            s.outputs.push(out(2 * CARRIER, t.spk(n * whole, &mc, SCHEME_P2PK), Some((l as u16, e.token))));
        } else {
            let pay = if e.mode == EvMode::Fill { ask_all_in(n, e.price, TIP) + 2 * CARRIER } else { CARRIER };
            s.outputs.push(out(pay, p2pk_spk(if look { &matcher } else { &mc }), None));
            let st = vec![tok_state(n * whole, &owner, SCHEME_P2PK)];
            let l = push_tok(f, s, CARRIER, n * whole, &e.cov.as_bytes(), SCHEME_COVID, e.token, Wit::CovId, e.tok_daa, st);
            s.outputs.push(out(CARRIER, t.spk(n * whole, &owner, SCHEME_P2PK), Some((l as u16, e.token))));
            s.inputs.push(p2pk_in(&f.matcher, pay + KAS));
        }
    } else {
        let bp = BidP {
            active_from: e.active_from,
            expiry,
            interval: e.interval,
            slope: e.slope,
            price_end: if decay { e.price + EV_RISE } else { 0 },
            decay_step: if decay { 1 } else { 0 },
            token: e.token,
            unit: e.unit,
            ..BidP::new(mc, e.price)
        };
        let art = f.net.bid(&bp);
        let v = n * bp.token_max() + DC;
        let mut inp = match e.mode {
            EvMode::Fill => call(&art, "fill", vec![nb(n * whole), iv(ei as i64 + 1), iv(t_arg)], "ev.bid.fill", v, e.cov, e.daa),
            EvMode::Refund => call(&art, "refund", vec![], "ev.bid.refund", v, e.cov, e.daa),
            EvMode::RefundPush => refund_push_ev(&art, n * whole, v, e.cov, e.daa),
            EvMode::Cancel => call(&art, "cancel", vec![Arg::SigPos(f.maker_c, 0x01)], "ev.bid.cancel", v, e.cov, e.daa),
            EvMode::ZeroFill => call(&art, "fill", vec![nb(0), iv(ei as i64 + 1), iv(t_arg)], "ev.bid.fill0", v, e.cov, e.daa),
            EvMode::Forged => forged_ev(&bytecode(&art), n * whole, v, e.cov, e.daa),
            EvMode::NotP2sh => not_p2sh_ev(&bytecode(&art), n * whole, v, e.cov, e.daa),
        };
        inp.seq = e.interval as u64;
        s.inputs.push(inp);
        if e.mode == EvMode::Fill {
            // the bid is exhausted: everything but the all-in spend rides on its positional delivery
            let st = vec![tok_state(n * whole, &mc, SCHEME_P2PK)];
            let l = push_tok(f, s, CARRIER, n * whole, &matcher, SCHEME_P2PK, e.token, Wit::P2pk(f.matcher), 1_000, st);
            s.outputs.push(out(v - bid_all_in(n, e.price, TIP), t.spk(n * whole, &mc, SCHEME_P2PK), Some((l as u16, e.token))));
        } else {
            s.outputs.push(out(v, p2pk_spk(if look { &matcher } else { &mc }), None));
        }
    }
    let ins: i64 = s.inputs[in0..].iter().map(|i| i.entry.amount as i64).sum();
    let outs: i64 = s.outputs[out0..].iter().map(|o| o.value as i64).sum();
    s.outputs.push(out(ins - outs, p2pk_spk(&matcher), None));
    (ei as i64, if e.ask { ei as i64 + 1 } else { -1 })
}

// ---------------------------------------------------------------- buy-side parameters

#[derive(Clone)]
struct CondBP {
    maker: [u8; 32],
    tip: i64,
    active_from: i64,
    expiry: i64,
    tp: i64,
    stop: i64,
    slip_bps: i64,
    step: i64,
    gap: i64,
    wait: i64,
    min_units: i64,
    min_rest: i64,
    qty: i64,
    /// optional raw base-unit amountLeft (new v3 base-unit scenarios); overrides `qty * UNIT`
    qty_base: Option<i64>,
    /// smallest fill in BASE units (contract field minFill); default DEFAULT_MIN_FILL
    min_fill: i64,
    armed: i64,
    band_daa: i64,
    keeper_tip: i64,
    /// repeat IFD: the entry this exit re-arms (0 = none), its proceeds and prefund rates (sompi per whole token), deadline
    parent: [u8; 32],
    rpt_price: i64,
    rpt_pre: i64,
    rpt_until: i64,
    /// base units of a whole token (the order's price denominator); default SCALE
    scale: i64,
    /// deliveryCarrier (sompi on every delivery); default DC
    dc: i64,
    /// delivery block (docs/design/bid-delivery-spec.md): mode 0 new / 1 accumulate / 2 top-up, recvThreshold, topupTip,
    /// bought (base units in the bought-custody); default all 0
    mode: i64,
    recv_threshold: i64,
    topup_tip: i64,
    bought: i64,
}
impl CondBP {
    /// Buy OCO: limit leg at 2.00 (below the market), buy-stop 3.00 with the default 3% band
    /// (stop leg 3.09), 10 qty, evidence fills of >= 1 unit exposed >= 600 DAA.
    fn oco(maker: [u8; 32]) -> Self {
        CondBP {
            maker,
            tip: TIP,
            active_from: 0,
            expiry: EXPIRY,
            tp: 200_000_000,
            stop: 300_000_000,
            slip_bps: 300,
            step: 0,
            gap: 0,
            wait: 0,
            min_units: 1,
            min_rest: 600,
            qty: 10,
            qty_base: None,
            min_fill: DEFAULT_MIN_FILL,
            armed: 0,
            band_daa: 0,
            keeper_tip: 0,
            parent: [0; 32],
            rpt_price: 0,
            rpt_pre: 0,
            rpt_until: 0,
            scale: SCALE,
            dc: DC,
            mode: 0,
            recv_threshold: 0,
            topup_tip: 0,
            bought: 0,
        }
    }
    fn with_qty(&self, qty: i64) -> Self {
        let mut c = self.clone();
        c.qty = qty;
        c
    }
    fn armed(&self) -> Self {
        let mut c = self.clone();
        c.armed = 1;
        c
    }
    /// Stop-leg price (band above the stop).
    fn stop_leg(&self) -> i64 {
        self.stop + self.stop * self.slip_bps / 10_000
    }
    fn leg_price(&self, leg: i64) -> i64 {
        if leg == 0 {
            self.tp
        } else {
            self.stop_leg()
        }
    }
    /// Worst quote either leg can pay (the budget price).
    fn worst(&self) -> i64 {
        self.tp.max(self.stop_leg())
    }
}
#[derive(Clone)]
struct IfdAP {
    maker: [u8; 32],
    price: i64,
    tip: i64,
    prefund: i64,
    exit_carrier: i64,
    exit: CondBP,
    min_fill: i64,
    entry_stop: i64,
    band_daa: i64,
    keeper_tip: i64,
    armed: i64,
    qty: i64,
    /// optional raw base-unit amountLeft / custody (new v3 base-unit scenarios); overrides `qty * UNIT`
    qty_base: Option<i64>,
    /// repeat: 0 = off, else re-arm budget in WHOLE tokens (multiplied by UNIT into rptAmount base units)
    rpt: i64,
    /// optional raw base-unit rptAmount (new v3 merge-limit scenarios); overrides `rpt * UNIT`
    rpt_base: Option<i64>,
    /// stop entry: smallest evidence fill (whole tokens; multiplied by UNIT into base units)
    min_touch: i64,
    /// base units of a whole token (the entry's price denominator); default UNIT
    scale: i64,
    /// activeFrom (DAA); default 0
    active_from: i64,
    /// the exits' delivery fields (exitMode, exitRecvThreshold, exitTopupTip); default 0
    exit_mode: i64,
    exit_thr: i64,
    exit_tip: i64,
}
impl IfdAP {
    /// rptAmount in base units: the raw override, or the whole-token budget scaled.
    fn rpt_amount(&self) -> i64 {
        self.rpt_base.unwrap_or(self.rpt * UNIT)
    }
}

fn condb(n: &Net, p: &CondBP) -> SilAbiArtifact {
    let mut a = n.ev_consts();
    a.push(bytes(&p.maker));
    a.extend(n.tok_args());
    a.extend([
        bytes(&EXT),
        int(p.scale),    // scale
        int(p.min_fill), // minFill in base units
        int(p.tip),
        int(p.active_from),
        int(p.expiry),
        int(REFUND_TIP),
        int(p.dc),
        int(p.tp),
        int(p.stop),
        int(p.slip_bps),
        int(p.step),
        int(p.gap),
        int(p.wait),
        int(p.min_units * UNIT), // minTouch in base units
        int(p.min_rest),
        int(p.qty_base.unwrap_or(p.qty * UNIT)), // amountLeft in base units
        int(p.armed),
        int(p.band_daa),
        int(p.keeper_tip),
        bytes(&p.parent),
        int(p.rpt_price),
        int(p.rpt_pre),
        int(p.rpt_until),
        int(p.mode),
        int(p.recv_threshold),
        int(p.topup_tip),
        int(p.bought),
    ]);
    compile_contract(&src("KobCondBid"), &a, CompileOptions::default()).expect("compile KobCondBid")
}
fn condb_tpl(n: &Net) -> Tpl {
    tpl_of(&condb(n, &CondBP::oco([1; 32])))
}
fn condb_state(n: &Net, p: &CondBP) -> Vec<u8> {
    let a = condb(n, p);
    let l = state_layout(&a);
    bytecode(&a)[l.start..l.start + CONDB_COMMIT_LEN].to_vec()
}
fn ifda(n: &Net, p: &IfdAP) -> SilAbiArtifact {
    let tpl = condb_tpl(n);
    let mut a = n.tpl_consts(&tpl);
    a.extend(n.tpl_consts(&n.ask_tpl));
    a.push(bytes(&p.maker));
    a.extend(n.tok_args());
    a.extend([
        int(p.scale), // scale
        int(p.price),
        int(p.tip),
        int(p.active_from), // activeFrom
        int(EXPIRY),
        int(REFUND_TIP),
        int(p.prefund),
        int(p.exit_carrier),
        int(p.min_fill), // minFill in base units
        int(p.entry_stop),
        int(p.band_daa),
        int(p.min_touch * UNIT), // minTouch in base units
        int(600),                // minRestDaa
        int(p.keeper_tip),
        int(p.armed),
        int(p.qty_base.unwrap_or(p.qty * UNIT)), // amountLeft in base units (= custody)
        int(p.rpt_amount()),                     // rptAmount in base units
        bytes(&condb_state(n, &p.exit)),
        int(p.exit_mode),
        int(p.exit_thr),
        int(p.exit_tip),
    ]);
    compile_contract(&src("KobIfdAsk"), &a, CompileOptions::default()).expect("compile KobIfdAsk")
}

// ---------------------------------------------------------------- buy-side fixtures

/// Value a conditional buy escrows: every whole at the worst leg all-in price plus one delivery
/// carrier.
fn condb_value(cp: &CondBP) -> i64 {
    cp.qty * (cp.worst() + cp.tip) + DC
}

/// Conditional-buy fill: condb at input 0 (cov 0xe1, UTXO DAA 2000) buys n qty on `leg` at its
/// all-in price from a taker's P2PK-owned tokens (input 1); the taker (its own matcher) receives
/// the whole all-in spend. With `ev`, the evidence fill (see add_ev) follows every other input and
/// output and the settle reads it. The order continues (amountLeft - n > 0) as `next_cp`, else terminates.
fn condb_fill(f: &Fx, cp: &CondBP, n: i64, leg: i64, next_cp: &CondBP, ev: Option<&Ev>) -> Scn {
    condb_fill_at(f, cp, n, leg, next_cp, ev, 0, cp.leg_price(leg))
}
/// As condb_fill, with the auction time argument `t_arg` and the leg quote the fill pays.
#[allow(clippy::too_many_arguments)]
fn condb_fill_at(f: &Fx, cp: &CondBP, n: i64, leg: i64, next_cp: &CondBP, ev: Option<&Ev>, t_arg: i64, leg_price: i64) -> Scn {
    condb_fill_v(f, cp, n, leg, next_cp, ev, t_arg, leg_price, condb_value(cp))
}
/// As condb_fill_at, with the order's escrow value `v` itself.
#[allow(clippy::too_many_arguments)]
fn condb_fill_v(f: &Fx, cp: &CondBP, n: i64, leg: i64, next_cp: &CondBP, ev: Option<&Ev>, t_arg: i64, leg_price: i64, v: i64) -> Scn {
    let t = &f.net.t;
    let c = cov(0xe1);
    let order = condb(&f.net, cp);
    let taker = pk(&f.taker);
    let spend = bid_all_in(n, leg_price, cp.tip).max(0);
    let cont = n < cp.qty;
    // terminal fill: a remainder of REFUND_MIN or more beyond the delivery carrier returns to the maker in its own output
    // (last, after the evidence's); a smaller one rides on the delivery
    let rem = v - spend - cp.dc;
    let refund = !cont && rem >= REFUND_MIN;
    let mut s = Scn {
        name: "condb fill".into(),
        inputs: vec![
            call(&order, "settle", vec![nb(n * WHOLE), iv(1), iv(leg), iv(0), iv(t_arg)], "condb.settle", v, c, 2_000),
            tok_in(
                t,
                CARRIER,
                n * WHOLE,
                &taker,
                SCHEME_P2PK,
                TOKEN_COV,
                Some(vec![tok_state(n * WHOLE, &cp.maker, SCHEME_P2PK)]),
                Wit::P2pk(f.taker),
                1_000,
            ),
        ],
        outputs: vec![out(
            if cont {
                DC
            } else if refund {
                cp.dc
            } else {
                v - spend
            },
            t.spk(n * WHOLE, &cp.maker, SCHEME_P2PK),
            Some((1, TOKEN_COV)),
        )],
        lock_time: NOW,
        payload: vec![],
    };
    if cont {
        s.outputs.push(out(v - spend - DC, spk_of(&condb(&f.net, next_cp)), Some((0, c))));
    }
    s.outputs.push(out(spend + CARRIER - NET_FEE, p2pk_spk(&taker), None));
    if let Some(e) = ev {
        let (ei, _) = add_ev(f, &mut s, e);
        set_arg(&mut s, 0, 3, iv(ei));
    }
    if refund {
        push_refunds(&mut s, &[(rem, cp.maker)]);
    }
    s
}
/// Arming evidence for the buy-stop: a resting bid quoting 3.02 (>= stop 3.00) filled with 5 qty.
fn arm_ev() -> Ev {
    Ev::bid(302_000_000)
}
/// Trailing evidence: a resting ask quoting 2.80 (<= 3.00 - 0.05 - 0.10) sold out (5 qty).
fn trail_ev() -> Ev {
    Ev::ask(280_000_000)
}
/// Permissionless update (arm or trail) of condb (cov 0xe1, UTXO DAA 2000) next to the evidence fill
/// `ev` (inputs 2.., see add_ev); a keeper (input 1) runs it.
fn condb_update(f: &Fx, cp: &CondBP, next_cp: &CondBP, ev: &Ev, seq: u64) -> Scn {
    let c = cov(0xe1);
    let v = condb_value(cp);
    let keeper = keypair();
    let mut cin = call(&condb(&f.net, cp), "update", vec![iv(0), iv(0)], "condb.update", v, c, 2_000);
    cin.seq = seq;
    let mut s = Scn {
        name: "condb update".into(),
        inputs: vec![cin, p2pk_in(&keeper, 10 * KAS)],
        outputs: vec![out(v, spk_of(&condb(&f.net, next_cp)), Some((0, c))), out(10 * KAS - NET_FEE, p2pk_spk(&pk(&keeper)), None)],
        lock_time: NOW,
        payload: vec![],
    };
    let (ei, tk) = add_ev(f, &mut s, ev);
    set_arg(&mut s, 0, 0, iv(ei));
    set_arg(&mut s, 0, 1, iv(tk));
    s
}
fn trailing_b(maker: [u8; 32]) -> CondBP {
    let mut c = CondBP::oco(maker);
    c.step = 5_000_000;
    c.gap = 10_000_000;
    c.wait = 600;
    c
}
/// Exit of the sell-first bracket: limit leg 2.40 (take profit on the short), buy-stop 2.80 with
/// the default 3% band (stop leg 2.884). The committed amountLeft is irrelevant: every fill writes n.
fn ifda_exit(maker: [u8; 32]) -> CondBP {
    let mut c = CondBP::oco(maker);
    c.tp = 240_000_000;
    c.stop = 280_000_000;
    c
}
/// Pre-funded buy-back budget per whole beyond the proceeds, and KAS on each exit UTXO.
const IFDA_PREFUND: i64 = KAS / 2;
const IFDA_EXIT_CARRIER: i64 = 10 * KAS;
/// Length of the KobCondBid state an if-done ask commits to (the entry appends the repeat fields).
const CONDB_COMMIT_LEN: usize = 321;
/// Entry UTXO value: carrier + 10 qty of prefund + two exits' carriers (two partial fills).
const IFDA_VALUE: i64 = CARRIER + 10 * IFDA_PREFUND + 2 * IFDA_EXIT_CARRIER;
fn ifda_p(f: &Fx) -> IfdAP {
    let m = pk(&f.maker_a);
    IfdAP {
        maker: m,
        price: P250,
        tip: TIP,
        prefund: IFDA_PREFUND,
        exit_carrier: IFDA_EXIT_CARRIER,
        exit: ifda_exit(m),
        min_fill: DEFAULT_MIN_FILL,
        entry_stop: 0,
        band_daa: 0,
        keeper_tip: 0,
        armed: 0,
        qty: 10,
        qty_base: None,
        rpt: 0,
        rpt_base: None,
        min_touch: 1,
        scale: UNIT,
        active_from: 0,
        exit_mode: 0,
        exit_thr: 0,
        exit_tip: 0,
    }
}
/// Recomputes the genesis covenant id of output `out` (authorised by input `auth`) exactly as
/// consensus does (outpoints in build() are ([k+1; 32], k)) and rebinds the output to it.
fn regen(s: &mut Scn, out: usize, auth: usize) -> Hash {
    let op = TransactionOutpoint { transaction_id: TransactionId::from_bytes([auth as u8 + 1; 32]), index: auth as u32 };
    let id = covenant_id(op, [(out as u32, &s.outputs[out])].into_iter());
    s.outputs[out].covenant = Some(CovenantBinding { authorizing_input: auth as u16, covenant_id: id });
    id
}
/// Sell-first IFO entry fill: the if-done ask (cov 0xf1, value `value`, holding `have` qty)
/// sells n qty at its all-in price to a taker. Output 0 is the fresh KobCondBid exit (genesis,
/// authorised by input 0) with amountLeft = n. If qty remain, output 1 is the entry continuation
/// and output 2 the token remainder (tokOut = 2).
fn ifda_fill(f: &Fx, ip: &IfdAP, have: i64, n: i64, value: i64) -> Scn {
    let t = &f.net.t;
    let i = cov(0xf1);
    let entry = ifda(&f.net, &IfdAP { qty: have, ..ip.clone() });
    let exit = condb(&f.net, &ip.exit.with_qty(n));
    let tpl = condb_tpl(&f.net);
    let taker = pk(&f.taker);
    let proceeds = ask_all_in(n, ip.price, ip.tip).max(0);
    let rest = have - n;
    let mut next = vec![];
    if rest > 0 {
        next.push(tok_state(rest * WHOLE, &i.as_bytes(), SCHEME_COVID));
    }
    next.push(tok_state(n * WHOLE, &taker, SCHEME_P2PK));
    let mut outputs = vec![];
    if rest > 0 {
        outputs.push(out(proceeds + n * ip.prefund + ip.exit_carrier, spk_of(&exit), None));
        let cont = ifda(&f.net, &IfdAP { qty: rest, ..ip.clone() });
        outputs.push(out(value - n * ip.prefund - ip.exit_carrier, spk_of(&cont), Some((0, i))));
        outputs.push(out(CARRIER, t.spk(rest * WHOLE, &i.as_bytes(), SCHEME_COVID), Some((1, TOKEN_COV))));
    } else {
        outputs.push(out(proceeds + value + CARRIER, spk_of(&exit), None));
    }
    outputs.push(out(CARRIER, t.spk(n * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    outputs.push(out(1000 * KAS - proceeds - CARRIER - NET_FEE, p2pk_spk(&taker), None));
    let mut s = Scn {
        name: format!("B7 sell-first IFO entry sells {n}/{have} qty, fresh exit with amountLeft = {n}"),
        inputs: vec![
            call(
                &entry,
                "settle",
                vec![
                    nb(n * WHOLE),
                    iv(1),
                    iv(if rest > 0 { 2 } else { 0 }),
                    iv(0),
                    Arg::V(bytes(&tpl.pre)),
                    Arg::V(bytes(&tpl.suf)),
                    iv(0),
                    iv(0),
                    iv(0),
                ],
                "ifda.settle",
                value,
                i,
                1_000,
            ),
            tok_in(t, CARRIER, have * WHOLE, &i.as_bytes(), SCHEME_COVID, TOKEN_COV, Some(next), Wit::CovId, 1_000),
            p2pk_in(&f.taker, 1000 * KAS),
        ],
        outputs,
        lock_time: NOW,
        payload: vec![],
    };
    regen(&mut s, 0, 0);
    s
}
fn b7(f: &Fx) -> Scn {
    ifda_fill(f, &ifda_p(f), 10, 4, IFDA_VALUE)
}
/// Second partial fill: the continuation of b7 (6 qty, value after one exit) sells out.
fn b7b(f: &Fx) -> Scn {
    let ip = ifda_p(f);
    ifda_fill(f, &ip, 6, 6, IFDA_VALUE - 4 * ip.prefund - ip.exit_carrier)
}

// ---------------------------------------------------------------- buy-side tests

#[test]
fn v2_buy_sizes_layouts_sigops() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_a);
    let arts = [("KobCondBid", condb(n, &CondBP::oco(m)), 417), ("KobIfdAsk", ifda(n, &ifda_p(&f)), 621)];
    for (name, a, st) in arts.iter() {
        let bc = bytecode(a);
        let l = state_layout(a);
        assert_eq!((l.start, l.len), (1, *st), "{name}: state span");
        let so = kaspa_txscript::get_sig_op_count_upper_bound::<PopulatedTransaction, SigHashReusedValuesUnsync>(
            &push(&bc),
            &pay_to_script_hash_script(&bc),
        );
        println!(
            "SIZE {name}: redeem script {} B (state {} B, template {} B), static sig-op upper bound {so}",
            bc.len(),
            st,
            bc.len() - st
        );
        assert!(so <= 15, "{name}: sig-op cap");
    }
    // The contSpk splice windows of KobCondBid must match the compiler's state encoding.
    let mut cp = CondBP::oco(m);
    cp.qty = 7;
    cp.armed = 1;
    let c = bytecode(&condb(n, &cp));
    assert_eq!(c[223], 0x08, "stopPrice push prefix");
    assert_eq!(i64::from_le_bytes(c[224..232].try_into().unwrap()), cp.stop, "stopPrice window");
    assert_eq!(c[286], 0x08, "amountLeft push prefix");
    assert_eq!(i64::from_le_bytes(c[287..295].try_into().unwrap()), 7 * UNIT, "amountLeft window (base units)");
    assert_eq!(c[295], 0x08, "armed push prefix");
    assert_eq!(i64::from_le_bytes(c[296..304].try_into().unwrap()), 1, "armed window");
    // KobIfdAsk splices the exit's amountLeft at KobCondBid STATE payload [286..294) (bytecode
    // window [287..295) minus the 1-byte state offset).
    let st = condb_state(n, &cp);
    assert_eq!(st[285], 0x08, "amountLeft push prefix (state coordinates)");
    assert_eq!(i64::from_le_bytes(st[286..294].try_into().unwrap()), 7 * UNIT, "amountLeft window (state coordinates)");
    assert_eq!(st.len(), 321, "KobCondBid state length (KobIfdAsk exitState)");
    // KobIfdAsk (594-byte state) splices armed [245..253), amountLeft [254..262) and rptAmount [263..271)
    // (bytecode / redeem-script coordinates, state starts at byte 1).
    let mut ip = ifda_p(&f);
    ip.armed = 1_234;
    ip.qty = 9;
    let ib = bytecode(&ifda(n, &ip));
    let le = |s: &[u8], a: usize, b: usize| i64::from_le_bytes(s[a..b].try_into().unwrap());
    assert_eq!((ib[244], le(&ib, 245, 253)), (0x08, 1_234), "ifda armed splice window");
    assert_eq!((ib[253], le(&ib, 254, 262)), (0x08, 9 * UNIT), "ifda amountLeft splice window (base units)");
    let mut ipr = ifda_p(&f);
    ipr.rpt_base = Some(4_444);
    let irb = bytecode(&ifda(n, &ipr));
    assert_eq!((irb[262], le(&irb, 263, 271)), (0x08, 4_444), "ifda rptAmount splice window");
    // Repeat fields of KobCondBid (after keeperTip): parent [323..355), rptPrice [356..364), rptPre
    // [365..373), rptUntil [374..382) (bytecode); KobIfdAsk reads parent at state [322..354), the
    // exit amountLeft at [286..294) and its extensionCommitment at [118..150).
    let mut cr = CondBP::oco(m);
    cr.parent = [0xab; 32];
    cr.rpt_price = 11;
    cr.rpt_pre = 22;
    cr.rpt_until = 33;
    let crb = bytecode(&condb(n, &cr));
    assert_eq!((crb[322], &crb[323..355]), (0x20, &[0xab; 32][..]), "condb parent field");
    assert_eq!((crb[355], le(&crb, 356, 364)), (0x08, 11), "condb rptPrice field");
    assert_eq!((crb[364], le(&crb, 365, 373)), (0x08, 22), "condb rptPre field");
    assert_eq!((crb[373], le(&crb, 374, 382)), (0x08, 33), "condb rptUntil field");
    let cst = &crb[1..382];
    assert_eq!(&cst[322..354], &[0xab; 32][..], "condb parent at state [322..354)");
    assert_eq!(&cst[118..150], &EXT[..], "condb extensionCommitment at state [118..150)");
    let t = condb_tpl(n);
    println!("TEMPLATES condbid {}+{} B", t.pre.len(), t.suf.len());
}

#[test]
fn v2_buy_positive() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_b);
    let oco = CondBP::oco(m);
    run_ok(n, &with_name(condb_fill(&f, &oco, 4, 0, &oco.with_qty(6), None), "B1 buy OCO limit leg buys 4/10 at 2.00 all-in"));
    let r = arm_ev();
    run_ok(
        n,
        &with_name(
            condb_fill(&f, &oco, 4, 1, &oco.with_qty(6).armed(), Some(&r)),
            "B2 buy-stop leg armed in its own fill: a bid at 3.02 (>= stop) filled in the same tx, buys 4/10 in the default 3% band (3.09), continues armed with 6 qty",
        ),
    );
    run_ok(n, &with_name(condb_update(&f, &oco, &oco.armed(), &r, 0), "B3 permissionless arm next to a resting-bid fill"));
    run_ok(
        n,
        &with_name(condb_fill(&f, &oco.armed(), 4, 1, &oco.with_qty(6).armed(), None), "B4 armed buy-stop leg buys without evidence"),
    );
    let tr = trailing_b(m);
    let mut tr2 = tr.clone();
    tr2.stop -= 2 * tr.step;
    run_ok(
        n,
        &with_name(
            condb_update(&f, &tr, &tr2, &trail_ev(), tr.wait as u64),
            "B5 trailing buy stop ratchets 3.00 -> 2.90: one ask fill at 2.80 justifies two steps (gap 0.10)",
        ),
    );
    let small = oco.with_qty(4);
    run_ok(
        n,
        &with_name(condb_fill(&f, &small, 4, 0, &small, None), "B6 last 4 qty bought: order terminates, delivery carries the rest"),
    );
    let mut sl = oco.clone();
    sl.tp = 0;
    run_ok(
        n,
        &with_name(condb_fill(&f, &sl, 4, 1, &sl.with_qty(6).armed(), Some(&r)), "B6b buy-stop-limit (no limit leg) triggered fill"),
    );
    let s7 = b7(&f);
    let exit_id = s7.outputs[0].covenant.as_ref().unwrap().covenant_id;
    run_ok(n, &s7);
    run_ok(n, &with_name(b7b(&f), "B7b second partial fill (6/6) sells out: a second, independent exit with amountLeft = 6"));
    // The exit of the first fill (genesis id from B7) works as a normal conditional buy for its
    // 4 qty: its stop leg (2.80, band 2.884) arms on a resting bid quoting 2.85 filled in the same
    // transaction and buys 2 of them.
    let exit = ifda_exit(pk(&f.maker_a)).with_qty(4);
    let up = Ev::bid(285_000_000);
    let mut s = with_name(
        condb_fill(&f, &exit, 2, 1, &exit.with_qty(2).armed(), Some(&up)),
        "B8 exit of B7 (genesis id) buy-stop fills 2 of its 4 qty",
    );
    s.inputs[0].entry = utxo(s.inputs[0].entry.amount as i64, s.inputs[0].entry.script_public_key.clone(), exit_id, 2_000);
    s.outputs[1].covenant = Some(CovenantBinding { authorizing_input: 0, covenant_id: exit_id });
    run_ok(n, &s);
    let mut zp = ifda_p(&f);
    zp.tip = 0;
    run_ok(n, &with_name(ifda_fill(&f, &zp, 10, 4, IFDA_VALUE), "B11 zero-tip if-done ask, partial 4/10"));
    let mut z = oco.clone();
    z.tip = 0;
    run_ok(
        n,
        &with_name(
            condb_fill(&f, &z, 4, 0, &z.with_qty(6), None),
            "B9 zero-tip conditional buy filled at exactly its limit-leg quote",
        ),
    );
    let mut band = oco.clone();
    band.slip_bps = 100;
    run_ok(
        n,
        &with_name(
            condb_fill(&f, &band, 4, 1, &band.with_qty(6).armed(), Some(&r)),
            "B10 buy-stop-market with a user band of 1% (3.03)",
        ),
    );
}

#[test]
fn v2_buy_negative() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_b);
    let oco = CondBP::oco(m);
    let good = arm_ev();
    let stop_fill = |cp: &CondBP, e: &Ev, name: &str| with_name(condb_fill(&f, cp, 4, 1, &cp.with_qty(6).armed(), Some(e)), name);

    let mut s = with_name(
        condb_fill(&f, &oco, 4, 0, &oco.with_qty(6), None),
        "NB1 limit leg charged 1 sompi above its all-in price (continuation short)",
    );
    s.outputs[1].value -= 1;
    let l = s.outputs.len() - 1;
    s.outputs[l].value += 1;
    run_bad(n, &s, 0);

    let mut s = with_name(
        condb_fill(&f, &oco, 4, 0, &oco.with_qty(6), None),
        "NB2 limit leg charged 1 sompi above its all-in price (delivery carrier short)",
    );
    s.outputs[0].value -= 1;
    let l = s.outputs.len() - 1;
    s.outputs[l].value += 1;
    run_bad(n, &s, 0);

    let mut s = with_name(condb_fill(&f, &oco, 4, 0, &oco.with_qty(6), None), "NB3 malleated n=3 (outputs for 4)");
    set_arg(&mut s, 0, 0, nb(3 * WHOLE));
    run_bad(n, &s, 0);

    let mut s = with_name(
        condb_fill(&f, &oco.armed(), 4, 1, &oco.with_qty(6).armed(), None),
        "NB4 armed stop leg charged 1 sompi above its band",
    );
    s.outputs[1].value -= 1;
    let l = s.outputs.len() - 1;
    s.outputs[l].value += 1;
    run_bad(n, &s, 0);

    let mut s =
        with_name(condb_fill(&f, &oco, 4, 1, &oco.with_qty(6).armed(), None), "NB5 stop leg without evidence (ev = the token input)");
    set_arg(&mut s, 0, 3, iv(1));
    run_bad(n, &s, 0);

    let mut stop_only = oco.armed();
    stop_only.tp = 0;
    run_bad(
        n,
        &with_name(condb_fill(&f, &stop_only, 4, 0, &stop_only.with_qty(6), None), "NB6 limit leg requested on a stop-only order"),
        0,
    );

    run_bad(n, &stop_fill(&oco, &Ev::ask(302_000_000), "NB7 buy-stop armed by a resting ASK fill (wrong side)"), 0);
    run_bad(
        n,
        &stop_fill(&oco, &good.with(|e| e.daa = NOW - 500), "NB8 wash print: the evidence bid was exposed only 500 DAA (< 600)"),
        0,
    );
    run_bad(n, &stop_fill(&oco, &good.with(|e| e.active_from = NOW as i64 - 599), "NB9 evidence bid active only R - 1 DAA"), 0);
    run_bad(n, &stop_fill(&oco, &good.with(|e| e.token = OTHER_COV), "NB10 evidence of another token"), 0);
    run_bad(
        n,
        &stop_fill(
            &oco,
            &good.with(|e| e.mode = EvMode::Forged),
            "NB11 look-alike evidence: a real bid's state under another template",
        ),
        0,
    );
    let mut o6 = oco.clone();
    o6.min_units = 6;
    run_bad(n, &stop_fill(&o6, &good, "NB12 evidence fill of 5 units < required 6"), 0);
    run_bad(n, &stop_fill(&oco, &Ev::bid(299_999_999), "NB13 evidence quote below the buy-stop"), 0);

    let small = oco.with_qty(4);
    run_bad(n, &with_name(condb_fill(&f, &small, 5, 0, &small, None), "NB14 n=5 > amountLeft=4"), 0);

    run_bad(n, &with_name(condb_fill(&f, &oco, 4, 0, &oco, None), "NB15 amountLeft not decremented (over-buying)"), 0);

    run_bad(
        n,
        &with_name(
            condb_fill(&f, &oco, 4, 0, &oco.with_qty(6).armed(), None),
            "NB16 limit-leg fill sneaks armed=1 into the continuation",
        ),
        0,
    );

    let mut s =
        with_name(condb_fill(&f, &oco, 4, 0, &oco.with_qty(6), None), "NB17 two UTXOs share the covenant id (double fill attempt)");
    let dup = s.inputs[0].clone();
    s.inputs.push(dup);
    run_bad(n, &s, 0);

    let mut s = with_name(condb_fill(&f, &oco, 4, 0, &oco.with_qty(6), None), "NB18 delivery to a non-maker key");
    let thief = pk(&f.taker);
    s.outputs[0].script_public_key = n.t.spk(4 * WHOLE, &thief, SCHEME_P2PK);
    set_leader_next(&mut s, 1, vec![tok_state(4 * WHOLE, &thief, SCHEME_P2PK)]);
    run_bad(n, &s, 0);

    run_bad(n, &with_name(condb_update(&f, &oco.armed(), &oco.armed(), &good, 0), "NB19 update on an already armed order"), 0);

    let tr = trailing_b(m);
    let mut tr2 = tr.clone();
    tr2.stop -= 2 * tr.step; // the ask fill at 2.80 justifies two steps
    run_bad(n, &with_name(condb_update(&f, &tr, &tr2, &trail_ev(), tr.wait as u64 - 1), "NB20 trail sooner than trailWait (CSV)"), 0);
    let mut tr1 = tr.clone();
    tr1.stop -= tr.step;
    run_bad(
        n,
        &with_name(condb_update(&f, &tr, &tr1, &trail_ev(), tr.wait as u64), "NB21 trail by one step when the evidence justifies two"),
        0,
    );
    let mut tr3 = tr.clone();
    tr3.stop -= 3 * tr.step;
    run_bad(
        n,
        &with_name(condb_update(&f, &tr, &tr3, &trail_ev(), tr.wait as u64), "NB21b trail by three steps (one more than justified)"),
        0,
    );
    let mut low = tr.clone();
    low.stop = 205_000_000;
    let mut low2 = low.clone();
    low2.stop = 200_000_000;
    let dn = Ev::ask(150_000_000);
    run_bad(n, &with_name(condb_update(&f, &low, &low2, &dn, tr.wait as u64), "NB22 trail down to the limit leg (travel cap)"), 0);
    let dn = Ev::ask(285_000_001);
    run_bad(n, &with_name(condb_update(&f, &tr, &tr2, &dn, tr.wait as u64), "NB23 trail evidence above stop-step-gap"), 0);
    let mut o2 = oco.clone();
    o2.stop -= 5_000_000;
    run_bad(n, &with_name(condb_update(&f, &oco, &o2, &trail_ev(), 600), "NB24 trail a non-trailing order"), 0);
    let mut s = with_name(condb_update(&f, &oco, &oco.armed(), &good, 0), "NB25 arm update skims the escrow by 1 sompi");
    s.outputs[0].value -= 1;
    s.outputs[1].value += 1;
    run_bad(n, &s, 0);

    let mut wide = oco.armed();
    wide.slip_bps = 10_001;
    run_bad(n, &with_name(condb_fill(&f, &wide, 4, 1, &wide.with_qty(6), None), "NB26 stop band above 100%"), 0);

    // sell-first IFO entry with partial fills (each fill = one fresh exit)
    let ip = ifda_p(&f);
    let taker = pk(&f.taker);
    let last = |s: &Scn| s.outputs.len() - 1;

    let mut s = with_name(b7(&f), "NI1 over-delivery: exit amountLeft 5 for a 4-whole fill");
    s.outputs[0].script_public_key = spk_of(&condb(n, &ip.exit.with_qty(5)));
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI2 exit state tampered (buy-stop removed)");
    let mut e = ip.exit.with_qty(4);
    e.stop = 0;
    s.outputs[0].script_public_key = spk_of(&condb(n, &e));
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI2b exit state tampered (band 3% -> 10%)");
    let mut e = ip.exit.with_qty(4);
    e.slip_bps = 1_000;
    s.outputs[0].script_public_key = spk_of(&condb(n, &e));
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);

    // Double exit: a second exit output in the SAME genesis group (one id for both). Consensus
    // accepts the two-output group; the entry's recomputed one-output id no longer matches.
    let mut s = with_name(b7(&f), "NI3 double exit: two outputs share the exit's genesis id");
    let dup = s.outputs[0].clone();
    s.outputs.push(dup);
    let l = last(&s);
    s.outputs[l - 1].value -= s.outputs[l].value as u64;
    let op = TransactionOutpoint { transaction_id: TransactionId::from_bytes([1; 32]), index: 0 };
    let id = covenant_id(op, [(0u32, &s.outputs[0]), (l as u32, &s.outputs[l])].into_iter());
    for k in [0, l] {
        s.outputs[k].covenant = Some(CovenantBinding { authorizing_input: 0, covenant_id: id });
    }
    run_bad(n, &s, 0);

    // Aliasing: the "exit" is a genesis authorised by ANOTHER input (the taker's), as another
    // entry's exit would be. The entry's recomputed id (its own outpoint) does not match.
    let mut s = with_name(b7(&f), "NI3b exit genesis authorised by another input (claimed by a second entry)");
    regen(&mut s, 0, 2);
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI4 exit reuses the entry's covenant id");
    s.outputs[0].covenant = Some(CovenantBinding { authorizing_input: 0, covenant_id: cov(0xf1) });
    run_bad(n, &s, 0);

    // The attacker spends its own covenant Y (OpTrue script) and creates the "exit" as a
    // continuation of Y: tokens bought back later would be owned by an id the attacker can
    // co-spend. The entry authorises only its continuation, so it rejects.
    let mut s = with_name(b7(&f), "NI5 exit authorised by an attacker covenant (continuation, not genesis)");
    let y = cov(0x99);
    let ev = s.outputs[0].value as i64;
    s.inputs.push(Inp { entry: utxo(ev, ScriptPublicKey::new(0, vec![OpTrue].into()), y, 500), role: Role::Raw, seq: 0 });
    s.outputs[0].covenant = Some(CovenantBinding { authorizing_input: 3, covenant_id: y });
    let l = last(&s);
    s.outputs[l].value += ev as u64;
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI6 prefund skimmed: exit short by 1 sompi");
    s.outputs[0].value -= 1;
    let l = last(&s);
    s.outputs[l].value += 1;
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);

    let mut s = with_name(b7b(&f), "NI7 sold out below the all-in price: last exit short by 1 sompi");
    s.outputs[0].value -= 1;
    let l = last(&s);
    s.outputs[l].value += 1;
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI8 entry continuation short by 1 sompi");
    s.outputs[1].value -= 1;
    let l = last(&s);
    s.outputs[l].value += 1;
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI9 token remainder mis-owned (sent to the taker)");
    s.outputs[2].script_public_key = n.t.spk(6 * WHOLE, &taker, SCHEME_P2PK);
    set_leader_next(&mut s, 1, vec![tok_state(6 * WHOLE, &taker, SCHEME_P2PK), tok_state(4 * WHOLE, &taker, SCHEME_P2PK)]);
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI10 exit built from another template (KobCondAsk)");
    set_arg(&mut s, 0, 4, Arg::V(bytes(&n.cond_tpl.pre)));
    set_arg(&mut s, 0, 5, Arg::V(bytes(&n.cond_tpl.suf)));
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI11 two UTXOs share the if-done covenant id");
    let dup = s.inputs[0].clone();
    s.inputs.push(dup);
    run_bad(n, &s, 0);

    let mut bad = ifda_p(&f);
    bad.tip = -1;
    run_bad(n, &with_name(ifda_fill(&f, &bad, 10, 4, IFDA_VALUE), "NI12 if-done ask with a negative tip is unfillable"), 0);

    let mut s = with_name(b7(&f), "NI13 malleated n=5 (outputs for 4)");
    set_arg(&mut s, 0, 0, nb(5 * WHOLE));
    run_bad(n, &s, 0);

    let mut s = with_name(b7(&f), "NI14 continuation dropped while tokens remain (exit only)");
    s.outputs.remove(1);
    for o in s.outputs.iter_mut() {
        if let Some(c) = o.covenant.as_mut() {
            if c.covenant_id == TOKEN_COV {
                c.authorizing_input = 1;
            }
        }
    }
    set_arg(&mut s, 0, 2, iv(1));
    let l = last(&s);
    s.outputs[l].value += (IFDA_VALUE - 4 * ip.prefund - ip.exit_carrier) as u64;
    run_bad(n, &s, 0);
}

// ---------------------------------------------------------------- v2.3 buy-side lifecycle

/// Sell-first if-done fill with every lever: the quote the fill pays (`eff`), an optional trigger
/// evidence (added after every other input and output, see add_ev), the auction time `t` and the
/// armed state of the continuation.
#[allow(clippy::too_many_arguments)]
fn ifda_fill_x(f: &Fx, ip: &IfdAP, have: i64, n: i64, value: i64, eff: i64, ev: Option<&Ev>, t_arg: i64, next_armed: i64) -> Scn {
    let t = &f.net.t;
    let i = cov(0xf1);
    let entry = ifda(&f.net, &IfdAP { qty: have, ..ip.clone() });
    let exit = condb(&f.net, &ip.exit.with_qty(n));
    let tpl = condb_tpl(&f.net);
    let taker = pk(&f.taker);
    let proceeds = ask_all_in(n, eff, ip.tip).max(0);
    let rest = have - n;
    let mut next = vec![];
    if rest > 0 {
        next.push(tok_state(rest * WHOLE, &i.as_bytes(), SCHEME_COVID));
    }
    next.push(tok_state(n * WHOLE, &taker, SCHEME_P2PK));
    let mut outputs = vec![];
    if rest > 0 {
        outputs.push(out(proceeds + n * ip.prefund + ip.exit_carrier, spk_of(&exit), None));
        let cont = ifda(&f.net, &IfdAP { qty: rest, armed: next_armed, ..ip.clone() });
        outputs.push(out(value - n * ip.prefund - ip.exit_carrier, spk_of(&cont), Some((0, i))));
        outputs.push(out(CARRIER, t.spk(rest * WHOLE, &i.as_bytes(), SCHEME_COVID), Some((1, TOKEN_COV))));
    } else {
        outputs.push(out(proceeds + value + CARRIER, spk_of(&exit), None));
    }
    outputs.push(out(CARRIER, t.spk(n * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    outputs.push(out(1000 * KAS - proceeds - CARRIER - NET_FEE, p2pk_spk(&taker), None));
    let inputs = vec![
        call(
            &entry,
            "settle",
            vec![
                nb(n * WHOLE),
                iv(1),
                iv(if rest > 0 { 2 } else { 0 }),
                iv(0),
                Arg::V(bytes(&tpl.pre)),
                Arg::V(bytes(&tpl.suf)),
                iv(0),
                iv(0),
                iv(t_arg),
            ],
            "ifda.settle",
            value,
            i,
            1_000,
        ),
        tok_in(t, CARRIER, have * WHOLE, &i.as_bytes(), SCHEME_COVID, TOKEN_COV, Some(next), Wit::CovId, 1_000),
        p2pk_in(&f.taker, 1000 * KAS),
    ];
    let mut s = Scn { name: "ifda fill".into(), inputs, outputs, lock_time: NOW, payload: vec![] };
    regen(&mut s, 0, 0);
    if let Some(e) = ev {
        let (ei, tk) = add_ev(f, &mut s, e);
        set_arg(&mut s, 0, 6, iv(ei));
        set_arg(&mut s, 0, 7, iv(tk));
    }
    s
}
/// Permissionless arm of a sell-stop if-done entry (cov 0xf1, 10-whole custody not spent); the
/// keeper takes `take` from the entry's carrier. `with_token`: the attacker also spends the
/// entry's token UTXO.
fn ifda_update(f: &Fx, ip: &IfdAP, next: &IfdAP, ev: &Ev, take: i64, with_token: bool) -> Scn {
    let i = cov(0xf1);
    let keeper = keypair();
    let mut s = Scn {
        name: "ifda update".into(),
        inputs: vec![
            call(&ifda(&f.net, ip), "update", vec![iv(0), iv(0)], "ifda.update", IFDA_VALUE, i, 1_000),
            p2pk_in(&keeper, 10 * KAS),
        ],
        outputs: vec![
            out(IFDA_VALUE - take, spk_of(&ifda(&f.net, next)), Some((0, i))),
            out(10 * KAS + take - NET_FEE, p2pk_spk(&pk(&keeper)), None),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    let (ei, tk) = add_ev(f, &mut s, ev);
    set_arg(&mut s, 0, 0, iv(ei));
    set_arg(&mut s, 0, 1, iv(tk));
    if with_token {
        // the entry's own 10-whole custody, co-spent to the keeper
        let thief = pk(&keeper);
        let st = vec![tok_state(10 * WHOLE, &thief, SCHEME_P2PK)];
        let l = push_tok(f, &mut s, CARRIER, 10 * WHOLE, &i.as_bytes(), SCHEME_COVID, TOKEN_COV, Wit::CovId, 1_000, st);
        s.outputs.push(out(CARRIER, f.net.t.spk(10 * WHOLE, &thief, SCHEME_P2PK), Some((l as u16, TOKEN_COV))));
    }
    s
}
/// As condb_update; the keeper takes `take` sompi from the escrow.
fn condb_update_tip(f: &Fx, cp: &CondBP, next_cp: &CondBP, ev: &Ev, seq: u64, take: i64) -> Scn {
    let mut s = condb_update(f, cp, next_cp, ev, seq);
    s.outputs[0].value -= take as u64;
    s.outputs[1].value += take as u64;
    s
}
/// Anyone refunds a conditional buy (cov 0xe1) at its soft expiry.
fn condb_refund(f: &Fx, cp: &CondBP) -> Scn {
    let v = condb_value(cp);
    Scn {
        name: "condb refund".into(),
        inputs: vec![call(&condb(&f.net, cp), "refund", vec![], "condb.refund", v, cov(0xe1), (EXPIRY - 1_000) as u64)],
        outputs: vec![out(v - REFUND_TIP, p2pk_spk(&cp.maker), None)],
        lock_time: EXPIRY as u64,
        payload: vec![],
    }
}
/// A token UTXO of `qty` qty owned by covenant id `owner` (scheme 0x04).
fn owned_tok(f: &Fx, qty: i64, owner: Hash, next: Option<Vec<ArtifactValue>>) -> Inp {
    tok_in(&f.net.t, CARRIER, qty * WHOLE, &owner.as_bytes(), SCHEME_COVID, TOKEN_COV, next, Wit::CovId, 1_500)
}

#[test]
fn v2_buy_lifecycle() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_b);
    let taker = pk(&f.taker);

    // Buy-stop auction (stop 3.00, 3% band over 300 DAA): the price opens UP from the stop.
    let mut a = CondBP::oco(m);
    a.band_daa = 300;
    let stop = a.stop;
    let at = |e: i64| stop + stop * (if e < 300 { 300 * e / 300 } else { 300 }) / 10_000;
    let armed_as = |c: &CondBP, v: i64| CondBP { armed: v, ..c.clone() };
    let a1 = armed_as(&a, 1);
    let next2000 = armed_as(&a.with_qty(6), 2_000);
    let fill = |cp: &CondBP, next: &CondBP, ev: Option<&Ev>, t: i64, q: i64, name: &str| {
        with_name(condb_fill_at(&f, cp, 4, 1, next, ev, t, q), name)
    };
    assert_eq!(at(150), 304_500_000);
    run_ok(
        n,
        &fill(
            &a1,
            &next2000,
            None,
            2_150,
            at(150),
            "B12 buy-stop auction 150/300 DAA after arming: 3.045, remainder keeps origin 2000",
        ),
    );
    let a1900 = armed_as(&a, 1_900);
    run_ok(n, &fill(&a1900, &armed_as(&a.with_qty(6), 1_900), None, 2_150, at(250), "B12b stored origin 1900: 3.075"));
    let r = arm_ev();
    run_ok(
        n,
        &fill(
            &a,
            &armed_as(&a.with_qty(6), 1),
            Some(&r),
            0,
            stop,
            "B12c arm + fill in one tx (auction starts at the trigger): pays the stop 3.00",
        ),
    );
    run_bad(n, &fill(&a1, &next2000, None, 2_150, a.stop_leg(), "NB27 buy-stop auction charged the band ceiling at 150/300 DAA"), 0);
    run_bad(n, &fill(&a1, &armed_as(&a.with_qty(6), 1), None, 2_150, at(150), "NB28 continuation restarts the buy auction"), 0);
    run_bad(
        n,
        &fill(&a1, &next2000, None, 1_999, stop - stop / 10_000, "NB29 buy auction time before the arming origin (priced at t)"),
        0,
    );

    // Keeper tip on arm / trail.
    let mut kt = CondBP::oco(m);
    kt.keeper_tip = 1_000_000;
    // the tip is funded on top of the budget (what buying amountLeft at the dearest leg needs, condb_value)
    let mut funded = condb_update_tip(&f, &kt, &kt.armed(), &r, 0, 1_000_000);
    funded.inputs[0].entry.amount += 1_000_000;
    funded.outputs[0].value += 1_000_000;
    run_ok(n, &with_name(funded, "B13 arming keeper paid the keeperTip funded beyond the budget"));
    run_bad(
        n,
        &with_name(
            condb_update_tip(&f, &kt, &kt.armed(), &r, 0, 1_000_000),
            "NB30b arming keeper takes keeperTip out of the buying budget",
        ),
        0,
    );
    run_bad(n, &with_name(condb_update_tip(&f, &kt, &kt.armed(), &r, 0, 1_000_001), "NB30 arming keeper takes keeperTip + 1"), 0);

    // Multi-step trail down, capped above the limit leg (2.00).
    let tr = trailing_b(m);
    let dn = Ev::ask(150_000_000);
    let mut capped = tr.clone();
    capped.stop = 205_000_000;
    run_ok(
        n,
        &with_name(
            condb_update(&f, &tr, &capped, &dn, tr.wait as u64),
            "B5c trail jump 3.00 -> 2.05 (28 steps justified, capped above the 2.00 limit leg)",
        ),
    );
    let mut over = tr.clone();
    over.stop = 160_000_000;
    run_bad(
        n,
        &with_name(condb_update(&f, &tr, &over, &dn, tr.wait as u64), "NB22b trail jump not capped (stop 1.60 <= limit leg)"),
        0,
    );

    // Sell-stop if-done entry: stop 2.60, limit 2.50, armed by the fill of a resting ask quoting <= 2.60.
    let mut ip = ifda_p(&f);
    ip.entry_stop = 260_000_000;
    let down = Ev::ask(255_000_000);
    run_ok(
        n,
        &with_name(
            ifda_fill_x(&f, &ip, 10, 4, IFDA_VALUE, P250, Some(&down), 0, 1),
            "B14 sell-stop IFO entry (stop 2.60, limit 2.50) armed inside the fill: 4/10 at the limit, continues armed",
        ),
    );
    let mut ipa = ip.clone();
    ipa.band_daa = 1_000;
    ipa.armed = 1;
    run_ok(
        n,
        &with_name(
            ifda_fill_x(&f, &ipa, 10, 4, IFDA_VALUE, 255_000_000, None, 1_500, 1_000),
            "B14b armed sell-stop entry auction 500/1000 DAA: sells at 2.55",
        ),
    );
    // arm + fill in one transaction with an auction: the auction opens at the trigger (the entry stop 2.60)
    let ipu = IfdAP { band_daa: 1_000, ..ip.clone() };
    run_ok(
        n,
        &with_name(
            ifda_fill_x(&f, &ipu, 10, 4, IFDA_VALUE, 260_000_000, Some(&down), 0, 1),
            "B14e arm + fill in one tx (auction starts at the trigger): sells at the stop 2.60",
        ),
    );
    run_bad(
        n,
        &with_name(
            ifda_fill_x(&f, &ipu, 10, 4, IFDA_VALUE, P250, Some(&down), 0, 1),
            "NI18b arm + fill in one tx (auction) paid the limit 2.50 instead of the stop",
        ),
        0,
    );
    let mut ipk = ip.clone();
    ipk.keeper_tip = 1_000_000;
    run_ok(
        n,
        &with_name(
            ifda_update(&f, &ipk, &IfdAP { armed: 1, ..ipk.clone() }, &down, 1_000_000, false),
            "B14c permissionless arm of a sell-stop entry, keeper paid",
        ),
    );
    let mut ml = ifda_p(&f);
    ml.min_fill = 3 * WHOLE;
    run_ok(n, &with_name(ifda_fill_x(&f, &ml, 10, 3, IFDA_VALUE, P250, None, 0, 0), "B14d minFill 3: a 3-whole partial fill"));

    run_bad(
        n,
        &with_name(ifda_fill_x(&f, &ip, 10, 4, IFDA_VALUE, P250, None, 0, 1), "NI15 sell-stop entry filled without evidence"),
        0,
    );
    let side2 = Ev::bid(255_000_000);
    run_bad(
        n,
        &with_name(
            ifda_fill_x(&f, &ip, 10, 4, IFDA_VALUE, P250, Some(&side2), 0, 1),
            "NI16 sell-stop entry armed by a resting-BID fill (wrong side)",
        ),
        0,
    );
    let high = Ev::ask(260_000_001);
    run_bad(
        n,
        &with_name(ifda_fill_x(&f, &ip, 10, 4, IFDA_VALUE, P250, Some(&high), 0, 1), "NI17 evidence ask quoting above the entry stop"),
        0,
    );
    run_bad(
        n,
        &with_name(
            ifda_fill_x(&f, &ipa, 10, 4, IFDA_VALUE, P250, None, 1_500, 1_000),
            "NI18 auction entry paid its limit 2.50 at 500/1000 DAA (exit short)",
        ),
        0,
    );
    run_bad(
        n,
        &with_name(
            ifda_fill_x(&f, &ipa, 10, 4, IFDA_VALUE, 255_000_000, None, 1_500, 1),
            "NI19 continuation restarts the entry auction",
        ),
        0,
    );
    run_bad(n, &with_name(ifda_fill_x(&f, &ml, 10, 2, IFDA_VALUE, P250, None, 0, 0), "NI20 partial fill below minFill"), 0);
    let mut low = ip.clone();
    low.entry_stop = 240_000_000;
    let dlow = Ev::ask(230_000_000);
    run_bad(
        n,
        &with_name(
            ifda_fill_x(&f, &low, 10, 4, IFDA_VALUE, P250, Some(&dlow), 0, 1),
            "NI21 sell-stop entry with its stop below its limit is unfillable",
        ),
        0,
    );
    run_bad(
        n,
        &with_name(
            ifda_update(&f, &ipk, &IfdAP { armed: 1, ..ipk.clone() }, &down, 0, true),
            "NI22 arm update also spends the entry's token custody",
        ),
        0,
    );
    run_bad(
        n,
        &with_name(
            ifda_update(&f, &ipk, &IfdAP { armed: 1, ..ipk.clone() }, &down, 1_000_001, false),
            "NI23 arming keeper takes keeperTip + 1",
        ),
        0,
    );

    // Strays.
    let e = cov(0xe1);
    let oco = CondBP::oco(m);
    let mut s = with_name(
        condb_fill(&f, &oco, 4, 0, &oco.with_qty(6), None),
        "NS10 conditional-buy fill co-spends a 3-whole stray owned by it",
    );
    s.inputs.push(owned_tok(&f, 3, e, None));
    set_leader_next(&mut s, 1, vec![tok_state(4 * WHOLE, &m, SCHEME_P2PK), tok_state(3 * WHOLE, &taker, SCHEME_P2PK)]);
    s.outputs.push(out(CARRIER, n.t.spk(3 * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    run_bad(n, &s, 0);
    run_ok(n, &with_name(condb_refund(&f, &oco), "B15 anyone refunds a conditional buy at its soft expiry"));
    let mut s = with_name(condb_refund(&f, &oco), "NS11 conditional-buy refund co-spends a stray owned by it");
    s.inputs.push(owned_tok(&f, 3, e, Some(vec![tok_state(3 * WHOLE, &taker, SCHEME_P2PK)])));
    s.outputs.push(out(CARRIER, n.t.spk(3 * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    run_bad(n, &s, 0);
    let mut s = with_name(condb_update(&f, &oco, &oco.armed(), &r, 0), "NS12 conditional-buy arm co-spends a stray owned by it");
    let st = vec![tok_state(3 * WHOLE, &taker, SCHEME_P2PK)];
    let l = push_tok(&f, &mut s, CARRIER, 3 * WHOLE, &e.as_bytes(), SCHEME_COVID, TOKEN_COV, Wit::CovId, 1_500, st);
    s.outputs.push(out(CARRIER, n.t.spk(3 * WHOLE, &taker, SCHEME_P2PK), Some((l as u16, TOKEN_COV))));
    run_bad(n, &s, 0);

    // Sell-first if-done entry (cov 0xf1, 10-whole custody): dust stand-in and stray co-spend.
    let i = cov(0xf1);
    let mut s = with_name(b7(&f), "NS13 if-done ask fill co-spends a 3-whole stray owned by the entry");
    s.inputs.push(owned_tok(&f, 3, i, None));
    set_leader_next(&mut s, 1, vec![tok_state(6 * WHOLE, &i.as_bytes(), SCHEME_COVID), tok_state(7 * WHOLE, &taker, SCHEME_P2PK)]);
    let ti = s.outputs.len() - 2;
    s.outputs[ti].script_public_key = n.t.spk(7 * WHOLE, &taker, SCHEME_P2PK);
    s.outputs.push(out(CARRIER, p2pk_spk(&taker), None));
    run_bad(n, &s, 0);
    let mut s = with_name(b7(&f), "NS14 if-done ask fill co-spends a second 10-whole UTXO owned by the entry (a top-up)");
    s.inputs.push(owned_tok(&f, 10, i, None));
    set_leader_next(&mut s, 1, vec![tok_state(6 * WHOLE, &i.as_bytes(), SCHEME_COVID), tok_state(14 * WHOLE, &taker, SCHEME_P2PK)]);
    let ti = s.outputs.len() - 2;
    s.outputs[ti].script_public_key = n.t.spk(14 * WHOLE, &taker, SCHEME_P2PK);
    s.outputs.push(out(CARRIER, p2pk_spk(&taker), None));
    run_bad(n, &s, 0);
}

#[test]
fn v2_buy_lifecycle_dust_custody() {
    let f = fx();
    let n = &f.net;
    // The entry holds 10 qty (amountLeft 10); the attacker presents a 1-whole dust UTXO owned by the
    // entry as its custody and sells it out, terminating the entry and orphaning the 10 qty.
    let real = ifda(n, &IfdAP { qty: 10, ..ifda_p(&f) });
    let mut s = with_name(
        ifda_fill_x(&f, &ifda_p(&f), 1, 1, IFDA_VALUE, P250, None, 0, 0),
        "NS15 if-done ask: 1-whole dust sold out to terminate a 10-whole entry (orphaning its custody)",
    );
    if let Role::Call { art, .. } = &mut s.inputs[0].role {
        *art = real.clone();
    }
    s.inputs[0].entry = utxo(IFDA_VALUE, spk_of(&real), cov(0xf1), 1_000);
    run_bad(n, &s, 0);
}

// ---------------------------------------------------------------- touch trigger battery (v2.6)

/// minRestDaa of every order in the fixtures.
const R: u64 = 600;

/// A trigger of this family's buy-side templates: the buy-stop leg of a KobCondBid armed inside its fill
/// (settle) or by update, its trailing ratchet (update, down), and the sell-stop entry of a KobIfdAsk armed
/// inside its fill or by update.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Settle,
    Arm,
    Trail,
    IfdFill,
    IfdArm,
}
impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Settle => "TB",
            Kind::Arm => "TV",
            Kind::Trail => "TW",
            Kind::IfdFill => "TK",
            Kind::IfdArm => "TL",
        }
    }
    fn is_update(self) -> bool {
        matches!(self, Kind::Arm | Kind::Trail | Kind::IfdArm)
    }
    /// Default evidence: a bid at 3.02 for the 3.00 buy stop, an ask at 2.80 for the trail (2 steps down), an
    /// ask at 2.55 for the 2.60 sell-stop entry.
    fn ev(self) -> Ev {
        match self {
            Kind::Settle | Kind::Arm => Ev::bid(302_000_000),
            Kind::Trail => Ev::ask(280_000_000),
            Kind::IfdFill | Kind::IfdArm => Ev::ask(255_000_000),
        }
    }
    /// The evidence quote exactly at the trigger boundary, and one sompi on the wrong side of it.
    fn edge(self) -> (i64, i64) {
        match self {
            Kind::Settle | Kind::Arm => (300_000_000, 299_999_999),
            Kind::Trail => (285_000_000, 285_000_001),
            Kind::IfdFill | Kind::IfdArm => (260_000_000, 260_000_001),
        }
    }
    /// Trail only: evidence far on the wrong side of the boundary (an ask at 3.50: k = -12 would move the buy stop up to 3.60).
    fn far(self) -> i64 {
        350_000_000
    }
    /// Argument positions of ev and tk in the order's sigscript.
    fn ev_pos(self) -> (usize, Option<usize>) {
        match self {
            Kind::Settle => (3, None),
            Kind::Arm | Kind::Trail | Kind::IfdArm => (0, Some(1)),
            Kind::IfdFill => (6, Some(7)),
        }
    }
}
/// The sell-stop entry of the IfdAsk triggers: stop 2.60, limit 2.50, 10 qty.
fn stop_ifda(f: &Fx, min_touch: i64) -> IfdAP {
    IfdAP { entry_stop: 260_000_000, min_touch, ..ifda_p(f) }
}
/// The stop order of `kind` (input 0) triggered by the evidence `ev`; `min_units`: its minTouchUnits.
fn trig(f: &Fx, kind: Kind, ev: &Ev, min_units: i64) -> Scn {
    let m = pk(&f.maker_b);
    match kind {
        Kind::Settle => {
            let cp = CondBP { min_units, ..CondBP::oco(m) };
            condb_fill(f, &cp, 4, 1, &cp.with_qty(6).armed(), Some(ev))
        }
        Kind::Arm => {
            let cp = CondBP { min_units, ..CondBP::oco(m) };
            condb_update(f, &cp, &cp.armed(), ev, 0)
        }
        Kind::Trail => {
            let tr = CondBP { min_units, ..trailing_b(m) };
            let k = ((tr.stop - tr.gap - ev.price) / tr.step).min((tr.stop - tr.tp - 1) / tr.step);
            condb_update(f, &tr, &CondBP { stop: tr.stop - k * tr.step, ..tr.clone() }, ev, tr.wait as u64)
        }
        Kind::IfdFill => ifda_fill_x(f, &stop_ifda(f, min_units), 10, 4, IFDA_VALUE, P250, Some(ev), 0, 1),
        Kind::IfdArm => {
            let ip = stop_ifda(f, min_units);
            ifda_update(f, &ip, &IfdAP { armed: 1, ..ip.clone() }, ev, 0, false)
        }
    }
}
/// Appends a second order (cov 0xe2 / 0xf2, input returned) that arms or trails by update next to the evidence
/// at (ev, tk), with its continuation output: the shared-evidence scenarios.
fn add_second_update(f: &Fx, s: &mut Scn, kind: Kind, ev: i64, tk: i64) -> usize {
    let m = pk(&f.maker_a);
    let at = s.inputs.len();
    match kind {
        Kind::Settle | Kind::Arm => {
            let cp = CondBP::oco(m);
            let v = condb_value(&cp);
            s.inputs.push(call(&condb(&f.net, &cp), "update", vec![iv(ev), iv(tk)], "condb2.update", v, cov(0xe2), 2_000));
            s.outputs.push(out(v, spk_of(&condb(&f.net, &cp.armed())), Some((at as u16, cov(0xe2)))));
        }
        Kind::Trail => {
            let tr = trailing_b(m);
            let v = condb_value(&tr);
            let mut i = call(&condb(&f.net, &tr), "update", vec![iv(ev), iv(tk)], "condb2.update", v, cov(0xe2), 2_000);
            i.seq = tr.wait as u64;
            s.inputs.push(i);
            let next = CondBP { stop: tr.stop - 2 * tr.step, ..tr.clone() };
            s.outputs.push(out(v, spk_of(&condb(&f.net, &next)), Some((at as u16, cov(0xe2)))));
        }
        Kind::IfdFill | Kind::IfdArm => {
            let ip = IfdAP { maker: m, ..stop_ifda(f, 1) };
            s.inputs.push(call(&ifda(&f.net, &ip), "update", vec![iv(ev), iv(tk)], "ifda2.update", IFDA_VALUE, cov(0xf2), 1_000));
            s.outputs.push(out(IFDA_VALUE, spk_of(&ifda(&f.net, &IfdAP { armed: 1, ..ip.clone() })), Some((at as u16, cov(0xf2)))));
        }
    }
    at
}
/// The order's own counterparty named as its evidence (fill kinds): the resting order it trades with.
fn counterparty(f: &Fx, kind: Kind) -> Option<(Scn, &'static str)> {
    match kind {
        Kind::Settle => Some((condb_from_ask(f), "the buy stop's own counterparty (the resting ask it buys from) as its evidence")),
        Kind::IfdFill => {
            Some((ifda_into_bid(f), "the sell-stop entry's own counterparty (the resting bid it sells into) as its evidence"))
        }
        _ => None,
    }
}
/// A fill (input 0) of a template that is never evidence: a sell-first if-done entry fill (ask side, its
/// custody at input 1), a conditional buy limit-leg fill (bid side).
fn other_fill(f: &Fx, ask: bool) -> (Scn, &'static str) {
    if ask {
        (b7(f), "a KobIfdAsk entry fill (its custody as tk) as evidence")
    } else {
        let cp = CondBP::oco(pk(&f.maker_b));
        (condb_fill(f, &cp, 4, 0, &cp.with_qty(6), None), "a KobCondBid limit-leg fill as evidence")
    }
}
/// The covenant id of the order input 0 of a trigger scenario.
fn own_cov(kind: Kind) -> Hash {
    if kind == Kind::IfdArm || kind == Kind::IfdFill {
        cov(0xf1)
    } else {
        cov(0xe1)
    }
}
/// The unarmed buy stop (OCO, stop 3.00) buys 4 qty from a resting ask quoting 3.00 (its counterparty:
/// the ask's custody is the token input, the ask itself a later input) and names that ask as its evidence.
fn condb_from_ask(f: &Fx) -> Scn {
    let a = cov(0x9a);
    let ap = AskP { qty: 4, ..AskP::new(pk(&f.maker_c), 300_000_000) };
    let cp = CondBP::oco(pk(&f.maker_b));
    let mut s = condb_fill(f, &cp, 4, 1, &cp.with_qty(6).armed(), None);
    // the order's tokens come from the ask's custody instead of the taker
    let next = match &s.inputs[1].role {
        Role::TokLeader { next, .. } => next.clone(),
        _ => panic!("leader"),
    };
    s.inputs[1] = tok_in(&f.net.t, CARRIER, 4 * WHOLE, &a.as_bytes(), SCHEME_COVID, TOKEN_COV, Some(next), Wit::CovId, 1_000);
    let pay = ask_all_in(4, ap.price, TIP);
    s.inputs.push(p2pk_in(&f.taker, pay + CARRIER));
    while s.inputs.len() < s.outputs.len() {
        s.inputs.push(p2pk_in(&f.taker, 0));
    }
    let at = s.inputs.len();
    s.inputs.push(call(&f.net.ask(&ap), "settle", vec![nb(4 * WHOLE), iv(1), iv(0), iv(0)], "ask.settle", CARRIER, a, 1_000));
    s.outputs.push(out(pay + 2 * CARRIER, p2pk_spk(&ap.maker), None));
    set_arg(&mut s, 0, 3, iv(at as i64));
    s
}
/// The unarmed sell-stop entry (stop 2.60, limit 2.50) sells 4 qty straight into a resting bid quoting 2.55
/// (its counterparty, input 3, whose positional delivery is output 3) and names that bid as its evidence.
fn ifda_into_bid(f: &Fx) -> Scn {
    let t = &f.net.t;
    let bp = BidP::new(pk(&f.maker_c), 255_000_000);
    let v = 4 * bp.token_max() + DC;
    let mut s = ifda_fill_x(f, &stop_ifda(f, 1), 10, 4, IFDA_VALUE, P250, None, 0, 1);
    // outputs: [0] exit, [1] entry continuation, [2] token remainder, [3] the buyer's tokens, [4] taker KAS
    s.inputs.push(call(&f.net.bid(&bp), "fill", vec![nb(4 * WHOLE), iv(1), iv(0)], "bid.fill", v, cov(0x9b), 1_000));
    s.outputs[3] = out(v - bid_all_in(4, bp.price, TIP), t.spk(4 * WHOLE, &bp.maker, SCHEME_P2PK), Some((1, TOKEN_COV)));
    if let Role::TokLeader { next, .. } = &mut s.inputs[1].role {
        next[1] = tok_state(4 * WHOLE, &bp.maker, SCHEME_P2PK);
    }
    balance(&mut s, 4);
    set_arg(&mut s, 0, 6, iv(3));
    set_arg(&mut s, 0, 7, iv(1));
    s
}
/// The evidence input (ev) and custody (tk) a scenario of `kind` passes to its order.
fn ev_args(s: &Scn, kind: Kind) -> (i64, i64) {
    let (pe, pt) = kind.ev_pos();
    let get = |p: usize| match &s.inputs[0].role {
        Role::Call { args, .. } => match &args[p] {
            Arg::V(ArtifactValue::Int(i)) => *i,
            _ => panic!("not an int argument"),
        },
        _ => panic!("input 0 is not the order"),
    };
    (get(pe), pt.map(get).unwrap_or(-1))
}

/// Every evidence rule of one trigger: exposure (UTXO, custody, activeFrom, TWAP/DCA interval; exactly R
/// accepted, one DAA short rejected), slope, side, token, unit, size threshold, an evidence that does not
/// fill, wrong ev / tk indices, look-alike templates, the price rule at its edge, one evidence shared by
/// two orders, and the update-only rules (own tokens, other fill kinds). Input 0 is the order throughout.
/// The ask-evidence kinds also check that the custody tk is a holder UTXO of this token's program: 02c / 02d name
/// an old input carrying the token's covenant id whose bytes at the custody offset read the evidence ask as owner,
/// under another program (02c) or not the P2SH of the holder redeem script it pushes (02d).
/// Runs on the 3/3 reference program and on the 8/8 variant: a scenario whose shape needs more token inputs or
/// outputs of one covenant than the program's slots is skipped (see `fits_slots`; on the 8/8 token every one fits).
fn touch_battery(f: &Fx, kind: Kind) {
    let n = &f.net;
    let tag = kind.tag();
    let good = kind.ev();
    let matcher = pk(&f.matcher);
    let (pe, pt) = kind.ev_pos();
    let name = |neg: bool, id: &str, what: &str| format!("{}{tag}{id} {what}", if neg { "N" } else { "" });
    let fits = |s: &Scn| {
        let fit = fits_slots(&n.t, s);
        if !fit {
            assert!(n.t.max_in < 8 && n.t.max_out < 8, "{}: does not fit the token's slots", s.name);
            println!("SKIPPED {} (beyond the token program's {} / {} slots)", s.name, n.t.max_in, n.t.max_out);
        }
        fit
    };
    let ok = |e: &Ev, mu: i64, id: &str, what: &str| {
        let s = with_name(trig(f, kind, e, mu), &name(false, id, what));
        if fits(&s) {
            run_ok(n, &s);
        }
    };
    let bad = |e: &Ev, mu: i64, id: &str, what: &str| {
        let s = with_name(trig(f, kind, e, mu), &name(true, id, what));
        if fits(&s) {
            run_bad(n, &s, 0);
        }
    };
    let bad_s = |s: Scn, id: &str, what: &str, at: usize| {
        let s = with_name(s, &name(true, id, what));
        if fits(&s) {
            run_bad(n, &s, at);
        }
    };

    ok(&good, 1, "00", "triggered by a plain fill in the same transaction");
    // exposure = max(UTXO DAA + interval, activeFrom, custody DAA) + R <= lock time
    ok(&good.with(|e| e.daa = NOW - R), 1, "01", "evidence UTXO exposed exactly R = minRestDaa DAA");
    bad(&good.with(|e| e.daa = NOW - R + 1), 1, "01", "evidence UTXO exposed R - 1 DAA (too young)");
    if let (true, Some(pt)) = (good.ask, pt) {
        ok(&good.with(|e| e.tok_daa = NOW - R), 1, "02", "evidence ask's custody moved exactly R DAA before");
        bad(&good.with(|e| e.tok_daa = NOW - R + 1), 1, "02", "evidence ask's custody moved R - 1 DAA before (a fresh top-up)");
        // the fresh custody hidden behind an old token UTXO of ANOTHER token owned by the evidence ask
        let mut s = trig(f, kind, &good.with(|e| e.tok_daa = NOW - R + 1), 1);
        let at = s.inputs.len() as i64;
        let st = vec![tok_state(5 * WHOLE, &matcher, SCHEME_P2PK)];
        let l = push_tok(f, &mut s, CARRIER, 5 * WHOLE, &good.cov.as_bytes(), SCHEME_COVID, OTHER_COV, Wit::CovId, 1_000, st);
        s.outputs.push(out(CARRIER, n.t.spk(5 * WHOLE, &matcher, SCHEME_P2PK), Some((l as u16, OTHER_COV))));
        set_arg(&mut s, 0, pt, iv(at));
        bad_s(s, "02b", "fresh custody; tk names an old UTXO of another token owned by the evidence ask", 0);
        // the fresh custody hidden behind an old input of THIS token's covenant id whose bytes at the custody offset
        // read the evidence ask as owner, but which is no holder UTXO of the token's program (the evidence ask's own
        // stray guard and the token program refuse such an input as well: the order's input is the one judged)
        let real = n.t.redeem(5 * WHOLE, &good.cov.as_bytes(), SCHEME_COVID, 0);
        // 02c: a script of the holder redeem script's length under another program, "PUSHDATA2 data, DROP, TRUE": the
        // 3-byte header overwrites only the prefix and state[0..2), the owner bytes stay where the custody check reads
        let data_len = real.len() - 5;
        let mut look = vec![0x4d, (data_len & 0xff) as u8, (data_len >> 8) as u8];
        look.extend_from_slice(&real[3..3 + data_len]);
        look.extend([0x75, 0x51]);
        assert_eq!(look.len(), real.len());
        let stand_in = |spk: ScriptPublicKey, redeem: &[u8], name: &'static str| Inp {
            entry: UtxoEntry::new(CARRIER as u64, spk, 1_000, false, Some(TOKEN_COV)),
            role: Role::RawSs { ss: push(redeem), name },
            seq: 0,
        };
        let cases = [
            (
                "02c",
                "fresh custody; tk names an old look-alike holder of this token's covenant id (another program, P2SH of it) owned by the evidence ask",
                stand_in(pay_to_script_hash_script(&look), &look, "tk.lookalike"),
            ),
            (
                "02d",
                "fresh custody; tk names an old input of this token's covenant id pushing the genuine holder redeem script that is not its P2SH",
                stand_in(ScriptPublicKey::new(0, vec![0x75, 0x51].into()), &real, "tk.not_p2sh"),
            ),
        ];
        for (id, what, inp) in cases {
            let mut s = trig(f, kind, &good.with(|e| e.tok_daa = NOW - R + 1), 1);
            let at = s.inputs.len() as i64;
            s.inputs.push(inp);
            set_arg(&mut s, 0, pt, iv(at));
            bad_s(s, id, what, 0);
        }
    }
    ok(&good.with(|e| e.active_from = (NOW - R) as i64), 1, "03", "evidence active exactly R DAA (activeFrom)");
    bad(&good.with(|e| e.active_from = (NOW - R) as i64 + 1), 1, "03", "evidence active only R - 1 DAA (activeFrom)");
    ok(
        &good.with(|e| {
            e.interval = 100;
            e.daa = NOW - R - 100;
        }),
        1,
        "04",
        "TWAP/DCA evidence: its slice opened (UTXO DAA + interval) exactly R DAA before",
    );
    bad(
        &good.with(|e| {
            e.interval = 100;
            e.daa = NOW - R - 99;
        }),
        1,
        "04",
        "TWAP/DCA evidence: its slice opened R - 1 DAA before (the interval counts)",
    );
    // The evidence order's own state is untrusted, so a NEGATIVE interval (which would cancel the
    // UTXO's age and switch the rest time off) is refused: exposure R DAA short, interval -1 / -R /
    // -10^12 with a UTXO one DAA old. The sign of activeFrom and slope flipped on an evidence that
    // rested one DAA too short must not help either (a negated quote or scale builds no transaction
    // in this harness; the sign battery of audit_rest_interval_tests covers them).
    bad(
        &good.with(|e| {
            e.daa = NOW - R + 1;
            e.interval = -1;
        }),
        1,
        "04n1",
        "negative interval -1 on an evidence UTXO R - 1 DAA old",
    );
    bad(
        &good.with(|e| {
            e.daa = NOW - 1;
            e.interval = -(R as i64);
        }),
        1,
        "04n2",
        "negative interval -R on an evidence UTXO one DAA old",
    );
    bad(
        &good.with(|e| {
            e.daa = NOW - 1;
            e.interval = -1_000_000_000_000;
        }),
        1,
        "04n3",
        "interval -10^12 on an evidence UTXO one DAA old",
    );
    bad(
        &good.with(|e| {
            e.daa = NOW - R + 1;
            e.active_from = -(NOW as i64);
        }),
        1,
        "04n4",
        "negative activeFrom on an evidence UTXO R - 1 DAA old",
    );
    bad(
        &good.with(|e| {
            e.daa = NOW - R + 1;
            e.slope = -1;
        }),
        1,
        "04n5",
        "negative slope on an evidence UTXO R - 1 DAA old",
    );
    bad(&good.with(|e| e.slope = 1), 1, "05", "decaying evidence (Dutch ask / rising bid): a moving price is not a quote");
    bad(&good.with(|e| e.ask = !e.ask), 1, "06", "evidence of the wrong side (a bid for a sell stop, an ask for a buy stop)");
    bad(&good.with(|e| e.token = OTHER_COV), 1, "07", "evidence of another token");
    if let (true, Some(pt)) = (good.ask, pt) {
        // an ask of another token whose covenant also owns a UTXO of this token, named as its custody
        let mut s = trig(f, kind, &good.with(|e| e.token = OTHER_COV), 1);
        let at = s.inputs.len() as i64;
        let st = vec![tok_state(5 * WHOLE, &matcher, SCHEME_P2PK)];
        let l = push_tok(f, &mut s, CARRIER, 5 * WHOLE, &good.cov.as_bytes(), SCHEME_COVID, TOKEN_COV, Wit::CovId, 1_000, st);
        s.outputs.push(out(CARRIER, n.t.spk(5 * WHOLE, &matcher, SCHEME_P2PK), Some((l as u16, TOKEN_COV))));
        set_arg(&mut s, 0, pt, iv(at));
        bad_s(s, "07b", "evidence of another token; tk names a UTXO of this token owned by that ask", 0);
    }
    bad(&good.with(|e| e.unit = 2 * UNIT), 1, "08", "evidence quoting another unit");
    ok(&good, 5, "09", "evidence of exactly minTouchUnits (5 qty x 1 unit, threshold 5)");
    bad(&good.with(|e| e.qty = 4), 5, "09", "evidence below minTouchUnits (4 units, threshold 5)");
    bad(&good.with(|e| e.mode = EvMode::Cancel), 1, "10", "cancelled, not filled (a signature push, ground to read as n > 0)");
    bad(&good.with(|e| e.mode = EvMode::Refund), 0, "11", "refunded, not filled (ask settle n = 0 / bid refund; minTouchUnits 0)");
    if !good.ask {
        bad(&good.with(|e| e.mode = EvMode::ZeroFill), 0, "11b", "a bid fill with n = 0 (the bid refuses it too; minTouchUnits 0)");
        // H1: a due refund of a bid whose sigscript reads as a fill of n (refused by the bid itself, refund() has no argument)
        let s = trig(f, kind, &good.with(|e| e.mode = EvMode::RefundPush), 1);
        let at = ev_args(&s, kind).0 as usize;
        bad_s(s, "11c", "a bid refund whose sigscript starts with 0x08 || n (H1)", at);
    }
    // wrong indices
    let base = trig(f, kind, &good, 1);
    let (ei, tk) = ev_args(&base, kind);
    let mut s = base.clone();
    set_arg(&mut s, 0, pe, iv(0));
    bad_s(s, "12", "ev points at the order itself", 0);
    let tok = base.inputs.iter().position(|i| i.entry.covenant_id == Some(TOKEN_COV)).unwrap();
    let mut s = base.clone();
    set_arg(&mut s, 0, pe, iv(tok as i64));
    bad_s(s, "13", "ev points at a token input", 0);
    let p2 = base.inputs.iter().position(|i| matches!(i.role, Role::P2pk { .. })).unwrap();
    let mut s = base.clone();
    set_arg(&mut s, 0, pe, iv(p2 as i64));
    bad_s(s, "14", "ev points at a P2PK input", 0);
    if let (true, Some(pt)) = (good.ask, pt) {
        // the evidence ask's custody is fresh (moved R - 1 DAA before); tk names an old token input instead
        let fresh = trig(f, kind, &good.with(|e| e.tok_daa = NOW - R + 1), 1);
        // tk: a token input the evidence ask does not own (another covenant's custody / a key's tokens)
        let mut s = fresh.clone();
        let other = s
            .inputs
            .iter()
            .enumerate()
            .find(|(i, x)| x.entry.covenant_id == Some(TOKEN_COV) && *i as i64 != tk)
            .map(|(i, _)| i as i64);
        let other = match other {
            Some(o) => o,
            // no other token input: the matcher also sells its own tokens into a bid
            None => add_ev(f, &mut s, &Ev::bid(P250)).0 + 1,
        };
        set_arg(&mut s, 0, pt, iv(other));
        bad_s(s, "15", "fresh custody; tk names an old token input the evidence ask does not own", 0);
        // tk: the custody of another ask filled in the same transaction
        let mut s = fresh.clone();
        let (_, tk2) = add_ev(f, &mut s, &good.with(|e| e.cov = cov(0x9c)));
        set_arg(&mut s, 0, pt, iv(tk2));
        bad_s(s, "16", "fresh custody; tk names the old custody of another ask filled in the same transaction", 0);
    }
    bad(&good.with(|e| e.mode = EvMode::Forged), 1, "17", "look-alike: a real order's state under another template (P2SH of it)");
    bad(&good.with(|e| e.mode = EvMode::NotP2sh), 1, "18", "the real redeem script pushed by an input that is not its P2SH");
    let (edge, beyond) = kind.edge();
    ok(&good.with(|e| e.price = edge), 1, "19", "evidence quoting exactly at the trigger boundary");
    bad(&good.with(|e| e.price = beyond), 1, "19", "evidence quoting one sompi beyond the trigger boundary");
    if kind == Kind::Trail {
        bad(
            &good.with(|e| e.price = kind.far()),
            1,
            "19b",
            "trail evidence far beyond the boundary (k < 0: the stop would move back)",
        );
    }
    // one evidence, two orders
    let mut s = base.clone();
    add_second_update(f, &mut s, kind, ei, tk);
    let s = with_name(s, &name(false, "20", "two orders arm (trail) from ONE evidence fill in the same transaction"));
    if fits(&s) {
        run_ok(n, &s);
    }
    // the order's own counterparty is on the other side of the book: never evidence
    if let Some((s, what)) = counterparty(f, kind) {
        bad_s(s, "21", what, 0);
    }
    if kind.is_update() {
        // other fills (conditional, if-done) are never evidence: input 0 fills, a second order reads it
        let (mut s, what) = other_fill(f, good.ask);
        let at = add_second_update(f, &mut s, kind, 0, if good.ask { 1 } else { -1 });
        bad_s(s, "22", what, at);
        // update spends no token input of its own covenant id; foreign token inputs are fine
        let own = own_cov(kind);
        let thief = pk(&f.taker);
        let mut s = base.clone();
        let st = vec![tok_state(3 * WHOLE, &thief, SCHEME_P2PK)];
        let l = push_tok(f, &mut s, CARRIER, 3 * WHOLE, &own.as_bytes(), SCHEME_COVID, TOKEN_COV, Wit::CovId, 2_000, st);
        s.outputs.push(out(CARRIER, n.t.spk(3 * WHOLE, &thief, SCHEME_P2PK), Some((l as u16, TOKEN_COV))));
        bad_s(s, "23", "update next to the evidence also spends a token UTXO owned by the order (to the attacker)", 0);
        let mut s = base.clone();
        let st = vec![tok_state(3 * WHOLE, &thief, SCHEME_P2PK)];
        let l = push_tok(f, &mut s, CARRIER, 3 * WHOLE, &thief, SCHEME_P2PK, TOKEN_COV, Wit::P2pk(f.taker), 1_000, st);
        s.outputs.push(out(CARRIER, n.t.spk(3 * WHOLE, &thief, SCHEME_P2PK), Some((l as u16, TOKEN_COV))));
        // the taker's own P2PK input (KRON id_type 3 authorises by its presence)
        s.inputs.push(p2pk_in(&f.taker, KAS));
        s.outputs.push(out(KAS, p2pk_spk(&thief), None));
        let s =
            with_name(s, &name(false, "23", "update next to the evidence and another foreign token input (the taker's own tokens)"));
        if fits(&s) {
            run_ok(n, &s);
        }
    }
    if kind == Kind::IfdArm {
        // update arms only an entry that has qty to fill and its stop on the limit's side (else the arm only takes keeperTip)
        let ip = stop_ifda(f, 1);
        let empty = IfdAP { qty: 0, rpt: 9, ..ip.clone() };
        let s = ifda_update(f, &empty, &IfdAP { armed: 1, ..empty.clone() }, &good, 0, false);
        bad_s(s, "24", "update arms a repeating entry with no qty left (they are all in its exits)", 0);
        let inv = IfdAP { price: ip.entry_stop + 1, ..ip.clone() };
        let s = ifda_update(f, &inv, &IfdAP { armed: 1, ..inv.clone() }, &good, 0, false);
        bad_s(s, "25", "update arms an entry whose stop is below its limit (no fill can follow)", 0);
    }
}

/// Whether every token covenant group of `s` (a covenant id some token input carries) fits the token program's slot
/// limits: at most `max_in` inputs carrying it and `max_out` outputs bound to it. The touch batteries run on the 3/3
/// reference program (the tradable KCC-20 program) and on the 8/8 variant; evidence fills add token inputs and outputs
/// next to the order's own, and a shape beyond 3 of one covenant cannot be built on 3/3 (the token program refuses it
/// whatever the order does), so such a scenario runs on 8/8 only.
fn fits_slots(t: &Token, s: &Scn) -> bool {
    s.inputs
        .iter()
        .filter(|i| matches!(i.role, Role::TokLeader { .. } | Role::TokDelegate { .. }))
        .filter_map(|i| i.entry.covenant_id)
        .all(|c| {
            let ins = s.inputs.iter().filter(|i| i.entry.covenant_id == Some(c)).count();
            let outs = s.outputs.iter().filter(|o| o.covenant.as_ref().is_some_and(|b| b.covenant_id == c)).count();
            ins <= t.max_in && outs <= t.max_out
        })
}

/// The 8/8 token: every battery scenario fits its slots (evidence fills add token inputs and outputs next to the
/// order's own).
fn fx8() -> Fx {
    Fx {
        net: Net::with_token(Token::named("KCC20Ref_8x8")),
        maker_a: keypair(),
        maker_b: keypair(),
        maker_c: keypair(),
        taker: keypair(),
        matcher: keypair(),
    }
}

/// Touch trigger (v2.6), KobCondBid buy-stop leg armed inside its own fill (settle, leg 1, bid evidence).
#[test]
fn v2_buy_touch_cond_settle() {
    touch_battery(&fx8(), Kind::Settle);
}
/// Touch trigger (v2.6), KobCondBid buy-stop leg armed by update next to a bid fill.
#[test]
fn v2_buy_touch_cond_arm() {
    touch_battery(&fx8(), Kind::Arm);
}
/// Touch trigger (v2.6), KobCondBid trailing ratchet down (update next to an ask fill).
#[test]
fn v2_buy_touch_cond_trail() {
    touch_battery(&fx8(), Kind::Trail);
}
/// Touch trigger (v2.6), KobIfdAsk sell-stop entry armed inside its own fill (ask evidence).
#[test]
fn v2_buy_touch_ifd_fill() {
    touch_battery(&fx8(), Kind::IfdFill);
}
/// Touch trigger (v2.6), KobIfdAsk sell-stop entry armed by update next to an ask fill.
#[test]
fn v2_buy_touch_ifd_arm() {
    touch_battery(&fx8(), Kind::IfdArm);
}
/// The touch batteries on the 3/3 reference program KCC20Ref (the tradable KCC-20 program): the scenarios that fit its
/// slots (see `fits_slots`).
#[test]
fn v2_buy_touch_cond_settle_3x3() {
    touch_battery(&fx(), Kind::Settle);
}
/// As `v2_buy_touch_cond_arm`, on the 3/3 reference program.
#[test]
fn v2_buy_touch_cond_arm_3x3() {
    touch_battery(&fx(), Kind::Arm);
}
/// As `v2_buy_touch_cond_trail`, on the 3/3 reference program.
#[test]
fn v2_buy_touch_cond_trail_3x3() {
    touch_battery(&fx(), Kind::Trail);
}
/// As `v2_buy_touch_ifd_fill`, on the 3/3 reference program.
#[test]
fn v2_buy_touch_ifd_fill_3x3() {
    touch_battery(&fx(), Kind::IfdFill);
}
/// As `v2_buy_touch_ifd_arm`, on the 3/3 reference program.
#[test]
fn v2_buy_touch_ifd_arm_3x3() {
    touch_battery(&fx(), Kind::IfdArm);
}
/// The touch batteries on the published public-mint build (KCC20PublicMint, 3 / 3; AUD-PM): the
/// scenarios that fit its slots.
fn fx_pm() -> Fx {
    Fx {
        net: Net::with_token(Token::pinned(kob_protocol::artifacts::TemplateId::Kcc20PublicMint)),
        maker_a: keypair(),
        maker_b: keypair(),
        maker_c: keypair(),
        taker: keypair(),
        matcher: keypair(),
    }
}
/// As `v2_buy_touch_cond_settle`, on the public-mint program.
#[test]
fn v2_buy_touch_cond_settle_pm() {
    touch_battery(&fx_pm(), Kind::Settle);
}
/// As `v2_buy_touch_cond_arm`, on the public-mint program.
#[test]
fn v2_buy_touch_cond_arm_pm() {
    touch_battery(&fx_pm(), Kind::Arm);
}
/// As `v2_buy_touch_cond_trail`, on the public-mint program.
#[test]
fn v2_buy_touch_cond_trail_pm() {
    touch_battery(&fx_pm(), Kind::Trail);
}
/// As `v2_buy_touch_ifd_fill`, on the public-mint program.
#[test]
fn v2_buy_touch_ifd_fill_pm() {
    touch_battery(&fx_pm(), Kind::IfdFill);
}
/// As `v2_buy_touch_ifd_arm`, on the public-mint program.
#[test]
fn v2_buy_touch_ifd_arm_pm() {
    touch_battery(&fx_pm(), Kind::IfdArm);
}

/// Merge-value safety of update (protocol v3), buy family. Both merges require the OTHER input's sigscript to
/// START with 0x08 (the 8-byte push of the fill / merge argument), so neither can read an update as a merge: an
/// update's first push is its `ev` input index, which for every buildable index (0..= a few thousand) is a 1-,
/// 2-, 3- or 4-byte canonical push, never the 8-byte push that begins 0x08. Checked on the real encoder across
/// the small indices and the push-size boundaries; the control shows that only an 8-byte-pushed first argument
/// (a value >= 2^31, which no input index ever is) would begin with 0x08 and be read at all.
#[test]
fn v2_buy_update_sigscript_is_never_a_merge_value() {
    let f = fx();
    let n = &f.net;
    let condb_art = condb(n, &CondBP::oco(pk(&f.maker_b)));
    let ifda_art = ifda(n, &stop_ifda(&f, 1));
    let head = |art: &SilAbiArtifact, args: &[ArtifactValue]| encode_entry_sig_script(art, "update", args).expect("encode update");
    // decode bytes[1..9) as a sign-magnitude script number, as a merge would if the first byte were 0x08
    let num = |ss: &[u8]| -> i64 {
        let mut b: [u8; 8] = ss[1..9].try_into().unwrap();
        let neg = b[7] & 0x80 != 0;
        b[7] &= 0x7f;
        let v = i64::from_le_bytes(b);
        if neg {
            -v
        } else {
            v
        }
    };
    let idx: Vec<i64> = (-1..=260).chain([1_000, 32_767, 32_768, 65_535, 65_536, 8_388_607, 2_147_483_646]).collect();
    let mut checked = 0;
    for &ev in idx.iter().filter(|&&i| i >= 0) {
        for &tk in &idx {
            // the exit's merge (KobIfdAsk) reads the entry's update; the entry's merge (KobCondBid) reads the
            // exit's update; neither can, because the first byte is not the 8-byte push opcode 0x08
            assert_ne!(head(&ifda_art, &[int(ev), int(tk)])[0], 0x08, "KobIfdAsk.update({ev}, {tk}) starts with 0x08");
            assert_ne!(head(&condb_art, &[int(ev), int(tk)])[0], 0x08, "KobCondBid.update({ev}, {tk}) starts with 0x08");
            checked += 2;
        }
    }
    // control: a first argument whose minimal encoding needs 8 bytes (>= 2^56; never an input index) IS pushed
    // with 0x08, and then its bytes[1..9) read as a plain script number (positive here: not even a merge value)
    let ss = head(&ifda_art, &[int(1i64 << 56), int(0)]);
    assert_eq!(ss[0], 0x08, "control: an 8-byte first argument begins with the 0x08 push");
    assert_eq!(num(&ss), 1i64 << 56, "control: bytes[1..9) read as the pushed number");
    println!("MERGE-VALUE {checked} update sigscripts checked, none begins with the 0x08 merge push (control needs a >= 2^31 first argument)");
}

// ---------------------------------------------------------------- v2.4 repeat IFD, sell-first

/// Covenant ids of the repeating if-done ask (as in ifda_fill) and of its exits.
const RPTA_ENTRY: u8 = 0xf1;
const RPTA_EXIT: u8 = 0xe1;
/// Proceeds rate (sompi per whole token) the maker is owed by a sell-first cycle (the entry's all-in at its limit).
fn sell_proceeds(ip: &IfdAP) -> i64 {
    ip.price - ip.tip
}
fn rpta_p(f: &Fx, qty: i64, rpt: i64) -> IfdAP {
    IfdAP { qty, rpt, ..ifda_p(f) }
}
/// The exit a fill of n qty books from the entry at UTXO DAA 1000 (the fill's time argument `_t` does not enter it).
fn booked_exit_b(ip: &IfdAP, n: i64, _t: i64) -> CondBP {
    CondBP {
        qty: n,
        parent: cov(RPTA_ENTRY).as_bytes(),
        rpt_price: sell_proceeds(ip),
        rpt_pre: ip.prefund,
        rpt_until: EXPIRY.min(1_000 + MAX_IDLE),
        ..ip.exit.clone()
    }
}
/// Merge argument -(k * 2^53 + m) as an 8-byte script number (sign-magnitude, little endian); m in BASE units.
fn nb_merge(k: i64, m_base: i64) -> Arg {
    let mut b = (k * MERGE_K + m_base).to_le_bytes();
    b[7] |= 0x80;
    Arg::V(bytes(&b))
}
/// The merge argument constant (2^53): the base-unit ceiling of a booked exit's amount.
const MERGE_K: i64 = 9_007_199_254_740_992;
/// Sets output `idx` to whatever balances the transaction after NET_FEE.
fn balance(s: &mut Scn, idx: usize) {
    let ins: i64 = s.inputs.iter().map(|i| i.entry.amount as i64).sum();
    let outs: i64 = s.outputs.iter().enumerate().filter(|(i, _)| *i != idx).map(|(_, o)| o.value as i64).sum();
    s.outputs[idx].value = (ins - outs - NET_FEE) as u64;
}

/// Knobs of a repeating sell-first entry fill.
#[derive(Clone)]
struct RaKnobs {
    have: i64,
    n: i64,
    value: i64,
    rpt: i64,
    t: i64,
    exit_rpt: Option<([u8; 32], i64, i64, i64)>,
    next_rpt: Option<i64>,
    terminate: bool,
    cont_delta: i64,
}
impl RaKnobs {
    fn new(have: i64, n: i64, rpt: i64) -> Self {
        RaKnobs {
            have,
            n,
            value: CARRIER + have * IFDA_PREFUND + have * IFDA_EXIT_CARRIER,
            rpt,
            t: 0,
            exit_rpt: None,
            next_rpt: None,
            terminate: false,
            cont_delta: 0,
        }
    }
}
/// A repeating if-done ask (cov 0xf1, `have` qty in custody) sells n qty at its limit to a
/// taker. Outputs: [0] the fresh KobCondBid exit, [1] the entry continuation (qty left or
/// repeating), [2] the token remainder (qty left), the taker's tokens, the taker's change.
fn rpta_fill(f: &Fx, k: &RaKnobs) -> Scn {
    let t = &f.net.t;
    let i = cov(RPTA_ENTRY);
    let ip = rpta_p(f, k.have, k.rpt);
    let booked = k.rpt > k.n;
    let mut xp = if booked { booked_exit_b(&ip, k.n, k.t) } else { ip.exit.with_qty(k.n) };
    if let Some((p, l, pr, u)) = k.exit_rpt {
        xp.parent = p;
        xp.rpt_price = l;
        xp.rpt_pre = pr;
        xp.rpt_until = u;
    }
    let tpl = condb_tpl(&f.net);
    let taker = pk(&f.taker);
    let proceeds = ask_all_in(k.n, ip.price, ip.tip);
    let rest = k.have - k.n;
    let cont_exists = (rest > 0 || k.rpt > 0) && !k.terminate;
    let mut next = vec![];
    if rest > 0 {
        next.push(tok_state(rest * WHOLE, &i.as_bytes(), SCHEME_COVID));
    }
    next.push(tok_state(k.n * WHOLE, &taker, SCHEME_P2PK));
    let mut outputs = vec![];
    if cont_exists {
        outputs.push(out(proceeds + k.n * ip.prefund + ip.exit_carrier, spk_of(&condb(&f.net, &xp)), None));
        let next_rpt = k.next_rpt.unwrap_or(if booked { k.rpt - k.n } else { k.rpt });
        let cont = ifda(&f.net, &IfdAP { qty: rest, rpt: next_rpt, ..ip.clone() });
        let absorbed = if rest == 0 { CARRIER } else { 0 };
        outputs.push(out(k.value - k.n * ip.prefund - ip.exit_carrier + absorbed + k.cont_delta, spk_of(&cont), Some((0, i))));
        if rest > 0 {
            outputs.push(out(CARRIER, t.spk(rest * WHOLE, &i.as_bytes(), SCHEME_COVID), Some((1, TOKEN_COV))));
        }
    } else {
        outputs.push(out(proceeds + k.value + CARRIER, spk_of(&condb(&f.net, &xp)), None));
    }
    outputs.push(out(CARRIER, t.spk(k.n * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    outputs.push(out(0, p2pk_spk(&taker), None));
    let mut s = Scn {
        name: "rpta fill".into(),
        inputs: vec![
            call(
                &ifda(&f.net, &ip),
                "settle",
                vec![
                    nb(k.n * WHOLE),
                    iv(1),
                    iv(if rest > 0 { 2 } else { 0 }),
                    iv(0),
                    Arg::V(bytes(&tpl.pre)),
                    Arg::V(bytes(&tpl.suf)),
                    iv(0),
                    iv(0),
                    iv(k.t),
                ],
                "ifda.settle",
                k.value,
                i,
                1_000,
            ),
            tok_in(t, CARRIER, k.have * WHOLE, &i.as_bytes(), SCHEME_COVID, TOKEN_COV, Some(next), Wit::CovId, 1_000),
            p2pk_in(&f.taker, 1000 * KAS),
        ],
        outputs,
        lock_time: NOW,
        payload: vec![],
    };
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    regen(&mut s, 0, 0);
    s
}

/// Knobs of a take-profit buy-back by a booked sell-first exit that re-arms its entry.
#[derive(Clone)]
struct MergeBKnobs {
    entry: IfdAP,
    entry_value: i64,
    exit: Option<CondBP>,
    exit_qty: i64,
    n: i64,
    leg: i64,
    with_entry: bool,
    claim_k: i64,
    claim_m: Option<i64>,
    cont: Option<IfdAP>,
    cont_delta: i64,
    maker_delta: i64,
    exit_delta: i64,
    custody_delta: i64,
    custody_qty: Option<i64>,
    custody_owner: Option<[u8; 32]>,
    lock_time: u64,
}
impl MergeBKnobs {
    fn new(f: &Fx, entry_qty: i64, exit_qty: i64, n: i64) -> Self {
        MergeBKnobs {
            entry: rpta_p(f, entry_qty, 21),
            entry_value: CARRIER + entry_qty * (IFDA_PREFUND + IFDA_EXIT_CARRIER),
            exit: None,
            exit_qty,
            n,
            leg: 0,
            with_entry: true,
            claim_k: 0,
            claim_m: None,
            cont: None,
            cont_delta: 0,
            maker_delta: 0,
            exit_delta: 0,
            custody_delta: 0,
            custody_qty: None,
            custody_owner: None,
            lock_time: NOW,
        }
    }
}
/// A booked exit (KobCondBid, cov 0xe1, UTXO DAA 2000, funded at the entry's limit) buys back n
/// qty from a seller on `leg`; the entry (KobIfdAsk, cov 0xf1) takes them into its custody.
/// Inputs: [0] exit, [1] the seller's tokens (KCC-20 leader), [2] entry (merge), [3] the entry's
/// custody (when it has qty). Outputs: [0] maker profit (re-arm) or the delivery (plain), [1]
/// exit continuation (qty left), then the entry's custody, the entry continuation and the
/// seller's KAS.
fn rpta_merge(f: &Fx, k: &MergeBKnobs) -> Scn {
    let tk = &f.net.t;
    let m = pk(&f.maker_a);
    let c = cov(RPTA_EXIT);
    let i = cov(RPTA_ENTRY);
    let taker = pk(&f.taker);
    let ip = &k.entry;
    let xp = k.exit.clone().unwrap_or_else(|| booked_exit_b(ip, k.exit_qty, 0));
    let xp = CondBP { qty: k.exit_qty, ..xp };
    let x_value = k.exit_qty * (sell_proceeds(ip) + ip.prefund) + ip.exit_carrier;
    let spend = bid_all_in(k.n, xp.leg_price(k.leg), xp.tip);
    let rest = k.exit_qty - k.n;
    let rearm = k.with_entry && k.leg == 0 && xp.parent != [0; 32];
    let claim = k.claim_m.unwrap_or(k.n);
    let seller_qty = if rearm { k.n } else { k.n + if k.with_entry { claim } else { 0 } };
    let custody_qty = k.custody_qty.unwrap_or(ip.qty + claim);
    let custody_owner = k.custody_owner.unwrap_or(i.as_bytes());
    let custody_scheme = if k.custody_owner.is_some() { SCHEME_P2PK } else { SCHEME_COVID };
    let mut refund_rpta: Option<i64> = None;
    let mut next = vec![];
    if !rearm {
        next.push(tok_state(k.n * WHOLE, &m, SCHEME_P2PK));
    }
    if k.with_entry {
        next.push(tok_state(custody_qty * WHOLE, &custody_owner, custody_scheme));
    }
    let mut s = Scn {
        name: "rpta merge".into(),
        inputs: vec![
            call(
                &condb(&f.net, &xp),
                "settle",
                vec![nb(k.n * WHOLE), iv(1), iv(k.leg), iv(0), iv(0)],
                "condb.settle",
                x_value,
                c,
                2_000,
            ),
            tok_in(tk, CARRIER, seller_qty * WHOLE, &taker, SCHEME_P2PK, TOKEN_COV, Some(next), Wit::P2pk(f.taker), 1_500),
        ],
        outputs: vec![],
        lock_time: k.lock_time,
        payload: vec![],
    };
    if rearm {
        s.outputs.push(out(k.n * xp.rpt_price - spend + k.maker_delta, p2pk_spk(&m), None));
    } else {
        // sell-out without a re-arm: a remainder of REFUND_MIN or more beyond the carrier is refunded (pushed last, below)
        refund_rpta = (rest == 0 && x_value - spend - xp.dc >= REFUND_MIN).then_some(x_value - spend - xp.dc);
        let v = if rest > 0 {
            DC
        } else if refund_rpta.is_some() {
            xp.dc
        } else {
            x_value - spend
        };
        s.outputs.push(out(v + k.maker_delta, tk.spk(k.n * WHOLE, &m, SCHEME_P2PK), Some((1, TOKEN_COV))));
    }
    if rest > 0 {
        let keep = if rearm { x_value - k.n * (xp.rpt_price + xp.rpt_pre) } else { x_value - spend - DC };
        s.outputs.push(out(keep + k.exit_delta, spk_of(&condb(&f.net, &CondBP { qty: rest, ..xp.clone() })), Some((0, c))));
    }
    if k.with_entry {
        let entry_in = s.inputs.len();
        let custody_in = entry_in + 1;
        let custody_out = s.outputs.len();
        s.inputs.push(call(
            &ifda(&f.net, ip),
            "settle",
            vec![
                nb_merge(k.claim_k, claim * WHOLE),
                iv(if ip.qty > 0 { custody_in as i64 } else { 1 }),
                iv(custody_out as i64),
                iv(0),
                Arg::V(bytes(&[])),
                Arg::V(bytes(&[])),
                iv(0),
                iv(0),
                iv(0),
            ],
            "ifda.merge",
            k.entry_value,
            i,
            1_000,
        ));
        if ip.qty > 0 {
            s.inputs.push(tok_in(tk, CARRIER, ip.qty * WHOLE, &i.as_bytes(), SCHEME_COVID, TOKEN_COV, None, Wit::CovId, 1_000));
        }
        let new_custody = ip.qty == 0;
        let custody_value = if new_custody { ip.exit_carrier } else { CARRIER };
        s.outputs.push(out(
            custody_value + k.custody_delta,
            tk.spk(custody_qty * WHOLE, &custody_owner, custody_scheme),
            Some((1, TOKEN_COV)),
        ));
        // what the entry requires back: everything the exit held beyond the maker's proceeds when
        // its qty run out, else the prefund of the re-armed qty (funded by the filler if the exit
        // does not pay it)
        let back = if claim == k.exit_qty { x_value - claim * sell_proceeds(ip) } else { claim * ip.prefund };
        let back = back - if new_custody { ip.exit_carrier } else { 0 };
        // armed: reset with a new custody (no qty were left); an entry armed by update (1) with a band records its origin,
        // the entry UTXO's DAA (1_000), as a fill does
        let armed = if new_custody {
            0
        } else if ip.armed == 1 && ip.band_daa > 0 {
            1_000
        } else {
            ip.armed
        };
        let cont = k.cont.clone().unwrap_or(IfdAP { qty: ip.qty + claim, armed, ..ip.clone() });
        s.outputs.push(out(k.entry_value + back + k.cont_delta, spk_of(&ifda(&f.net, &cont)), Some((entry_in as u16, i))));
    }
    s.outputs.push(out(0, p2pk_spk(&taker), None));
    let last = s.outputs.len() - 1;
    if let Some(r) = refund_rpta {
        push_refunds(&mut s, &[(r, xp.maker)]);
    }
    balance(&mut s, last);
    s
}
/// A crafted P2SH input imitating a booked KobCondBid exit of `parent` (see the sell-side twin).
fn fake_exit_b(f: &Fx, parent: Hash, m: i64, value: i64) -> Inp {
    let tpl = condb_tpl(&f.net);
    let size = tpl.pre.len() + 417 + tpl.suf.len();
    let data_len = size - 6;
    let mut data = vec![0u8; data_len];
    // state span = redeem[1..418); parent at state [322..354) = redeem [323..355) = data [320..352)
    // the would-be extensionCommitment at state [118..150) = data [116..148) (a new custody takes it)
    data[116..148].copy_from_slice(&EXT);
    data[320..352].copy_from_slice(&parent.as_bytes());
    let mut redeem = vec![0x4d, (data_len & 0xff) as u8, (data_len >> 8) as u8];
    redeem.extend(data);
    redeem.extend([0x75, 0x75, 0x51]);
    assert_eq!(redeem.len(), size);
    let mut ss = vec![0x08];
    ss.extend(m.to_le_bytes());
    ss.extend(push(&redeem));
    Inp {
        entry: UtxoEntry::new(value as u64, pay_to_script_hash_script(&redeem), 2_000, false, None),
        role: Role::RawSs { ss, name: "fake.exit" },
        seq: 0,
    }
}

/// Repeat IFD, sell-first (KobIfdAsk entry, KobCondBid exits): booking, the sold-out entry that
/// waits without custody, re-arming into an existing or a new custody, sell-out leftovers, the
/// rptUntil fallback, stop-loss exits, close, and a three-cycle ledger with exact accounting.
#[test]
fn v2_buy_repeat_ifd_positive() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_a);

    run_ok(
        n,
        &with_name(
            rpta_fill(&f, &RaKnobs::new(10, 4, 21)),
            "RPB1 repeating sell-first IFO sells 4/10: booked exit (rptPrice, rptPre), rptAmount 21 -> 17",
        ),
    );
    run_ok(
        n,
        &with_name(
            rpta_fill(&f, &RaKnobs::new(6, 6, 17)),
            "RPB2 repeating entry sold out 6/6: it stays with amountLeft 0 and no custody (keeps the custody carrier)",
        ),
    );
    run_ok(n, &with_name(rpta_fill(&f, &RaKnobs::new(10, 4, 1)), "RPB3 last cycle: the re-arms are used up, plain exit"));
    run_ok(
        n,
        &with_name(
            rpta_fill(&f, &RaKnobs { t: 7_000, ..RaKnobs::new(10, 4, 21) }),
            "RPB3b the fill's time argument t does not date the cycle",
        ),
    );
    run_ok(
        n,
        &with_name(
            rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 3)),
            "RPB4 booked exit buys back 3/4 on its take-profit: 3 qty join the entry's custody (6 -> 9) with 3 prefunds, maker keeps the profit",
        ),
    );
    run_ok(
        n,
        &with_name(
            rpta_merge(&f, &MergeBKnobs::new(&f, 0, 4, 4)),
            "RPB5 booked exit buys back 4/4: a new 4-whole custody for the empty entry, the exit's leftovers come back",
        ),
    );
    let mut stop_ip = rpta_p(&f, 0, 21);
    stop_ip.entry_stop = 260_000_000;
    stop_ip.armed = 1;
    run_ok(
        n,
        &with_name(
            rpta_merge(&f, &MergeBKnobs { entry: stop_ip.clone(), ..MergeBKnobs::new(&f, 0, 4, 4) }),
            "RPB5b an armed sell-stop entry with no qty left re-arms unarmed",
        ),
    );
    let until = EXPIRY.min(1_000 + MAX_IDLE);
    run_ok(
        n,
        &with_name(
            rpta_merge(&f, &MergeBKnobs { with_entry: false, lock_time: until as u64, ..MergeBKnobs::new(&f, 0, 4, 4) }),
            "RPB6 from rptUntil a booked exit may take profit without its entry (tokens to the maker)",
        ),
    );
    let mut sl = booked_exit_b(&rpta_p(&f, 0, 21), 4, 0);
    sl.armed = 1;
    run_ok(
        n,
        &with_name(
            rpta_merge(&f, &MergeBKnobs { exit: Some(sl), leg: 1, with_entry: false, ..MergeBKnobs::new(&f, 0, 4, 4) }),
            "RPB7 stop-loss of a booked exit: plain delivery to the maker, no re-arm",
        ),
    );
    // close: an empty repeating entry is refunded at its soft expiry.
    let e = rpta_p(&f, 0, 1);
    let s = Scn {
        name: "RPB8 close: an empty repeating entry (no custody) is refunded at its soft expiry".into(),
        inputs: vec![call(&ifda(n, &e), "close", vec![], "ifda.close", 2 * CARRIER, cov(RPTA_ENTRY), (EXPIRY - 1_000) as u64)],
        outputs: vec![out(2 * CARRIER - REFUND_TIP, p2pk_spk(&m), None)],
        lock_time: EXPIRY as u64,
        payload: vec![],
    };
    run_ok(n, &s);

    // Three cycles of a 4-whole position (rptAmount 9), fills and take-profits at the limits, values
    // carried forward: the entry and its custody are restored exactly after every cycle.
    let ip0 = rpta_p(&f, 4, 9);
    let v0 = CARRIER + 4 * (ip0.prefund + ip0.exit_carrier);
    let spend_token = bid_all_in(1, ip0.exit.tp, ip0.exit.tip);
    let profit_token = sell_proceeds(&ip0) - spend_token;
    let mut v = v0;
    let mut rpt = 9;
    let mut maker_total = 0;
    for cycle in 1..=3 {
        let booked = rpt > 4;
        let s = rpta_fill(&f, &RaKnobs { value: v, ..RaKnobs::new(4, 4, rpt) });
        run_ok(
            n,
            &with_name(
                s.clone(),
                &format!("RPB9 ledger cycle {cycle}: entry sells 4/4 (value {v}, rptAmount {rpt}, booked {booked})"),
            ),
        );
        v = s.outputs[1].value as i64;
        assert_eq!(v, v0 - 4 * ip0.prefund - ip0.exit_carrier + CARRIER, "entry after its fill keeps the custody carrier");
        let x_value = s.outputs[0].value as i64;
        assert_eq!(
            x_value,
            4 * (sell_proceeds(&ip0) + ip0.prefund) + ip0.exit_carrier,
            "exit funded with proceeds + prefund + carrier"
        );
        if booked {
            rpt -= 4;
            let mut mk = MergeBKnobs::new(&f, 0, 4, 4);
            mk.entry = rpta_p(&f, 0, rpt);
            mk.entry_value = v;
            let s = rpta_merge(&f, &mk);
            run_ok(n, &with_name(s.clone(), &format!("RPB9 ledger cycle {cycle}: take-profit buys back 4/4 and re-arms the entry")));
            let cont = s.outputs.iter().find(|o| o.covenant.as_ref().is_some_and(|b| b.covenant_id == cov(RPTA_ENTRY))).unwrap();
            let custody = s
                .outputs
                .iter()
                .find(|o| o.script_public_key == n.t.spk(4 * WHOLE, &cov(RPTA_ENTRY).as_bytes(), SCHEME_COVID))
                .unwrap();
            v = cont.value as i64;
            assert_eq!(v + custody.value as i64, v0 + CARRIER, "entry value + custody carrier restored after cycle {cycle}");
            assert_eq!(v, v0, "entry value restored exactly after cycle {cycle}");
            assert_eq!(s.outputs[0].value as i64, 4 * profit_token, "maker profit of cycle {cycle}");
            maker_total += s.outputs[0].value as i64;
        } else {
            let mut mk = MergeBKnobs::new(&f, 0, 4, 4);
            mk.exit = Some(ip0.exit.with_qty(4));
            mk.with_entry = false;
            let s = rpta_merge(&f, &mk);
            run_ok(n, &with_name(s.clone(), &format!("RPB9 ledger cycle {cycle}: plain take-profit, tokens back to the maker")));
            // the sell-out returns the KAS beyond the delivery carrier in the maker's own output (the refund)
            let refunds: i64 =
                s.outputs[1..].iter().filter(|o| o.script_public_key == p2pk_spk(&pk(&f.maker_a))).map(|o| o.value as i64).sum();
            maker_total += s.outputs[0].value as i64 + refunds;
        }
    }
    assert_eq!(
        maker_total,
        2 * 4 * profit_token + 4 * (sell_proceeds(&ip0) + ip0.prefund) + ip0.exit_carrier - 4 * spend_token,
        "maker receipts over 3 cycles"
    );
    println!("LEDGER-B v0={v0} profit/whole={profit_token} maker_total={maker_total}");
}

/// Single-lever attacks on repeat IFD, sell-first (see v2_repeat_ifd_attacks); NRPB36: the committed exit quotes at
/// the entry's scale.
#[test]
fn v2_buy_repeat_ifd_attacks() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_a);
    let i = cov(RPTA_ENTRY);
    let taker = pk(&f.taker);
    let tk = &n.t;
    let ip21 = rpta_p(&f, 10, 21);

    // ---- booking (entry fill)
    let bad = |k: RaKnobs, name: &str| run_bad(n, &with_name(rpta_fill(&f, &k), name), 0);
    let base = || RaKnobs::new(10, 4, 21);
    let until = EXPIRY.min(1_000 + MAX_IDLE);
    bad(RaKnobs { exit_rpt: Some(([0; 32], 0, 0, 0)), ..base() }, "NRPB1 booked exit written as a plain exit (re-arm skipped)");
    bad(
        RaKnobs { exit_rpt: Some((i.as_bytes(), sell_proceeds(&ip21), ip21.prefund, until)), ..RaKnobs::new(10, 4, 4) },
        "NRPB2 exit booked although the re-arms are exhausted",
    );
    bad(RaKnobs { next_rpt: Some(21), ..base() }, "NRPB3 continuation keeps rptAmount (cycle count not decremented)");
    bad(
        RaKnobs { exit_rpt: Some((i.as_bytes(), sell_proceeds(&ip21) + 1, ip21.prefund, until)), ..base() },
        "NRPB4 exit's rptPrice raised by 1 sompi (maker overpaid from the prefund)",
    );
    bad(
        RaKnobs { exit_rpt: Some((i.as_bytes(), sell_proceeds(&ip21), ip21.prefund - 1, until)), ..base() },
        "NRPB4b exit's rptPre lowered by 1 sompi (prefund skimmed every cycle)",
    );
    bad(
        RaKnobs { exit_rpt: Some((i.as_bytes(), sell_proceeds(&ip21), ip21.prefund, until - 1)), ..base() },
        "NRPB5 exit's rptUntil shortened",
    );
    bad(
        RaKnobs { t: 5_000, exit_rpt: Some((i.as_bytes(), sell_proceeds(&ip21), ip21.prefund, until + 4_000)), ..base() },
        "NRPB6 exit's rptUntil dated by the filler's t instead of the entry UTXO's DAA",
    );
    bad(
        RaKnobs::new(10, 4, 4),
        "NRPB6b a fill of 4 qty with re-arms left (at least a minimum fill): a plain exit would leave them unused",
    );
    bad(
        RaKnobs { terminate: true, ..RaKnobs::new(6, 6, 17) },
        "NRPB7 repeating entry terminated when sold out (everything to the exit)",
    );
    bad(RaKnobs { cont_delta: -1, ..RaKnobs::new(6, 6, 17) }, "NRPB8 sold-out repeating entry: custody carrier skimmed by 1 sompi");

    // ---- take-profit / merge (exit side)
    let mb = |k: MergeBKnobs, name: &str, at: usize| run_bad(n, &with_name(rpta_merge(&f, &k), name), at);
    mb(
        MergeBKnobs { with_entry: false, ..MergeBKnobs::new(&f, 0, 4, 4) },
        "NRPB10 booked exit takes profit without re-arming its entry (before rptUntil)",
        0,
    );
    mb(
        MergeBKnobs { maker_delta: -1, ..MergeBKnobs::new(&f, 6, 4, 3) },
        "NRPB11 maker's profit short by 1 sompi on a re-arming buy-back",
        0,
    );
    mb(
        MergeBKnobs { exit_delta: -1, ..MergeBKnobs::new(&f, 6, 4, 3) },
        "NRPB12 exit keeps 1 sompi less than its remaining qty' proceeds + prefund",
        0,
    );
    let mut sl = booked_exit_b(&rpta_p(&f, 0, 21), 4, 0);
    sl.armed = 1;
    mb(
        MergeBKnobs { exit: Some(sl), leg: 1, ..MergeBKnobs::new(&f, 0, 4, 4) },
        "NRPB13 stop-loss buy-back re-arms its entry (attacker-funded qty for stopped-out cycle)",
        0,
    );
    // Two booked exits; the entry names only the first. The second pays the maker the profit, the
    // seller keeps both its tokens and the buy-back money, and its leftovers go to the filler.
    let mut s = rpta_merge(&f, &MergeBKnobs::new(&f, 0, 4, 4));
    let last = s.outputs.len() - 1;
    s.outputs.truncate(last);
    let b_in = s.inputs.len();
    let x2 = booked_exit_b(&rpta_p(&f, 0, 21), 4, 0);
    let x2_value = 4 * (sell_proceeds(&ip21) + ip21.prefund) + ip21.exit_carrier;
    s.inputs.push(call(
        &condb(n, &x2),
        "settle",
        vec![nb(4 * WHOLE), iv(1), iv(0), iv(0), iv(0)],
        "condb.settle",
        x2_value,
        cov(0xe2),
        2_000,
    ));
    while s.outputs.len() < b_in {
        s.outputs.push(out(0, p2pk_spk(&taker), None));
    }
    s.outputs.push(out(4 * x2.rpt_price - bid_all_in(4, x2.tp, x2.tip), p2pk_spk(&m), None));
    s.outputs.push(out(0, p2pk_spk(&taker), None));
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    run_bad(
        n,
        &with_name(
            s,
            "NRPB14 double re-arm: a second booked exit rides on the first one's merge (buy-back money and leftovers skimmed)",
        ),
        b_in,
    );

    // ---- merge (entry side)
    mb(
        MergeBKnobs { cont_delta: -1, ..MergeBKnobs::new(&f, 6, 4, 3) },
        "NRPB15 partial buy-back: entry re-armed 1 sompi short of 3 prefunds",
        2,
    );
    mb(
        MergeBKnobs { cont_delta: -1, ..MergeBKnobs::new(&f, 0, 4, 4) },
        "NRPB16 sell-out buy-back: the exit's leftovers skimmed by 1 sompi",
        2,
    );
    mb(
        MergeBKnobs { custody_delta: -1, ..MergeBKnobs::new(&f, 0, 4, 4) },
        "NRPB16b new custody carries 1 sompi less than exitCarrier",
        2,
    );
    mb(MergeBKnobs { custody_delta: -1, ..MergeBKnobs::new(&f, 6, 4, 3) }, "NRPB16c existing custody's carrier skimmed by 1 sompi", 2);
    // the custody after the merge holds 8 qty, the ninth goes to the filler
    let mut s = with_name(
        rpta_merge(&f, &MergeBKnobs { custody_qty: Some(8), ..MergeBKnobs::new(&f, 6, 4, 3) }),
        "NRPB17 custody after the merge one whole short (8 instead of 9, one whole to the filler)",
    );
    set_leader_next(&mut s, 1, vec![tok_state(8 * WHOLE, &i.as_bytes(), SCHEME_COVID), tok_state(WHOLE, &taker, SCHEME_P2PK)]);
    s.outputs.push(out(CARRIER, tk.spk(WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    s.inputs.push(p2pk_in(&f.taker, 100 * KAS));
    let last = s.outputs.len() - 2;
    balance(&mut s, last);
    run_bad(n, &s, 2);
    mb(
        MergeBKnobs { custody_owner: Some(taker), ..MergeBKnobs::new(&f, 0, 4, 4) },
        "NRPB18 bought-back qty routed to the filler instead of the entry's custody",
        2,
    );
    let ip6 = rpta_p(&f, 6, 21);
    mb(
        MergeBKnobs { cont: Some(IfdAP { qty: 9, price: P255, ..ip6.clone() }), ..MergeBKnobs::new(&f, 6, 4, 3) },
        "NRPB19 re-arm with altered parameters (limit 2.50 -> 2.55)",
        2,
    );
    mb(
        MergeBKnobs { cont: Some(IfdAP { qty: 9, rpt: 99, ..ip6.clone() }), ..MergeBKnobs::new(&f, 6, 4, 3) },
        "NRPB19b re-arm refills the cycle count",
        2,
    );
    mb(
        MergeBKnobs { cont: Some(IfdAP { qty: 8, ..ip6.clone() }), ..MergeBKnobs::new(&f, 6, 4, 3) },
        "NRPB19c entry records fewer qty than its custody holds (6 + 2 instead of 6 + 3)",
        2,
    );
    mb(
        MergeBKnobs { entry: stop_ip_armed(&f), cont: Some(IfdAP { qty: 4, ..stop_ip_armed(&f) }), ..MergeBKnobs::new(&f, 0, 4, 4) },
        "NRPB19d an empty sell-stop entry re-arms still armed",
        2,
    );
    mb(
        MergeBKnobs { exit: Some(rpta_p(&f, 0, 21).exit.with_qty(4)), ..MergeBKnobs::new(&f, 0, 4, 4) },
        "NRPB20 entry re-arms from a plain exit of another order (attacker-funded tokens)",
        2,
    );
    // A crafted non-KobCondBid input imitating a booked exit of this entry (empty entry).
    let mut s = rpta_merge(&f, &MergeBKnobs::new(&f, 0, 4, 4));
    let x_value = s.inputs[0].entry.amount as i64;
    s.inputs[0] = fake_exit_b(&f, i, 4 * WHOLE, x_value);
    s.outputs[0].value = 0;
    s.outputs[0].script_public_key = p2pk_spk(&taker);
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    run_bad(n, &with_name(s, "NRPB21 entry re-arms from a crafted input imitating its booked exit (not a KobCondBid)"), 2);
    // Strays and custody stand-ins.
    let mut s = with_name(
        rpta_merge(&f, &MergeBKnobs::new(&f, 0, 4, 4)),
        "NRPB24 merge into an empty entry co-spends a 2-whole stray owned by it",
    );
    s.inputs.push(owned_tok(&f, 2, i, None));
    set_leader_next(&mut s, 1, vec![tok_state(4 * WHOLE, &i.as_bytes(), SCHEME_COVID), tok_state(2 * WHOLE, &taker, SCHEME_P2PK)]);
    s.outputs.push(out(CARRIER, tk.spk(2 * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    let last = s.outputs.len() - 2;
    balance(&mut s, last);
    run_bad(n, &s, 2);
    let mut s = with_name(
        rpta_merge(&f, &MergeBKnobs::new(&f, 0, 4, 4)),
        "NRPB24b merge into an empty entry uses a 2-whole stray owned by it as the template source",
    );
    s.inputs.push(owned_tok(&f, 2, i, None));
    set_leader_next(&mut s, 1, vec![tok_state(4 * WHOLE, &i.as_bytes(), SCHEME_COVID), tok_state(2 * WHOLE, &taker, SCHEME_P2PK)]);
    s.outputs.push(out(CARRIER, tk.spk(2 * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    let stray_in = s.inputs.len() - 1;
    set_arg(&mut s, 2, 1, iv(stray_in as i64));
    let last = s.outputs.len() - 2;
    balance(&mut s, last);
    run_bad(n, &s, 2);
    let mut s = with_name(
        rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 3)),
        "NRPB25 a 7-whole stray owned by the entry stands in for its 6-whole custody (the extra whole to the filler)",
    );
    s.inputs[3] = owned_tok(&f, 7, i, None);
    set_leader_next(&mut s, 1, vec![tok_state(9 * WHOLE, &i.as_bytes(), SCHEME_COVID), tok_state(WHOLE, &taker, SCHEME_P2PK)]);
    s.outputs.push(out(CARRIER, tk.spk(WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    s.inputs.push(p2pk_in(&f.taker, 100 * KAS));
    let last = s.outputs.len() - 2;
    balance(&mut s, last);
    run_bad(n, &s, 2);

    // ---- the merge requires the exit to be exactly one this entry books (terms, parent,
    // rptPrice, rptPre), run by its settle with n = m, and never costs the entry
    let atk = pk(&f.taker);
    let x = CondBP { maker: atk, ..booked_exit_b(&rpta_p(&f, 6, 21), 4, 0) };
    let mut s = rpta_merge(&f, &MergeBKnobs { exit: Some(x), ..MergeBKnobs::new(&f, 6, 4, 3) });
    s.outputs[0].script_public_key = p2pk_spk(&atk);
    run_bad(n, &with_name(s, "NRPB29 look-alike exit of another maker (parent = this entry) re-arms the entry"), 2);
    let x = CondBP { rpt_pre: ip6.prefund - 1, ..booked_exit_b(&rpta_p(&f, 6, 21), 4, 0) };
    mb(
        MergeBKnobs { exit: Some(x), ..MergeBKnobs::new(&f, 6, 4, 3) },
        "NRPB30 look-alike exit with another rptPre (prefund - 1) re-arms the entry",
        2,
    );
    // an underfunded look-alike (1000 sompi) sells out: the entry would keep (entry + exit -
    // proceeds), which is below the entry's own value
    let mut s = rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 4));
    let x_value = s.inputs[0].entry.amount as i64;
    s.inputs[0].entry.amount = 1_000;
    let e_out = s.outputs.len() - 2;
    let old_floor = s.outputs[e_out].value as i64 - x_value + 1_000;
    s.outputs[e_out].value = old_floor as u64;
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    run_bad(n, &with_name(s, "NRPB31 underfunded look-alike exit sells out: the entry keeps less than its own value"), 2);
    // the exit is cancelled by its maker beside a merge that claims 3 qty: only its settle may name the merge
    let mut s = rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 3));
    let xp = booked_exit_b(&rpta_p(&f, 6, 21), 4, 0);
    let x_value = s.inputs[0].entry.amount as i64;
    s.inputs[0] = call(&condb(n, &xp), "cancel", vec![Arg::Sig(f.maker_a, 0x01)], "condb.cancel", x_value, cov(RPTA_EXIT), 2_000);
    s.outputs[0] = out(0, p2pk_spk(&m), None);
    s.outputs[1] = out(0, p2pk_spk(&m), None);
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    run_bad(n, &with_name(s, "NRPB32 exit cancelled beside a merge of 3 qty (the merge is not its settle)"), 2);
    // ... or armed by update next to a bid fill (touch, v2.6): an update sigscript [ev, tk, tag, redeem] is no settle
    let mut s = rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 3));
    let x_value = s.inputs[0].entry.amount as i64;
    s.inputs[0] = call(&condb(n, &xp), "update", vec![iv(0), iv(-1)], "condb.update", x_value, cov(RPTA_EXIT), 2_000);
    s.outputs[0] = out(0, p2pk_spk(&m), None);
    s.outputs[1] = out(x_value, spk_of(&condb(n, &xp.armed())), Some((0, cov(RPTA_EXIT))));
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    let (ei, _) = add_ev(&f, &mut s, &Ev::bid(285_000_000));
    set_arg(&mut s, 0, 0, iv(ei));
    run_bad(n, &with_name(s, "NRPB33 exit armed by update beside a merge of 3 qty (an update is not its settle)"), 2);
    // ... or refunded with a sigscript that starts with 0x08 || m, as its settle of m would (H1, the twin of the sell side's
    // NRP23 / V3IB06): the entry reads a booked exit that settled m and passes; the exit's own refund refuses (due: lock time
    // at its expiry). With bought == 0 it allows no token input, and refund() takes no argument (the 8-byte push is an extra
    // item), so a refund never sits beside a merge
    let refund8 = |x: &CondBP, x_value: i64| {
        let mut inp = refund_push_ev(&condb(n, x), 3 * WHOLE, x_value, cov(RPTA_EXIT), 2_000);
        if let Role::RawSs { name, .. } = &mut inp.role {
            *name = "condb.refund8";
        }
        let mut s = rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 3));
        s.inputs[0] = inp;
        s.outputs[0] = out(x_value - REFUND_TIP, p2pk_spk(&m), None);
        s.outputs[1] = out(0, p2pk_spk(&m), None);
        s.inputs.push(p2pk_in(&f.taker, 1000 * KAS));
        s.lock_time = EXPIRY as u64;
        let last = s.outputs.len() - 1;
        balance(&mut s, last);
        s
    };
    let x_value = rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 3)).inputs[0].entry.amount as i64;
    let s = refund8(&xp, x_value);
    run_bad(n, &with_name(s, "NRPB37 exit refunded with its sigscript pushed as 0x08 || m beside a merge of 3 qty (H1)"), 0);
    // the same with a hand-made exit holding bought units (mode 1, bought 1 whole): the refund that reads its custody input
    // still takes no argument and allows that one token input only (the entry also refuses its delivery block)
    let s = refund8(&CondBP { mode: 1, bought: WHOLE, ..xp.clone() }, x_value);
    run_bad(n, &with_name(s, "NRPB37b exit of mode 1 holding 1 whole refunded with 0x08 || m beside a merge of 3 qty (H1)"), 0);
    // The other direction: a re-arming take-profit names, as its merge, its sell-stop entry's arming update next to an
    // ask fill: the exit's whole budgets would leak to the filler. (The merge is laid out for an empty entry; the entry that
    // is armed instead still holds qty, since update arms only an entry with qty to fill.)
    let stop_e = IfdAP { entry_stop: 260_000_000, ..rpta_p(&f, 0, 21) };
    let mut s = rpta_merge(&f, &MergeBKnobs { entry: stop_e.clone(), ..MergeBKnobs::new(&f, 0, 4, 3) });
    let stop_e = IfdAP { qty: 6, ..stop_e };
    let ev_in = 2;
    let e_value = s.inputs[ev_in].entry.amount as i64;
    s.inputs[ev_in] = call(&ifda(n, &stop_e), "update", vec![iv(0), iv(0)], "ifda.update", e_value, cov(RPTA_ENTRY), 1_000);
    let ci = s.outputs.iter().position(|o| o.covenant.as_ref().is_some_and(|b| b.covenant_id == cov(RPTA_ENTRY))).unwrap();
    s.outputs[ci] = out(e_value, spk_of(&ifda(n, &IfdAP { armed: 1, ..stop_e.clone() })), Some((ev_in as u16, cov(RPTA_ENTRY))));
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    let (ei, ti) = add_ev(&f, &mut s, &Ev::ask(255_000_000));
    set_arg(&mut s, ev_in, 0, iv(ei));
    set_arg(&mut s, ev_in, 1, iv(ti));
    run_bad(n, &with_name(s, "NRPB34 re-arming take-profit names its entry's arming update as the merge (budgets leak)"), 0);

    // ---- close
    let e0 = rpta_p(&f, 0, 1);
    let close = |e: &IfdAP, lock: u64, name: &str| Scn {
        name: name.into(),
        inputs: vec![call(&ifda(n, e), "close", vec![], "ifda.close", 2 * CARRIER, i, (EXPIRY - 1_000) as u64)],
        outputs: vec![out(2 * CARRIER - REFUND_TIP, p2pk_spk(&m), None)],
        lock_time: lock,
        payload: vec![],
    };
    run_bad(
        n,
        &close(&rpta_p(&f, 3, 1), EXPIRY as u64, "NRPB26 close of an entry that still has qty (its custody would be orphaned)"),
        0,
    );
    run_bad(n, &close(&e0, EXPIRY as u64 - 1, "NRPB27 close before the soft expiry"), 0);
    let mut s = close(&e0, EXPIRY as u64, "NRPB28 close co-spends a stray owned by the entry");
    s.inputs.push(owned_tok(&f, 2, i, Some(vec![tok_state(2 * WHOLE, &taker, SCHEME_P2PK)])));
    s.outputs.push(out(CARRIER, tk.spk(2 * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    run_bad(n, &s, 0);

    // ---- a merge into a stop entry armed by update and not filled yet keeps its band origin (the armed UTXO's DAA)
    let ae = IfdAP { entry_stop: 260_000_000, band_daa: 300, armed: 1, ..rpta_p(&f, 6, 21) };
    let k = MergeBKnobs { entry: ae.clone(), ..MergeBKnobs::new(&f, 6, 4, 3) };
    run_ok(
        n,
        &with_name(rpta_merge(&f, &k), "RPB10 merge into an armed, unfilled stop entry: the continuation records its band origin"),
    );
    let s = rpta_merge(&f, &MergeBKnobs { cont: Some(IfdAP { qty: 9, ..ae.clone() }), ..k.clone() });
    run_bad(n, &with_name(s, "NRPB35 merge into an armed, unfilled stop entry keeps armed = 1 (its band auction restarts)"), 2);

    // ---- the committed exit quotes at the entry's scale: an entry whose exitState (and so its booked exit) quotes at
    // scale 999 instead of 1000. The exit computes its re-arm at its own scale (the maker's profit and what it keeps),
    // the entry its merge floor at its own; every output is laid out as each side computes it, so only the entry's
    // scale check refuses the merge (the two would round the merge differently)
    let xs = 999;
    let mut k = MergeBKnobs::new(&f, 6, 4, 3);
    k.entry.exit.scale = xs;
    let mut s = rpta_merge(&f, &k);
    let xp = booked_exit_b(&k.entry, 4, 0);
    assert_eq!(xp.scale, xs);
    let q = |r: i64, up: bool| quote_of(3 * WHOLE, r, xs, if up { Round::Up } else { Round::Down }).expect("quote");
    let x_value = s.inputs[0].entry.amount as i64;
    s.outputs[0].value = (q(xp.rpt_price, true) - q(xp.tp + xp.tip, false)) as u64;
    s.outputs[1].value = (x_value - q(xp.rpt_price, true) - q(xp.rpt_pre, true)) as u64;
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    run_bad(n, &with_name(s, "NRPB36 merge of a booked exit whose committed exit quotes at another scale (999, the entry 1000)"), 2);
}
/// An armed repeating sell-stop entry (stop 2.60, limit 2.50) with no qty left.
fn stop_ip_armed(f: &Fx) -> IfdAP {
    let mut p = rpta_p(f, 0, 21);
    p.entry_stop = 260_000_000;
    p.armed = 1;
    p
}

// ================================================================ protocol v3 (base units, rounding, minFill, tip, merge)

/// A plain KobCondBid LIMIT-leg fill in BASE units (no stop, no evidence): amountLeft `al`, fills `n`
/// base units at the limit price, with minFill `mf`. The order terminates when `n == al`, else continues.
fn condb_fill_base(f: &Fx, al: i64, n: i64, mf: i64) -> Scn {
    let c = cov(0xe1);
    // tp chosen so (tp + tip) % scale == 1: the spend floor differs from the ceil at a non-multiple fill
    let cp = CondBP { qty_base: Some(al), min_fill: mf, tp: 200_000_001, stop: 0, slip_bps: 0, ..CondBP::oco(pk(&f.maker_b)) };
    let order = condb(&f.net, &cp);
    let taker = pk(&f.taker);
    let rate = cp.tp + cp.tip; // limit leg (leg 0)
    let v = quote_up(al, rate) + DC; // escrow: enough for the whole amount plus the delivery carrier
    let spend = q_dn(n, rate);
    let cont = n < al;
    let mut s = Scn {
        name: "condb base fill".into(),
        inputs: vec![
            call(&order, "settle", vec![nb(n), iv(1), iv(0), iv(0), iv(0)], "condb.settle", v, c, 2_000),
            tok_in(
                &f.net.t,
                CARRIER,
                n,
                &taker,
                SCHEME_P2PK,
                TOKEN_COV,
                Some(vec![tok_state(n, &cp.maker, SCHEME_P2PK)]),
                Wit::P2pk(f.taker),
                1_000,
            ),
        ],
        outputs: vec![out(if cont { DC } else { v - spend }, f.net.t.spk(n, &cp.maker, SCHEME_P2PK), Some((1, TOKEN_COV)))],
        lock_time: NOW,
        payload: vec![],
    };
    if cont {
        let next = CondBP { qty_base: Some(al - n), ..cp.clone() };
        s.outputs.push(out(v - spend - DC, spk_of(&condb(&f.net, &next)), Some((0, c))));
    }
    s.outputs.push(out(spend + CARRIER - NET_FEE, p2pk_spk(&taker), None));
    s
}

/// A plain KobIfdAsk entry fill in BASE units: custody `have`, sells `n` base units (exit amountLeft = n),
/// minFill `mf`. The entry continues when `n < have`, else sells out.
fn ifda_fill_base(f: &Fx, have: i64, n: i64, mf: i64) -> Scn {
    let t = &f.net.t;
    let i = cov(0xf1);
    // price - tip and prefund both % scale == 1: ceil differs from floor at a non-multiple fill
    let ip = IfdAP { price: P250 + 1, prefund: IFDA_PREFUND + 1, qty_base: Some(have), min_fill: mf, ..ifda_p(f) };
    let value = CARRIER + quote_up(have, ip.prefund) + 2 * ip.exit_carrier;
    let entry = ifda(&f.net, &ip);
    let exit = condb(&f.net, &CondBP { qty_base: Some(n), ..ip.exit.clone() });
    let tpl = condb_tpl(&f.net);
    let taker = pk(&f.taker);
    let proceeds = q_up(n, ip.price - ip.tip);
    let pre = q_up(n, ip.prefund);
    let rest = have - n;
    let mut next = vec![];
    if rest > 0 {
        next.push(tok_state(rest, &i.as_bytes(), SCHEME_COVID));
    }
    next.push(tok_state(n, &taker, SCHEME_P2PK));
    let mut outputs = vec![];
    if rest > 0 {
        outputs.push(out(proceeds + pre + ip.exit_carrier, spk_of(&exit), None));
        let cont = ifda(&f.net, &IfdAP { qty_base: Some(rest), ..ip.clone() });
        outputs.push(out(value - pre - ip.exit_carrier, spk_of(&cont), Some((0, i))));
        outputs.push(out(CARRIER, t.spk(rest, &i.as_bytes(), SCHEME_COVID), Some((1, TOKEN_COV))));
    } else {
        outputs.push(out(proceeds + value + CARRIER, spk_of(&exit), None));
    }
    outputs.push(out(CARRIER, t.spk(n, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    outputs.push(out(1000 * KAS - proceeds - CARRIER - NET_FEE, p2pk_spk(&taker), None));
    let mut s = Scn {
        name: "ifda base fill".into(),
        inputs: vec![
            call(
                &entry,
                "settle",
                vec![
                    nb(n),
                    iv(1),
                    iv(if rest > 0 { 2 } else { 0 }),
                    iv(0),
                    Arg::V(bytes(&tpl.pre)),
                    Arg::V(bytes(&tpl.suf)),
                    iv(0),
                    iv(0),
                    iv(0),
                ],
                "ifda.settle",
                value,
                i,
                1_000,
            ),
            tok_in(t, CARRIER, have, &i.as_bytes(), SCHEME_COVID, TOKEN_COV, Some(next), Wit::CovId, 1_000),
            p2pk_in(&f.taker, 1000 * KAS),
        ],
        outputs,
        lock_time: NOW,
        payload: vec![],
    };
    regen(&mut s, 0, 0);
    s
}

/// A take-profit MERGE of a booked KobCondBid exit (leg 0, limit) by a KobIfdAsk entry that already holds a
/// custody, in BASE units. The exit holds `x` base units and the take-profit buys back `m` (m <= x). Output
/// deltas let an attack skim one sompi from the maker profit, the exit continuation, the entry continuation or
/// the new custody. Inputs: [0] exit, [1] seller tokens, [2] entry (merge), [3] entry custody.
#[allow(clippy::too_many_arguments)]
fn v3_merge_base(f: &Fx, x: i64, m: i64, maker_d: i64, exit_d: i64, cont_d: i64, custody_d: i64) -> Scn {
    let t = &f.net.t;
    let i = cov(RPTA_ENTRY);
    let c = cov(RPTA_EXIT);
    let mk = pk(&f.maker_a);
    let taker = pk(&f.taker);
    let entry_whole = 6;
    // price - tip and prefund both % scale == 1, so ceil differs from floor at a non-multiple merge amount
    let ip = IfdAP { price: P250 + 1, prefund: IFDA_PREFUND + 1, ..rpta_p(f, entry_whole, 21) };
    let rate = sell_proceeds(&ip); // price - tip
    let xp = CondBP {
        qty_base: Some(x),
        parent: i.as_bytes(),
        rpt_price: rate,
        rpt_pre: ip.prefund,
        rpt_until: EXPIRY.min(1_000 + MAX_IDLE),
        ..ip.exit.clone()
    };
    let x_value = q_up(x, rate) + q_up(x, ip.prefund) + ip.exit_carrier;
    let entry_in = CARRIER + entry_whole * (ip.prefund + IFDA_EXIT_CARRIER);
    let spend = q_dn(m, xp.tp + xp.tip);
    let proceeds = q_up(m, rate);
    let rest = x - m;
    let custody_base = entry_whole * WHOLE + m;
    let next = vec![tok_state(custody_base, &i.as_bytes(), SCHEME_COVID)];
    let mut s = Scn {
        name: "v3 merge base".into(),
        inputs: vec![
            call(&condb(&f.net, &xp), "settle", vec![nb(m), iv(1), iv(0), iv(0), iv(0)], "condb.settle", x_value, c, 2_000),
            tok_in(t, CARRIER, m, &taker, SCHEME_P2PK, TOKEN_COV, Some(next), Wit::P2pk(f.taker), 1_500),
        ],
        outputs: vec![out(proceeds - spend + maker_d, p2pk_spk(&mk), None)],
        lock_time: NOW,
        payload: vec![],
    };
    if rest > 0 {
        let keep = x_value - proceeds - q_up(m, ip.prefund);
        s.outputs.push(out(keep + exit_d, spk_of(&condb(&f.net, &CondBP { qty_base: Some(rest), ..xp.clone() })), Some((0, c))));
    }
    let entry_idx = s.inputs.len();
    let custody_out = s.outputs.len();
    s.inputs.push(call(
        &ifda(&f.net, &ip),
        "settle",
        vec![
            nb_merge(0, m),
            iv(entry_idx as i64 + 1),
            iv(custody_out as i64),
            iv(0),
            Arg::V(bytes(&[])),
            Arg::V(bytes(&[])),
            iv(0),
            iv(0),
            iv(0),
        ],
        "ifda.merge",
        entry_in,
        i,
        1_000,
    ));
    s.inputs.push(tok_in(t, CARRIER, entry_whole * WHOLE, &i.as_bytes(), SCHEME_COVID, TOKEN_COV, None, Wit::CovId, 1_000));
    s.outputs.push(out(CARRIER + custody_d, t.spk(custody_base, &i.as_bytes(), SCHEME_COVID), Some((1, TOKEN_COV))));
    let floor = {
        let base = entry_in + q_up(m, ip.prefund);
        if rest == 0 {
            base.max(entry_in + x_value - q_up(m, rate))
        } else {
            base
        }
    };
    let cont = IfdAP { qty_base: Some(custody_base), ..ip.clone() };
    s.outputs.push(out(floor + cont_d, spk_of(&ifda(&f.net, &cont)), Some((entry_idx as u16, i))));
    s.outputs.push(out(0, p2pk_spk(&taker), None));
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    s
}

/// minFill in base units (KobCondBid and KobIfdAsk): exactly minFill is accepted, one below it that does not
/// take the rest is refused, and a below-minFill fill that DOES take the rest is accepted.
#[test]
fn v3_buy_min_fill() {
    let f = fx();
    let n = &f.net;
    // KobCondBid: amountLeft 5000, minFill 1500 (non-multiple)
    run_ok(n, &with_name(condb_fill_base(&f, 5_000, 1_500, 1_500), "V3CB01 KobCondBid fill of exactly minFill (1500), rest remains"));
    run_bad(
        n,
        &with_name(condb_fill_base(&f, 5_000, 1_499, 1_500), "NV3CB01 KobCondBid fill below minFill that does not take the rest"),
        0,
    );
    run_ok(n, &with_name(condb_fill_base(&f, 1_200, 1_200, 1_500), "V3CB02 KobCondBid below-minFill fill that takes the rest"));
    // KobIfdAsk: custody 5000, minFill 1500
    run_ok(n, &with_name(ifda_fill_base(&f, 5_000, 1_500, 1_500), "V3IA01 KobIfdAsk fill of exactly minFill (1500), custody remains"));
    run_bad(n, &with_name(ifda_fill_base(&f, 5_000, 1_499, 1_500), "NV3IA01 KobIfdAsk fill below minFill that does not sell out"), 0);
    run_ok(n, &with_name(ifda_fill_base(&f, 1_200, 1_200, 1_500), "V3IA02 KobIfdAsk below-minFill fill that sells out"));
}

/// Maker-favour rounding at the boundary (base units, amounts not a multiple of the scale): the bid spend is
/// the floor and the ask-side proceeds / prefund are the ceil; one sompi on the maker-adverse side is refused.
#[test]
fn v3_buy_rounding() {
    let f = fx();
    let n = &f.net;
    // KobCondBid spend = floor(n * (legPrice + tip) / scale): n = 1500 base (1.5 whole), not a multiple
    run_ok(
        n,
        &with_name(condb_fill_base(&f, 1_500, 1_500, DEFAULT_MIN_FILL), "V3CB10 KobCondBid spend at exactly the floor (terminating)"),
    );
    let mut s = with_name(
        condb_fill_base(&f, 1_500, 1_500, DEFAULT_MIN_FILL),
        "NV3CB10 KobCondBid spend one sompi above the floor (delivery short)",
    );
    s.outputs[0].value -= 1;
    let l = s.outputs.len() - 1;
    s.outputs[l].value += 1;
    run_bad(n, &s, 0);
    let mut s = with_name(
        condb_fill_base(&f, 5_000, 1_500, DEFAULT_MIN_FILL),
        "NV3CB11 KobCondBid spend one sompi above the floor (continuation short)",
    );
    s.outputs[1].value -= 1;
    let l = s.outputs.len() - 1;
    s.outputs[l].value += 1;
    run_bad(n, &s, 0);
    // KobIfdAsk proceeds = ceil(n * (price - tip) / scale), pre = ceil(n * prefund / scale)
    run_ok(
        n,
        &with_name(ifda_fill_base(&f, 5_000, 1_500, DEFAULT_MIN_FILL), "V3IA10 KobIfdAsk proceeds + prefund at exactly the ceil"),
    );
    // proceeds ceil: the exit is one sompi short, the sompi goes to the taker
    let mut s = with_name(
        ifda_fill_base(&f, 5_000, 1_500, DEFAULT_MIN_FILL),
        "NV3IA10 KobIfdAsk exit one sompi short of ceil proceeds (sompi to the taker)",
    );
    s.outputs[0].value -= 1;
    let l = s.outputs.len() - 1;
    s.outputs[l].value += 1;
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);
    // prefund ceil: pre also sets the entry's continuation floor (in - pre - exitCarrier), so the attack moves
    // the sompi from the exit into the entry continuation (outputs: [0] exit, [1] entry continuation)
    let mut s = with_name(
        ifda_fill_base(&f, 5_000, 1_500, DEFAULT_MIN_FILL),
        "NV3IA11 KobIfdAsk exit one sompi short of ceil prefund (sompi kept by the entry)",
    );
    s.outputs[0].value -= 1;
    s.outputs[1].value += 1;
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);
}

/// The tip never exceeds the price (KobIfdAsk price >= tip), including a sell-stop entry whose auction price is
/// above `price` but still below `tip`.
#[test]
fn v3_buy_tip() {
    let f = fx();
    let n = &f.net;
    // price == tip is the boundary (accepted); price < tip is refused.
    let edge = IfdAP { price: TIP, tip: TIP, prefund: 0, exit: CondBP { tp: TIP, ..ifda_exit(pk(&f.maker_a)) }, ..ifda_p(&f) };
    run_ok(n, &with_name(ifda_fill_at_tip(&f, &edge, 10, 4, TIP), "V3IA20 KobIfdAsk with price == tip (boundary) fills"));
    let below = IfdAP { price: TIP - 1, ..edge.clone() };
    run_bad(
        n,
        &with_name(ifda_fill_at_tip(&f, &below, 10, 4, TIP - 1), "NV3IA20 KobIfdAsk limit entry with price < tip is unfillable"),
        0,
    );
    // sell-stop entry: auction price p = entryStop (> price) but price < tip, so the booked exit's rptPrice would be negative
    let stop = IfdAP { price: TIP - 1, entry_stop: TIP + 1, ..edge.clone() };
    let down = Ev::ask(TIP);
    run_bad(
        n,
        &with_name(
            ifda_fill_x(&f, &stop, 10, 4, IFDA_VALUE, TIP + 1, Some(&down), 0, 1),
            "NV3IA21 sell-stop entry: auction price above price, but price < tip",
        ),
        0,
    );
}

/// A KobIfdAsk entry fill at an auction/limit price `eff` with a price-tip edge order (uses ifda_fill_x shape).
fn ifda_fill_at_tip(f: &Fx, ip: &IfdAP, have: i64, n: i64, eff: i64) -> Scn {
    ifda_fill_x(f, ip, have, n, IFDA_VALUE, eff, None, 0, 0)
}

/// Overflow fails closed (no contract check: the engine fails the script on the overflowing product). A full
/// fill at the largest fitting amount validates; one more base unit, where the product overflows i64, fails
/// without the maker being paid less.
#[test]
fn v3_buy_overflow() {
    let f = fx();
    let n = &f.net;
    // rate = 1e12 sompi per whole token: products jump by 1e12 >> the carriers, so the largest fitting fill
    // leaves room for the carriers and one scale more overflows the covenant product q * rate (q = n / scale).
    let rate = 1_000_000_000_000i64;
    let q_ok = i64::MAX / rate; // largest q with q * rate <= i64::MAX
    let n_ok = q_ok * SCALE;
    // i128 spend/value, saturated to i64 (the overflow case never reads these: the covenant fails first)
    let spend_sat = |nn: i64| -> i64 { ((nn as i128 * rate as i128) / SCALE as i128).min(i64::MAX as i128) as i64 };

    // ---- KobCondBid: spend = floor(n * (tp + tip) / scale), tp + tip = rate
    let cp_rate = CondBP { tp: rate - TIP, tip: TIP, stop: 0, slip_bps: 0, ..CondBP::oco(pk(&f.maker_b)) };
    let condb_of = |al: i64, nn: i64| {
        let c = cov(0xe1);
        let order = condb(n, &CondBP { qty_base: Some(al), ..cp_rate.clone() });
        let taker = pk(&f.taker);
        let spend = spend_sat(nn);
        let v = spend.saturating_add(DC);
        let mut s = Scn {
            name: "condb overflow".into(),
            inputs: vec![
                call(&order, "settle", vec![nb(nn), iv(1), iv(0), iv(0), iv(0)], "condb.settle", v, c, 2_000),
                tok_in(
                    &f.net.t,
                    CARRIER,
                    nn,
                    &taker,
                    SCHEME_P2PK,
                    TOKEN_COV,
                    Some(vec![tok_state(nn, &cp_rate.maker, SCHEME_P2PK)]),
                    Wit::P2pk(f.taker),
                    1_000,
                ),
            ],
            outputs: vec![out(v.saturating_sub(spend), f.net.t.spk(nn, &cp_rate.maker, SCHEME_P2PK), Some((1, TOKEN_COV)))],
            lock_time: NOW,
            payload: vec![],
        };
        s.outputs.push(out(spend.saturating_add(CARRIER - NET_FEE), p2pk_spk(&taker), None));
        s
    };
    run_ok(n, &with_name(condb_of(n_ok, n_ok), "V3CB30 KobCondBid full fill at the largest fitting amount validates"));
    run_bad(
        n,
        &with_name(condb_of(n_ok + SCALE, n_ok + SCALE), "NV3CB30 KobCondBid one scale more overflows the quote and fails closed"),
        0,
    );

    // ---- KobIfdAsk: proceeds = ceil(n * (price - tip) / scale), price - tip = rate, prefund 0
    let ip = IfdAP { price: rate + TIP, tip: TIP, prefund: 0, ..ifda_p(&f) };
    let ifda_of = |have: i64, nn: i64| {
        let t = &f.net.t;
        let i = cov(0xf1);
        // the overflowing case is rejected by the covenant before any output is read, so modest placeholder
        // values keep the test's own i64 sums (balance / mass) from overflowing
        let proceeds = if nn > n_ok { 1000 * KAS } else { spend_sat(nn) };
        let value = CARRIER + ip.exit_carrier;
        let entry = ifda(&f.net, &IfdAP { qty_base: Some(have), ..ip.clone() });
        let exit = condb(&f.net, &CondBP { qty_base: Some(nn), ..ip.exit.clone() });
        let tpl = condb_tpl(&f.net);
        let taker = pk(&f.taker);
        let mut s = Scn {
            name: "ifda overflow".into(),
            inputs: vec![
                call(
                    &entry,
                    "settle",
                    vec![nb(nn), iv(1), iv(0), iv(0), Arg::V(bytes(&tpl.pre)), Arg::V(bytes(&tpl.suf)), iv(0), iv(0), iv(0)],
                    "ifda.settle",
                    value,
                    i,
                    1_000,
                ),
                tok_in(
                    t,
                    CARRIER,
                    have,
                    &i.as_bytes(),
                    SCHEME_COVID,
                    TOKEN_COV,
                    Some(vec![tok_state(nn, &taker, SCHEME_P2PK)]),
                    Wit::CovId,
                    1_000,
                ),
                p2pk_in(&f.taker, proceeds.saturating_add(20 * KAS)),
            ],
            outputs: vec![out(proceeds.saturating_add(value).saturating_add(CARRIER), spk_of(&exit), None)],
            lock_time: NOW,
            payload: vec![],
        };
        s.outputs.push(out(CARRIER, t.spk(nn, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
        s.outputs.push(out(0, p2pk_spk(&taker), None));
        let last = s.outputs.len() - 1;
        balance(&mut s, last);
        regen(&mut s, 0, 0);
        s
    };
    run_ok(n, &with_name(ifda_of(n_ok, n_ok), "V3IA30 KobIfdAsk sell-out at the largest fitting amount validates"));
    run_bad(
        n,
        &with_name(ifda_of(n_ok + SCALE, n_ok + SCALE), "NV3IA30 KobIfdAsk one scale more overflows the proceeds and fails closed"),
        0,
    );
}

/// Repeat-merge rounding and framing (protocol v3): the maker-favour ceils of the rearm (KobCondBid proceeds /
/// prefund) and of the entry's merge floor (KobIfdAsk prefund / sell-out), each one sompi short, are refused.
#[test]
fn v3_buy_merge_base() {
    let f = fx();
    let n = &f.net;
    // non-multiple amounts: x = 4500 base, partial m = 2500, sell-out m = 4500
    run_ok(n, &with_name(v3_merge_base(&f, 4_500, 2_500, 0, 0, 0, 0), "V3CB20 repeat merge (partial 2500/4500) at exact rounding"));
    // sell-out (no exit continuation: proceeds only sets the maker's floor there)
    run_bad(
        n,
        &with_name(
            v3_merge_base(&f, 4_500, 4_500, -1, 0, 0, 0),
            "NV3CB12 rearm (sell-out) maker profit one sompi short of ceil proceeds",
        ),
        0,
    );
    run_bad(
        n,
        &with_name(v3_merge_base(&f, 4_500, 2_500, 0, -1, 0, 0), "NV3CB13 rearm exit continuation one sompi short (ceil prefund)"),
        0,
    );
    run_bad(
        n,
        &with_name(
            v3_merge_base(&f, 4_500, 2_500, 0, 0, -1, 0),
            "NV3IA12 merge: entry continuation one sompi short of in + ceil(m*prefund)",
        ),
        2,
    );
    run_ok(n, &with_name(v3_merge_base(&f, 4_500, 4_500, 0, 0, 0, 0), "V3IA14 repeat merge (sell-out 4500) at exact rounding"));
    run_bad(
        n,
        &with_name(v3_merge_base(&f, 4_500, 4_500, 0, 0, -1, 0), "NV3IA13 merge sell-out: entry continuation one sompi short"),
        2,
    );
}

/// A repeating sell-first KobIfdAsk fill that BOOKS its exit (rptAmount > n), with price == tip (so proceeds
/// and prefund are zero and n can be driven to the MERGE_K boundary). The entry sells out (custody = n) and
/// continues empty-but-repeating; the exit is booked (parent = entry, rptPrice = rptPre = 0).
fn booking_fill(f: &Fx, n: i64, rpt: i64) -> Scn {
    let t = &f.net.t;
    let i = cov(0xf1);
    let mk = pk(&f.maker_a);
    let exit_params = CondBP { tp: TIP, stop: 0, slip_bps: 0, ..ifda_exit(mk) };
    let ip = IfdAP {
        price: TIP,
        tip: TIP,
        prefund: 0,
        exit_carrier: IFDA_EXIT_CARRIER,
        exit: exit_params.clone(),
        qty_base: Some(n),
        rpt_base: Some(rpt),
        ..ifda_p(f)
    };
    let value = CARRIER + IFDA_EXIT_CARRIER;
    let entry = ifda(&f.net, &ip);
    let xp = CondBP {
        qty_base: Some(n),
        parent: i.as_bytes(),
        rpt_price: 0,
        rpt_pre: 0,
        rpt_until: EXPIRY.min(1_000 + MAX_IDLE),
        ..exit_params
    };
    let exit = condb(&f.net, &xp);
    let tpl = condb_tpl(&f.net);
    let taker = pk(&f.taker);
    let entry_cont = IfdAP { qty_base: Some(0), rpt_base: Some(rpt - n), ..ip.clone() };
    let mut s = Scn {
        name: "booking fill".into(),
        inputs: vec![
            call(
                &entry,
                "settle",
                vec![nb(n), iv(1), iv(0), iv(0), Arg::V(bytes(&tpl.pre)), Arg::V(bytes(&tpl.suf)), iv(0), iv(0), iv(0)],
                "ifda.settle",
                value,
                i,
                1_000,
            ),
            tok_in(
                t,
                CARRIER,
                n,
                &i.as_bytes(),
                SCHEME_COVID,
                TOKEN_COV,
                Some(vec![tok_state(n, &taker, SCHEME_P2PK)]),
                Wit::CovId,
                1_000,
            ),
            p2pk_in(&f.taker, 1000 * KAS),
        ],
        outputs: vec![
            out(ip.exit_carrier, spk_of(&exit), None),
            out(value - ip.exit_carrier + CARRIER, spk_of(&ifda(&f.net, &entry_cont)), Some((0, i))),
            out(CARRIER, t.spk(n, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))),
            out(0, p2pk_spk(&taker), None),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    regen(&mut s, 0, 0);
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    s
}

/// Rewrites a first push of exactly 8 bytes (`0x08 ...`) into a NON-minimal 9-byte push (`0x09 ... 0x00`): the
/// pushed value's low 8 bytes are unchanged, so a merge that reads bytes [1..9) would still see the same value,
/// but the first byte is no longer the 0x08 that both merges require.
fn craft_non_minimal(ss: &[u8]) -> Vec<u8> {
    assert_eq!(ss[0], 0x08, "first push must be an 8-byte push");
    let mut out = vec![0x09];
    out.extend_from_slice(&ss[1..9]); // the 8 value bytes
    out.push(0x00); // one extra (high) byte so the push is 9 bytes but the value is unchanged
    out.extend_from_slice(&ss[9..]);
    out
}

/// A sell-out repeat merge (as v3_merge_base with m == x) where one counterparty's fill argument is pushed
/// non-minimally: `craft_exit` crafts the exit's settle (read by the entry), else the entry's merge (read by
/// the exit). Returns (scenario, the input index whose 0x08 check must reject it).
fn v3_merge_craft(f: &Fx, m: i64, craft_exit: bool) -> (Scn, usize) {
    let mut s = v3_merge_base(f, m, m, 0, 0, 0, 0);
    let ip = IfdAP { price: P250 + 1, prefund: IFDA_PREFUND + 1, ..rpta_p(f, 6, 21) };
    let xp = CondBP {
        qty_base: Some(m),
        parent: cov(RPTA_ENTRY).as_bytes(),
        rpt_price: sell_proceeds(&ip),
        rpt_pre: ip.prefund,
        rpt_until: EXPIRY.min(1_000 + MAX_IDLE),
        ..ip.exit.clone()
    };
    if craft_exit {
        let real = entry_ss(&condb(&f.net, &xp), "settle", &[bytes(&m.to_le_bytes()), int(1), int(0), int(0), int(0)]);
        s.inputs[0].role = Role::RawSs { ss: craft_non_minimal(&real), name: "exit.nonmin" };
        (s, 2) // the entry (input 2) reads the exit and must reject on its 0x08 check
    } else {
        let mut mb = m.to_le_bytes();
        mb[7] |= 0x80; // the merge value -(0 * MERGE_K + m) = -m
        let real = entry_ss(
            &ifda(&f.net, &ip),
            "settle",
            &[bytes(&mb), int(3), int(1), int(0), bytes(&[]), bytes(&[]), int(0), int(0), int(0)],
        );
        s.inputs[2].role = Role::RawSs { ss: craft_non_minimal(&real), name: "entry.nonmin" };
        (s, 0) // the exit (input 0) reads the entry pin and must reject on its 0x08 check
    }
}

/// Repeat-merge framing (protocol v3): the booking amount stays below MERGE_K (2^53), the largest merge
/// argument round-trips, an exit's update may not run next to its repeat entry (the parent guard), each
/// merge requires the other input's fill argument to start with the 8-byte push 0x08 (both directions), and a
/// re-arming take-profit stays below MERGE_K (n >= 2^53 would alias the merge argument of the next input, NV3CB43).
#[test]
fn v3_buy_merge_push() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_a);

    // V3IA32: the largest merge argument -(k * 2^53 + m), k = 999, m = 2^53 - 1, round-trips to (k, m).
    // (k = 999 as a live input index would need 1000 inputs; here the argument encoding is verified.)
    let magnitude = 999i64 * MERGE_K + (MERGE_K - 1);
    assert!(magnitude > 0 && magnitude < i64::MAX, "merge magnitude fits a signed 8-byte script number");
    assert_eq!(magnitude / MERGE_K, 999, "V3IA32 decodes k = 999");
    assert_eq!(magnitude % MERGE_K, MERGE_K - 1, "V3IA32 decodes m = 2^53 - 1");
    println!("MERGE-ARG V3IA32 -(999 * 2^53 + (2^53 - 1)) = -{magnitude} round-trips to (k=999, m=2^53-1)");

    run_ok(
        n,
        &with_name(
            booking_fill(&f, MERGE_K - 1, MERGE_K),
            "V3IA31 booking at n = 2^53 - 1 (largest that fits the merge argument) accepted",
        ),
    );
    run_bad(
        n,
        &with_name(
            booking_fill(&f, MERGE_K, MERGE_K + 1),
            "NV3IA31 booking at n = 2^53 refused (merge argument would overflow into k)",
        ),
        0,
    );

    // NV3CB41: an exit's update (arm) in a transaction that also spends its repeat entry (parent present) is
    // refused by the parent guard OpCovInputCount(parent) == 0.
    let entry_ip = rpta_p(&f, 6, 21);
    let xp = booked_exit_b(&entry_ip, 4, 0);
    let mut s = condb_update(&f, &xp, &xp.armed(), &Ev::bid(285_000_000), 0);
    s.inputs.push(call(
        &ifda(n, &entry_ip),
        "cancel",
        vec![Arg::Sig(f.maker_a, 0x01)],
        "ifda.cancel",
        2 * CARRIER,
        cov(RPTA_ENTRY),
        1_000,
    ));
    s.outputs.push(out(2 * CARRIER - NET_FEE, p2pk_spk(&m), None));
    run_bad(n, &with_name(s, "NV3CB41 exit update (arm) next to its repeat entry is refused (parent guard)"), 0);

    // 0x08 first-byte checks (both directions): a non-minimally pushed fill argument whose low 8 bytes alias the
    // merge value is still refused, because its first byte is 0x09, not the 0x08 both merges require.
    let (s, at) = v3_merge_craft(&f, 4_500, true);
    run_bad(n, &with_name(s, "NV3IA40 entry refuses an exit whose settle argument is pushed non-minimally (first byte 0x09)"), at);
    let (s, at) = v3_merge_craft(&f, 4_500, false);
    run_bad(n, &with_name(s, "NV3CB40 exit refuses an entry whose merge argument is pushed non-minimally (first byte 0x09)"), at);

    // NV3CB43: the re-arm names its own input and amount by -(self * 2^53 + n) only while n < 2^53. A genuine booked exit
    // (input 1) buys back m = 3000 and the entry merges -(1 * 2^53 + 3000); a KobCondBid of the same parent at input 0
    // filled with n1 = 2^53 + 3000 on its take-profit reads that same argument as its own merge (-(0 * 2^53 + n1)), takes
    // no tokens (the entry accounts for input 1 only) and leaves its escrow beyond the maker's proceeds to the filler.
    // Scale 10^16 and prices of 100 / 200 sompi keep its quoteOf of n1 in range.
    let mut s = rpta_merge(&f, &MergeBKnobs { claim_k: 1, ..MergeBKnobs::new(&f, 6, 4, 3) });
    let n1 = MERGE_K + 3 * WHOLE;
    let big = 10_000_000_000_000_000;
    let e1 = CondBP {
        scale: big,
        tp: 100,
        tip: 0,
        qty_base: Some(n1),
        parent: cov(RPTA_ENTRY).as_bytes(),
        rpt_price: 200,
        rpt_pre: 0,
        rpt_until: EXPIRY,
        ..CondBP::oco(pk(&f.maker_b))
    };
    let q = |r: i64, up: bool| quote_of(n1, r, big, if up { Round::Up } else { Round::Down }).expect("quote");
    for o in s.outputs.iter_mut() {
        if let Some(b) = o.covenant.as_mut() {
            b.authorizing_input += 1;
        }
    }
    s.inputs.insert(
        0,
        call(&condb(n, &e1), "settle", vec![nb(n1), iv(2), iv(0), iv(0), iv(0)], "condb.alias", 10 * KAS, cov(0xe5), 2_000),
    );
    s.outputs.insert(0, out(q(e1.rpt_price, true) - q(e1.tp, false), p2pk_spk(&pk(&f.maker_b)), None));
    // the booked exit's token template input, the entry's custody input and token output move up by one
    set_arg(&mut s, 1, 1, iv(2));
    set_arg(&mut s, 3, 1, iv(4));
    set_arg(&mut s, 3, 2, iv(3));
    let last = s.outputs.len() - 1;
    balance(&mut s, last);
    run_bad(
        n,
        &with_name(
            s,
            "NV3CB43 a TP fill of 2^53 + m beside the booked exit of m at the next input aliases its merge argument (escrow to the filler)",
        ),
        0,
    );
}

/// A buy-stop at a LOW stop price (below 10000 sompi per unit), armed, whole band at once:
/// the 3% band must hold (stop 9999 -> ceiling 10298). `delta`: sompi per unit paid above the ceiling.
fn fx_low_stop_b(f: &Fx, stop: i64, delta: i64) -> Scn {
    let cp = CondBP { tip: 0, stop, tp: 0, armed: 1, ..CondBP::oco(pk(&f.maker_a)) };
    let ceiling = stop.saturating_add(stop.saturating_mul(cp.slip_bps) / 10_000);
    let mut s = condb_fill_at(f, &cp, 4, 1, &cp.with_qty(6), None, 0, ceiling.saturating_add(delta));
    s.name = format!("FXL4b low buy-stop {stop}: stop-market fill at {} (band ceiling {ceiling})", ceiling.saturating_add(delta));
    s
}

/// Regressions (buy side, KCC-20): the multiply-first stop band. The repeat-IFD merge
/// checks are in `v2_buy_repeat_ifd_attacks` (NRPB29..NRPB32).
#[test]
fn v2_buy_fix_pass_regressions() {
    let f = fx();
    let n = &f.net;
    run_ok(n, &fx_low_stop_b(&f, 9_999, 0));
    run_bad(n, &fx_low_stop_b(&f, 9_999, 1), 0);
    run_ok(n, &fx_low_stop_b(&f, 100, 0));
}

// ---- refund of an empty repeating KobIfdAsk entry

/// The refund (settle nb = 0) of an EMPTY repeating KobIfdAsk entry (amountLeft 0, no custody,
/// waiting for its exits) must not accept a ZERO-amount token UTXO owned by the entry's covenant id
/// as its "custody". Such a custody would pin no output (the token output is pinned only when
/// outAmount > 0), so after the soft expiry / 90-day idle bound the entry's KAS value could be paid
/// to any output instead of `close()` paying the maker minus refundTip. The KCC-20 reference
/// program accepts zero-amount outputs with any owner, so such a UTXO is cheap to make (SR1a).
///
/// The refund requires tokens held (`amountLeft > 0`): the empty-entry refund is refused, the empty
/// entry still ends by `close()` paying the maker, and the refund of an entry holding tokens still
/// returns them (and its carriers) to the maker.
#[test]
fn empty_repeating_ifda_refund_is_refused() {
    let f = fx();
    let n = &f.net;
    let t = &n.t;
    let i = cov(RPTA_ENTRY);
    let taker_pk = pk(&f.taker);
    let e = rpta_p(&f, 0, 1); // repeating entry, amountLeft 0 (sold out, waiting for its exits)
    let m = e.maker;
    let entry_value = 2 * CARRIER;

    // SR1a: a P2PK holder can split its own tokens into (amount, 0 owned by the entry's covenant id): still possible.
    let s0 = Scn {
        name: "SR1a a zero-amount KCC-20 UTXO owned by the entry's covenant id".into(),
        inputs: vec![tok_in(
            t,
            CARRIER,
            5 * WHOLE,
            &taker_pk,
            SCHEME_P2PK,
            TOKEN_COV,
            Some(vec![tok_state(5 * WHOLE, &taker_pk, SCHEME_P2PK), tok_state(0, &i.as_bytes(), SCHEME_COVID)]),
            Wit::P2pk(f.taker),
            1_000,
        )],
        outputs: vec![
            out(CARRIER / 2, t.spk(5 * WHOLE, &taker_pk, SCHEME_P2PK), Some((0, TOKEN_COV))),
            out(CARRIER / 2 - NET_FEE, t.spk(0, &i.as_bytes(), SCHEME_COVID), Some((0, TOKEN_COV))),
        ],
        lock_time: 0,
        payload: vec![],
    };
    run_ok(n, &s0);

    let tpl = condb_tpl(n);
    let refund_args = || vec![nb(0), iv(1), iv(0), iv(0), Arg::V(bytes(&tpl.pre)), Arg::V(bytes(&tpl.suf)), iv(0), iv(0), iv(0)];
    let zero_value = CARRIER / 2 - NET_FEE;
    let empty_refund = |pay_to: [u8; 32], name: &str| Scn {
        name: name.into(),
        inputs: vec![
            call(&ifda(n, &e), "settle", refund_args(), "ifda.settle", entry_value, i, (EXPIRY - 1_000) as u64),
            tok_in(
                t,
                zero_value,
                0,
                &i.as_bytes(),
                SCHEME_COVID,
                TOKEN_COV,
                Some(vec![tok_state(0, &taker_pk, SCHEME_P2PK)]),
                Wit::CovId,
                1_500,
            ),
            p2pk_in(&f.taker, 10 * KAS),
        ],
        outputs: vec![
            out(entry_value + zero_value - REFUND_TIP, p2pk_spk(&pay_to), None),
            out(CARRIER / 4, t.spk(0, &taker_pk, SCHEME_P2PK), Some((1, TOKEN_COV))),
            out(10 * KAS - CARRIER / 4 - NET_FEE, p2pk_spk(&taker_pk), None),
        ],
        lock_time: EXPIRY as u64,
        payload: vec![],
    };
    // SR1b: the empty-entry refund with output self paying the taker: refused by the entry (input 0)
    run_bad(n, &empty_refund(taker_pk, "SR1b empty repeating KobIfdAsk refunded via settle(0) with a zero-amount custody"), 0);
    // SR1c: even paying the maker, an empty entry has no refund (it ends by close)
    run_bad(n, &empty_refund(m, "SR1c refund of an empty repeating KobIfdAsk through a zero-amount custody, paying the maker"), 0);

    // SR1d: the legitimate end of the same entry: close() pays the maker minus refundTip, and nobody else
    let close = |pay_to: [u8; 32], name: &str| Scn {
        name: name.into(),
        inputs: vec![call(&ifda(n, &e), "close", vec![], "ifda.close", entry_value, i, (EXPIRY - 1_000) as u64)],
        outputs: vec![out(entry_value - REFUND_TIP, p2pk_spk(&pay_to), None)],
        lock_time: EXPIRY as u64,
        payload: vec![],
    };
    run_ok(n, &close(m, "SR1d close of the empty repeating entry pays the maker"));
    run_bad(n, &close(taker_pk, "SR1e close of the empty repeating entry paying anyone else"), 0);

    // SR1f: an entry still holding 3 whole is refunded as before: tokens and carriers to the maker at output self
    let held = rpta_p(&f, 3, 9);
    let refund = |pay_to: [u8; 32], name: &str| Scn {
        name: name.into(),
        inputs: vec![
            call(&ifda(n, &held), "settle", refund_args(), "ifda.settle", entry_value, i, (EXPIRY - 1_000) as u64),
            tok_in(
                t,
                CARRIER,
                3 * WHOLE,
                &i.as_bytes(),
                SCHEME_COVID,
                TOKEN_COV,
                Some(vec![tok_state(3 * WHOLE, &pay_to, SCHEME_P2PK)]),
                Wit::CovId,
                1_500,
            ),
        ],
        outputs: vec![out(entry_value + CARRIER - REFUND_TIP, t.spk(3 * WHOLE, &pay_to, SCHEME_P2PK), Some((1, TOKEN_COV)))],
        lock_time: EXPIRY as u64,
        payload: vec![],
    };
    run_ok(n, &refund(m, "SR1f refund of a repeating entry holding 3 whole returns tokens and carriers to the maker"));
    run_bad(n, &refund(taker_pk, "SR1g refund of a repeating entry holding tokens, paid to anyone else"), 0);
}

// ---- witness scenarios for the AU-CB / AU-IA catalog entries
//
// Witnesses for the KobCondBid / KobIfdAsk checks that the other scenarios do not reach
// (tools/ablation, the AU-CB / AU-IA entries of the kcc20-buy catalog). Each NAU-CB* (conditional
// buy) / NAU-IA* (sell-first entry) scenario is refused by the committed contracts and accepted by
// every input once the one check it names is removed (unless the catalog marks it input-only or
// defence in depth). Planted inputs (a UTXO carrying the token's covenant id that no token program
// created) follow the pair suite's NP25 / NP26: consensus cannot produce them, the order must
// refuse them anyway. Hostile fields (a maker-set parameter out of range) are witnessed whenever
// some transaction becomes acceptable without the check, even a maker-favourable one.

/// A KCC-20 holder redeem script with a free borrow scheme and extension commitment.
fn tok_redeem_x(t: &Token, amount: i64, owner: &[u8; 32], scheme: u8, borrow: u8, ext: &[u8; 32]) -> Vec<u8> {
    let mut st = tok_state_bytes(amount, owner, scheme, borrow);
    let l = st.len();
    st[l - 32..].copy_from_slice(ext);
    [t.prefix.clone(), st, t.suffix.clone()].concat()
}
fn tok_state_x(amount: i64, owner: &[u8; 32], scheme: u8, borrow: u8, ext: &[u8; 32]) -> ArtifactValue {
    BTreeMap::from([
        ("amount".to_string(), int(amount)),
        ("owner".to_string(), bytes(owner)),
        ("owner_scheme".to_string(), ArtifactValue::Byte(scheme)),
        ("borrow_scheme".to_string(), ArtifactValue::Byte(borrow)),
        ("borrow_guard".to_string(), bytes(&[0u8; 32])),
        ("extension_commitment".to_string(), bytes(ext)),
    ])
    .into()
}
/// The redeem script of token input k.
fn tok_redeem_of(s: &Scn, k: usize) -> Vec<u8> {
    match &s.inputs[k].role {
        Role::TokLeader { redeem, .. } | Role::TokDelegate { redeem, .. } => redeem.clone(),
        _ => panic!("input {k} is not a token input"),
    }
}
/// Token input k holds `redeem` (its UTXO is the P2SH of it).
fn set_tok_redeem(s: &mut Scn, k: usize, redeem: Vec<u8>) {
    let e = &s.inputs[k].entry;
    s.inputs[k].entry = UtxoEntry::new(e.amount, pay_to_script_hash_script(&redeem), e.block_daa_score, false, e.covenant_id);
    match &mut s.inputs[k].role {
        Role::TokLeader { redeem: r, .. } | Role::TokDelegate { redeem: r, .. } => *r = redeem,
        _ => panic!("input {k} is not a token input"),
    }
}
/// The UTXO of input k carries covenant id c.
fn set_cov(s: &mut Scn, k: usize, c: Option<Hash>) {
    let e = &s.inputs[k].entry;
    s.inputs[k].entry = UtxoEntry::new(e.amount, e.script_public_key.clone(), e.block_daa_score, false, c);
}
/// The genuine holder redeem script `real` pushed by an input of covenant id `c` whose script public key is not its
/// P2SH ("DROP TRUE").
fn not_p2sh_holder(real: &[u8], value: i64, c: Hash, daa: u64) -> Inp {
    Inp {
        entry: UtxoEntry::new(value as u64, ScriptPublicKey::new(0, vec![0x75, 0x51].into()), daa, false, Some(c)),
        role: Role::RawSs { ss: push(real), name: "holder.not_p2sh" },
        seq: 0,
    }
}
/// Push-only filler of exactly `len` bytes.
fn filler(mut len: usize) -> Vec<u8> {
    let mut v = vec![];
    while len > 0 {
        let take = len.min(300);
        let rest = len - take;
        let (take, rest) = if rest > 0 && rest < 2 { (take - 2, rest + 2) } else { (take, rest) };
        if take <= 76 {
            v.push((take - 1) as u8);
            v.extend(std::iter::repeat_n(0xaau8, take - 1));
        } else if take <= 257 {
            v.extend([0x4c, (take - 2) as u8]);
            v.extend(std::iter::repeat_n(0xaau8, take - 2));
        } else {
            v.push(0x4d);
            v.extend_from_slice(&((take - 3) as u16).to_le_bytes());
            v.extend(std::iter::repeat_n(0xaau8, take - 3));
        }
        len = rest;
    }
    v
}
fn push_count(b: &[u8]) -> usize {
    let (mut i, mut n) = (0usize, 0usize);
    while i < b.len() {
        let op = b[i] as usize;
        i += match op {
            0 => 1,
            1..=75 => 1 + op,
            0x4c => 2 + b[i + 1] as usize,
            0x4d => 3 + u16::from_le_bytes([b[i + 1], b[i + 2]]) as usize,
            _ => panic!("not a push: {op:#x}"),
        };
        n += 1;
    }
    n
}
/// A look-alike of the holder redeem script `real` (the token's prefix / state / suffix split): push-only filler for
/// the prefix, the genuine 112-byte state, and a suffix of the same length that drops every push and returns true
/// (another template, anyone can spend it).
fn fake_holder(t: &Token, real: &[u8]) -> Vec<u8> {
    use kaspa_txscript::opcodes::codes::{OpDrop, OpEndIf, OpFalse, OpIf};
    let (pre, suf) = (t.prefix.len(), t.suffix.len());
    let mut v = filler(pre);
    v.extend_from_slice(&real[pre..pre + 112]);
    let drops = push_count(&v);
    v.extend(std::iter::repeat_n(OpDrop, drops));
    let pad = suf - drops - 1;
    v.extend([OpFalse, OpIf]);
    v.extend(filler(pad - 3));
    v.push(OpEndIf);
    v.push(OpTrue);
    assert_eq!(v.len(), real.len());
    v
}
/// Replaces token input k by a planted UTXO of the same covenant id, value and redeem script: a P2SH of a look-alike
/// template (`look`, see fake_holder) or a UTXO that is no P2SH of the redeem script it pushes. Returns the redeem
/// script the planted input pushes.
fn plant_tok(f: &Fx, s: &mut Scn, k: usize, look: bool) -> Vec<u8> {
    let rs = tok_redeem_of(s, k);
    let e = &s.inputs[k].entry;
    let (v, c, d) = (e.amount as i64, e.covenant_id.expect("token input"), e.block_daa_score);
    if look {
        let fake = fake_holder(&f.net.t, &rs);
        s.inputs[k] = Inp {
            entry: UtxoEntry::new(v as u64, pay_to_script_hash_script(&fake), d, false, Some(c)),
            role: Role::RawSs { ss: push(&fake), name: "holder.lookalike" },
            seq: 0,
        };
        fake
    } else {
        s.inputs[k] = not_p2sh_holder(&rs, v, c, d);
        rs
    }
}
/// Appends an output of `v` sompi to `to` bound to covenant id c (authorising input `auth`), funded from the last output.
/// A terminal bid fill with a refund keeps the refund as its LAST output: an output added by an attack goes in front of it.
fn put_before_refund(s: &mut Scn, o: TransactionOutput) {
    let at = s.outputs.len() - 1;
    s.outputs.insert(at, o);
}
/// bind_extra for a scenario whose last output is the maker's refund: the KAS comes from the taker's output in front of it,
/// the extra output of covenant `c` goes in front of the refund.
fn bind_extra_refund(s: &mut Scn, c: Hash, auth: u16, to: &[u8; 32], v: i64) {
    let l = s.outputs.len() - 2;
    s.outputs[l].value -= v as u64;
    put_before_refund(s, out(v, p2pk_spk(to), Some((auth, c))));
}
fn bind_extra(s: &mut Scn, c: Hash, auth: u16, to: &[u8; 32], v: i64) {
    let l = s.outputs.len() - 1;
    s.outputs[l].value -= v as u64;
    s.outputs.push(out(v, p2pk_spk(to), Some((auth, c))));
}
/// Spends a P2PK UTXO of `kp` (value v) that carries covenant id c (a sibling UTXO of an order's id); its value goes to
/// the last output.
fn add_sibling(s: &mut Scn, kp: &Keypair, c: Hash, v: i64) {
    let mut i = p2pk_in(kp, v);
    i.entry = UtxoEntry::new(v as u64, i.entry.script_public_key.clone(), 1_000, false, Some(c));
    s.inputs.push(i);
    let l = s.outputs.len() - 1;
    s.outputs[l].value += v as u64;
}
fn input_named(s: &Scn, name: &str) -> usize {
    s.inputs.iter().position(|i| role_name(&i.role) == name).unwrap_or_else(|| panic!("no input {name}"))
}
/// Quote of n at rate r as the covenants compute it for any scale (truncating division): a hostile scale.
fn quote_raw(n: i64, r: i64, scale: i64, c: i64) -> i64 {
    let (m, q) = (n % scale, n / scale);
    q * r + m * (r / scale) + (m * (r % scale) + c) / scale
}
/// Replaces the order called by input k (a Call) by `art` (its UTXO becomes the P2SH of that artifact).
fn set_art(s: &mut Scn, k: usize, art: SilAbiArtifact) {
    let e = &s.inputs[k].entry;
    s.inputs[k].entry = UtxoEntry::new(e.amount, spk_of(&art), e.block_daa_score, false, e.covenant_id);
    match &mut s.inputs[k].role {
        Role::Call { art: a, .. } => *a = art,
        _ => panic!("input {k} is not an order"),
    }
}
/// The conditional buy (cov 0xe1) cancelled by `kp` with sighash type `ht`.
fn condb_cancel(f: &Fx, cp: &CondBP, kp: Keypair, ht: u8) -> Scn {
    let v = condb_value(cp);
    Scn {
        name: "condb cancel".into(),
        inputs: vec![call(&condb(&f.net, cp), "cancel", vec![Arg::Sig(kp, ht)], "condb.cancel", v, cov(0xe1), 2_000)],
        outputs: vec![out(v - NET_FEE, p2pk_spk(&cp.maker), None)],
        lock_time: NOW,
        payload: vec![],
    }
}
/// The sell-first entry (cov 0xf1, 10 whole in custody, not spent) cancelled by `kp` with sighash type `ht`.
fn ifda_cancel(f: &Fx, kp: Keypair, ht: u8) -> Scn {
    let ip = ifda_p(f);
    Scn {
        name: "ifda cancel".into(),
        inputs: vec![call(&ifda(&f.net, &ip), "cancel", vec![Arg::Sig(kp, ht)], "ifda.cancel", IFDA_VALUE, cov(0xf1), 1_000)],
        outputs: vec![out(IFDA_VALUE - NET_FEE, p2pk_spk(&ip.maker), None)],
        lock_time: NOW,
        payload: vec![],
    }
}
/// Anyone refunds a (non-repeating) sell-first entry holding 3 whole (settle nb = 0, UTXO DAA EXPIRY - 1000) at
/// lock time `lock`: the tokens and both carriers (minus refundTip) to the maker at output 0.
fn ifda_refund(f: &Fx, lock: u64) -> Scn {
    let t = &f.net.t;
    let ip = IfdAP { qty: 3, ..ifda_p(f) };
    let i = cov(0xf1);
    let tpl = condb_tpl(&f.net);
    let v = 2 * CARRIER;
    Scn {
        name: "ifda refund".into(),
        inputs: vec![
            call(
                &ifda(&f.net, &ip),
                "settle",
                vec![nb(0), iv(1), iv(0), iv(0), Arg::V(bytes(&tpl.pre)), Arg::V(bytes(&tpl.suf)), iv(0), iv(0), iv(0)],
                "ifda.settle",
                v,
                i,
                (EXPIRY - 1_000) as u64,
            ),
            tok_in(
                t,
                CARRIER,
                3 * WHOLE,
                &i.as_bytes(),
                SCHEME_COVID,
                TOKEN_COV,
                Some(vec![tok_state(3 * WHOLE, &ip.maker, SCHEME_P2PK)]),
                Wit::CovId,
                1_500,
            ),
        ],
        outputs: vec![out(v + CARRIER - REFUND_TIP, t.spk(3 * WHOLE, &ip.maker, SCHEME_P2PK), Some((1, TOKEN_COV)))],
        lock_time: lock,
        payload: vec![],
    }
}
/// close() of an empty repeating entry (cov 0xf1) at its soft expiry: the carrier minus refundTip to the maker.
fn ifda_close(f: &Fx) -> Scn {
    let e = rpta_p(f, 0, 1);
    Scn {
        name: "ifda close".into(),
        inputs: vec![call(&ifda(&f.net, &e), "close", vec![], "ifda.close", 2 * CARRIER, cov(RPTA_ENTRY), (EXPIRY - 1_000) as u64)],
        outputs: vec![out(2 * CARRIER - REFUND_TIP, p2pk_spk(&e.maker), None)],
        lock_time: EXPIRY as u64,
        payload: vec![],
    }
}

/// A sell-first entry fill (4 of its 10 whole, outputs: [0] exit, [1] entry continuation, [2] rest custody, [3] the
/// taker's tokens, [4] change) on the 8/8 token whose token inputs put a stray of the entry (3 whole owned by its id) at
/// token slot k: k - 1 key-held whole tokens of the taker fill the slots between the custody (slot 0) and the stray; at
/// k = 0 the stray leads and the custody follows. The stray and the taker's units go to the taker. `stray = false`: a
/// taker unit stands at slot k instead (the control shape).
fn ifda_stray_at_slot(f: &Fx, k: usize, stray: bool) -> Scn {
    let t = &f.net.t;
    let i = cov(0xf1);
    let taker = pk(&f.taker);
    let ip = ifda_p(f);
    let n = 4 * WHOLE;
    let cust = (10 * WHOLE, i.as_bytes(), SCHEME_COVID, Wit::CovId);
    let unit = (WHOLE, taker, SCHEME_P2PK, Wit::P2pk(f.taker));
    let odd = if stray { (3 * WHOLE, i.as_bytes(), SCHEME_COVID, Wit::CovId) } else { unit.clone() };
    let mut toks = vec![];
    if k == 0 {
        toks.push(odd);
        toks.push(cust);
    } else {
        toks.push(cust);
        for _ in 1..k {
            toks.push(unit.clone());
        }
        toks.push(odd);
    }
    let got = n + toks.iter().map(|x| x.0).sum::<i64>() - 10 * WHOLE;
    let custody_in = if k == 0 { 2 } else { 1 };
    let tpl = condb_tpl(&f.net);
    let args = vec![nb(n), iv(custody_in), iv(2), iv(0), Arg::V(bytes(&tpl.pre)), Arg::V(bytes(&tpl.suf)), iv(0), iv(0), iv(0)];
    let mut inputs = vec![call(&ifda(&f.net, &ip), "settle", args, "ifda.settle", IFDA_VALUE, i, 1_000)];
    for (j, (amt, owner, scheme, wit)) in toks.into_iter().enumerate() {
        let next = (j == 0).then(|| vec![tok_state(6 * WHOLE, &i.as_bytes(), SCHEME_COVID), tok_state(got, &taker, SCHEME_P2PK)]);
        inputs.push(tok_in(t, CARRIER, amt, &owner, scheme, TOKEN_COV, next, wit, 1_000));
    }
    inputs.push(p2pk_in(&f.taker, 1000 * KAS));
    let proceeds = ask_all_in(4, ip.price, ip.tip);
    let mut s = Scn {
        name: format!("ifda fill with a stray at token slot {k}"),
        inputs,
        outputs: vec![
            out(proceeds + 4 * ip.prefund + ip.exit_carrier, spk_of(&condb(&f.net, &ip.exit.with_qty(4))), None),
            out(IFDA_VALUE - 4 * ip.prefund - ip.exit_carrier, spk_of(&ifda(&f.net, &IfdAP { qty: 6, ..ip.clone() })), Some((0, i))),
            out(CARRIER, t.spk(6 * WHOLE, &i.as_bytes(), SCHEME_COVID), Some((1, TOKEN_COV))),
            out(CARRIER, t.spk(got, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))),
            out(0, p2pk_spk(&taker), None),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    balance(&mut s, 4);
    regen(&mut s, 0, 0);
    s
}

/// A terminating conditional-buy fill (limit leg, the last 4 whole: [0] delivery, [1] the taker's extra tokens, [2] change)
/// on the 8/8 token whose token inputs put a stray of the order (3 whole owned by its id) at token slot k (k - 1 key-held
/// whole tokens of the taker between the taker's 4 sold whole at slot 0 and the stray; at k = 0 the stray leads). The
/// stray and the units go to the taker. `stray = false`: a taker unit stands at slot k instead (the control shape).
fn condb_stray_at_slot(f: &Fx, k: usize, stray: bool) -> Scn {
    let t = &f.net.t;
    let e = cov(0xe1);
    let taker = pk(&f.taker);
    let cp = CondBP::oco(pk(&f.maker_b)).with_qty(4);
    let n = 4 * WHOLE;
    let v = condb_value(&cp);
    let spend = bid_all_in(4, cp.tp, cp.tip);
    let sold = (n, taker, SCHEME_P2PK, Wit::P2pk(f.taker));
    let unit = (WHOLE, taker, SCHEME_P2PK, Wit::P2pk(f.taker));
    let odd = if stray { (3 * WHOLE, e.as_bytes(), SCHEME_COVID, Wit::CovId) } else { unit.clone() };
    let mut toks = vec![];
    if k == 0 {
        toks.push(odd);
        toks.push(sold);
    } else {
        toks.push(sold);
        for _ in 1..k {
            toks.push(unit.clone());
        }
        toks.push(odd);
    }
    let extra = toks.iter().map(|x| x.0).sum::<i64>() - n;
    let mut inputs = vec![call(&condb(&f.net, &cp), "settle", vec![nb(n), iv(1), iv(0), iv(0), iv(0)], "condb.settle", v, e, 2_000)];
    for (j, (amt, owner, scheme, wit)) in toks.into_iter().enumerate() {
        let next = (j == 0).then(|| vec![tok_state(n, &cp.maker, SCHEME_P2PK), tok_state(extra, &taker, SCHEME_P2PK)]);
        inputs.push(tok_in(t, CARRIER, amt, &owner, scheme, TOKEN_COV, next, wit, 1_000));
    }
    let nt = (inputs.len() - 1) as i64;
    // terminal fill: the delivery keeps the carrier, the rest of the escrow is refunded to the maker (last output)
    let rem = v - spend - cp.dc;
    assert!(rem >= REFUND_MIN, "fixture: a refund");
    let mut s = Scn {
        name: format!("condb fill with a stray at token slot {k}"),
        inputs,
        outputs: vec![
            out(cp.dc, t.spk(n, &cp.maker, SCHEME_P2PK), Some((1, TOKEN_COV))),
            out(CARRIER, t.spk(extra, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))),
            out(spend + (nt - 1) * CARRIER - NET_FEE, p2pk_spk(&taker), None),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    push_refunds(&mut s, &[(rem, cp.maker)]);
    s
}

#[test]
fn v3_buy_audit_cond_bid() {
    let f = fx();
    let n = &f.net;
    let t = &n.t;
    let e = cov(0xe1);
    let m = pk(&f.maker_b);
    let taker = pk(&f.taker);
    let oco = CondBP::oco(m);
    let small = oco.with_qty(4);
    // limit leg 4 of 10: [order, taker tokens] -> [delivery (DC), continuation (0, order id), taker KAS]
    let part = || condb_fill(&f, &oco, 4, 0, &oco.with_qty(6), None);
    // limit leg, the last 4: -> [delivery (the rest of the escrow), taker KAS]
    let term = || condb_fill(&f, &small, 4, 0, &small, None);

    // the order's identity, activeFrom, the fill size
    let mut s = with_name(part(), "NAU-CB01 a sibling UTXO of the order's covenant id spent beside its fill");
    add_sibling(&mut s, &f.taker, e, KAS);
    run_bad(n, &s, 0);
    let late = CondBP { active_from: NOW as i64 + 1, ..oco.clone() };
    run_bad(
        n,
        &with_name(
            condb_fill(&f, &late, 4, 0, &late.with_qty(6), None),
            "NAU-CB02 conditional buy filled one DAA before its activeFrom",
        ),
        0,
    );
    // n = 0 on an order with minFill 0 (a maker-set field): the zero fill moves deliveryCarrier of the escrow into an
    // empty token delivery (the order is drained one carrier per call)
    let z = CondBP { min_fill: 0, ..oco.clone() };
    let v = condb_value(&z);
    let s = Scn {
        name: "NAU-CB03 zero fill (n = 0, minFill 0): an empty delivery takes deliveryCarrier out of the escrow".into(),
        inputs: vec![
            call(&condb(n, &z), "settle", vec![nb(0), iv(1), iv(0), iv(0), iv(0)], "condb.settle", v, e, 2_000),
            tok_in(
                t,
                CARRIER,
                WHOLE,
                &taker,
                SCHEME_P2PK,
                TOKEN_COV,
                Some(vec![tok_state(0, &m, SCHEME_P2PK), tok_state(WHOLE, &taker, SCHEME_P2PK)]),
                Wit::P2pk(f.taker),
                1_000,
            ),
        ],
        outputs: vec![
            out(DC, t.spk(0, &m, SCHEME_P2PK), Some((1, TOKEN_COV))),
            out(v - DC, spk_of(&condb(n, &z)), Some((0, e))),
            out(CARRIER - NET_FEE, t.spk(WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    run_bad(n, &s, 0);

    // hostile fields
    let hs = CondBP { scale: -SCALE, ..small.clone() };
    let v = condb_value(&hs);
    let spend = quote_raw(4 * WHOLE, hs.tp + hs.tip, -SCALE, 0);
    assert!(spend < 0);
    let s = Scn {
        name: "NAU-CB04 hostile field: a conditional buy at scale -1000 (its delivery takes the escrow and 4 x the quote from the seller)"
            .into(),
        inputs: vec![
            call(&condb(n, &hs), "settle", vec![nb(4 * WHOLE), iv(1), iv(0), iv(0), iv(0)], "condb.settle", v, e, 2_000),
            tok_in(
                t,
                CARRIER,
                4 * WHOLE,
                &taker,
                SCHEME_P2PK,
                TOKEN_COV,
                Some(vec![tok_state(4 * WHOLE, &m, SCHEME_P2PK)]),
                Wit::P2pk(f.taker),
                1_000,
            ),
            p2pk_in(&f.taker, 20 * KAS),
        ],
        outputs: vec![
            out(hs.dc, t.spk(4 * WHOLE, &m, SCHEME_P2PK), Some((1, TOKEN_COV))),
            out(20 * KAS + CARRIER + spend - NET_FEE, p2pk_spk(&taker), None),
            out(v - spend - hs.dc, p2pk_spk(&m), None),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    run_bad(n, &s, 0);
    let nt = CondBP { tip: -TIP, ..oco.clone() };
    run_bad(
        n,
        &with_name(
            condb_fill(&f, &nt, 4, 0, &nt.with_qty(6), None),
            "NAU-CB05 hostile field: a negative tip (pays below its leg price)",
        ),
        0,
    );
    // deliveryCarrier -1 KAS on a partial fill: the delivery carries nothing, the continuation the escrow's rest + 1 KAS
    let nd = CondBP { dc: -KAS, ..oco.clone() };
    let mut s = with_name(
        condb_fill(&f, &nd, 4, 0, &nd.with_qty(6), None),
        "NAU-CB06 hostile field: a negative delivery carrier (the delivery carries nothing)",
    );
    let v = s.inputs[0].entry.amount as i64;
    let spend = bid_all_in(4, nd.tp, nd.tip);
    s.outputs[0].value = 0;
    s.outputs[1].value = (v - spend + KAS) as u64;
    s.outputs[2].value = (spend + CARRIER - NET_FEE - KAS) as u64;
    run_bad(n, &s, 0);

    // the stop leg
    let mut s = with_name(
        condb_fill(&f, &oco.armed(), 4, 1, &oco.with_qty(6).armed(), None),
        "NAU-CB07 armed stop-leg fill naming leg 2 (only 0 and 1 are legs)",
    );
    set_arg(&mut s, 0, 2, iv(2));
    run_bad(n, &s, 0);
    let lim = CondBP { stop: 0, ..oco.clone() };
    run_bad(
        n,
        &with_name(
            condb_fill_at(&f, &lim, 4, 1, &lim.with_qty(6).armed(), Some(&arm_ev()), 0, 0),
            "NAU-CB08 limit-only order (stopPrice 0) filled on a stop leg at price 0 (the seller gets the tip only)",
        ),
        0,
    );
    let neg = CondBP { slip_bps: -300, ..oco.armed() };
    run_bad(
        n,
        &with_name(
            condb_fill(&f, &neg, 4, 1, &neg.with_qty(6), None),
            "NAU-CB09 hostile field: a negative band (slipBps -300, stop leg 2.91)",
        ),
        0,
    );
    // an auction armed 100 DAA ago (origin NOW - 100, band 3% over 300 DAA) charged its ceiling with t = NOW + 1000
    let au = CondBP { band_daa: 300, armed: NOW as i64 - 100, ..oco.clone() };
    run_bad(
        n,
        &with_name(
            condb_fill_at(&f, &au, 4, 1, &au.with_qty(6), None, NOW as i64 + 1_000, au.stop_leg()),
            "NAU-CB10 buy-stop auction time t in the future (the band ceiling 1000 DAA early)",
        ),
        0,
    );
    // a stop above MAX_STOP with band 0: no product overflows, the 1-base-unit fill pays the stop
    let big = CondBP { stop: 922_337_203_685_478, slip_bps: 0, tp: 0, armed: 1, qty_base: Some(1), ..oco.clone() };
    let spend = quote_raw(1, big.stop + big.tip, SCALE, 0);
    let v = spend + DC;
    let s = Scn {
        name: "NAU-CB11 armed buy-stop at MAX_STOP + 1 (band 0) filled at its stop".into(),
        inputs: vec![
            call(&condb(n, &big), "settle", vec![nb(1), iv(1), iv(1), iv(0), iv(0)], "condb.settle", v, e, 2_000),
            tok_in(
                t,
                CARRIER,
                1,
                &taker,
                SCHEME_P2PK,
                TOKEN_COV,
                Some(vec![tok_state(1, &m, SCHEME_P2PK)]),
                Wit::P2pk(f.taker),
                1_000,
            ),
        ],
        outputs: vec![
            out(DC, t.spk(1, &m, SCHEME_P2PK), Some((1, TOKEN_COV))),
            out(spend + CARRIER - NET_FEE, p2pk_spk(&taker), None),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    run_bad(n, &s, 0);

    // the re-arm and the delivery
    let mut s = with_name(
        rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 3)),
        "NAU-CB12 re-arming take-profit pays the maker's profit to the filler",
    );
    s.outputs[0].script_public_key = p2pk_spk(&taker);
    run_bad(n, &s, 0);
    let mut s = with_name(term(), "NAU-CB13 delivery template read from a token input of another covenant (same program)");
    s.inputs.push(tok_in(
        t,
        CARRIER,
        WHOLE,
        &taker,
        SCHEME_P2PK,
        OTHER_COV,
        Some(vec![tok_state(WHOLE, &taker, SCHEME_P2PK)]),
        Wit::P2pk(f.taker),
        1_000,
    ));
    put_before_refund(&mut s, out(CARRIER, t.spk(WHOLE, &taker, SCHEME_P2PK), Some((2, OTHER_COV))));
    set_arg(&mut s, 0, 1, iv(2));
    run_bad(n, &s, 0);
    // a planted look-alike holder of the token's covenant id: the delivery is built from its bytes (an anyone-can-spend
    // script bound to the token's id by the planted input); the seller keeps its real tokens
    let mut s = with_name(
        term(),
        "NAU-CB14 delivery template read from a planted look-alike holder (the maker gets an anyone-can-spend fake)",
    );
    let mut rs = plant_tok(&f, &mut s, 1, true);
    let st = t.prefix.len();
    rs[st..st + 112].copy_from_slice(&tok_state_bytes(4 * WHOLE, &m, SCHEME_P2PK, 0));
    s.outputs[0].script_public_key = pay_to_script_hash_script(&rs);
    run_bad(n, &s, 0);
    let mut s = with_name(
        term(),
        "NAU-CB15 delivery not bound to the token's covenant (a copy of its holder script; the seller keeps the tokens)",
    );
    s.outputs[0].covenant = None;
    set_leader_next(&mut s, 1, vec![tok_state(4 * WHOLE, &taker, SCHEME_P2PK)]);
    let l = s.outputs.len() - 2;
    s.outputs[l].value -= CARRIER as u64;
    put_before_refund(&mut s, out(CARRIER, t.spk(4 * WHOLE, &taker, SCHEME_P2PK), Some((1, TOKEN_COV))));
    run_bad(n, &s, 0);

    // continuation and termination
    let mut s = with_name(part(), "NAU-CB16 partial fill leaving a second output bound to the order's id (to the taker)");
    bind_extra(&mut s, e, 0, &taker, KAS);
    run_bad(n, &s, 0);
    let mut s = with_name(term(), "NAU-CB17 terminating fill leaving an output bound to the order's id (to the taker)");
    bind_extra_refund(&mut s, e, 0, &taker, KAS);
    run_bad(n, &s, 0);

    // update
    let r = arm_ev();
    let mut s = with_name(
        condb_update(&f, &oco, &oco.armed(), &r, 0),
        "NAU-CB18 a sibling UTXO of the order's covenant id spent beside its update",
    );
    add_sibling(&mut s, &f.taker, e, KAS);
    run_bad(n, &s, 0);
    // keeperTip -1 (hostile field): the floor in - keeperTip is capped at the escrow, so the order arms like keeperTip 0
    let nk = CondBP { keeper_tip: -1, ..oco.clone() };
    run_bad(
        n,
        &with_name(
            condb_update_tip(&f, &nk, &nk.armed(), &r, 0, 0),
            "NAU-CB31 hostile field: an order with a negative keeperTip armed (accepted as keeperTip 0)",
        ),
        0,
    );
    // a limit-only order (stopPrice 0) "armed": its keeper takes the keeperTip (funded beyond the budget) for nothing
    let lk = CondBP { stop: 0, keeper_tip: 1_000_000, ..oco.clone() };
    let mut s = condb_update_tip(&f, &lk, &lk.armed(), &r, 0, 1_000_000);
    s.inputs[0].entry.amount += 1_000_000;
    s.outputs[0].value += 1_000_000;
    run_bad(n, &with_name(s, "NAU-CB19 arm update of a limit-only order (stopPrice 0): the keeper paid for a useless arm"), 0);
    let late = CondBP { active_from: NOW as i64 + 1, ..oco.clone() };
    run_bad(
        n,
        &with_name(condb_update(&f, &late, &late.armed(), &r, 0), "NAU-CB20 arm update one DAA before the order's activeFrom"),
        0,
    );
    let mut s =
        with_name(condb_update(&f, &oco, &oco.armed(), &r, 0), "NAU-CB21 arm update leaving a second output bound to the order's id");
    bind_extra(&mut s, e, 0, &taker, KAS);
    run_bad(n, &s, 0);
    // scale -1000 (hostile): the keeper's budget floor (need) turns negative, so the keeper takes keeperTip out of the
    // buying budget. The evidence ask must quote at the same scale and refuses its own negative scale (KobAsk scale > 0):
    // defence in depth, the scenario is judged at the evidence input (the catalog removes both checks to flip it)
    let mut tr = trailing_b(m);
    tr.scale = -SCALE;
    tr.keeper_tip = KAS;
    let tr2 = CondBP { stop: tr.stop - 2 * tr.step, ..tr.clone() };
    let mut s = condb_update_tip(&f, &tr, &tr2, &trail_ev(), tr.wait as u64, KAS);
    let ei = input_named(&s, "ev.ask.settle");
    // the evidence ask at scale -1000 (qty -5 x unit -1000: amountLeft 5000 base units, minFill -1000)
    set_art(&mut s, ei, n.ask(&AskP { qty: -5, unit: -SCALE, ..AskP::new(pk(&f.maker_c), trail_ev().price) }));
    run_bad(
        n,
        &with_name(s, "NAU-CB22 trail update of an order at scale -1000: the keeper takes keeperTip out of the buying budget"),
        ei,
    );

    // cancel
    run_ok(n, &with_name(condb_cancel(&f, &oco, f.maker_b, 0x01), "PAU-CB01 conditional buy cancelled by its maker (SIGHASH_ALL)"));
    run_bad(
        n,
        &with_name(condb_cancel(&f, &oco, f.maker_b, 0x81), "NAU-CB23 conditional buy cancel signed SIGHASH_ALL|ANYONECANPAY"),
        0,
    );
    run_bad(n, &with_name(condb_cancel(&f, &oco, f.taker, 0x01), "NAU-CB24 conditional buy cancel signed by another key"), 0);

    // refund
    let refund = || condb_refund(&f, &oco);
    let keeper = keypair();
    let mut s = with_name(refund(), "NAU-CB25 refund one DAA before the soft expiry");
    s.lock_time -= 1;
    run_bad(n, &s, 0);
    let mut s = with_name(refund(), "NAU-CB26 a sibling UTXO of the order's covenant id spent beside its refund");
    add_sibling(&mut s, &keeper, e, KAS);
    run_bad(n, &s, 0);
    let mut s = with_name(refund(), "NAU-CB27 refund leaving an output bound to the order's id (the keeper's UTXO of the id)");
    s.outputs.push(out(REFUND_TIP / 2, p2pk_spk(&pk(&keeper)), Some((0, e))));
    run_bad(n, &s, 0);
    let mut s = with_name(refund(), "NAU-CB28 refund paid to the keeper instead of the maker");
    s.outputs[0].script_public_key = p2pk_spk(&pk(&keeper));
    run_bad(n, &s, 0);
    let mut s = with_name(refund(), "NAU-CB29 refund paying the maker 1 sompi below the escrow minus refundTip");
    s.outputs[0].value -= 1;
    run_bad(n, &s, 0);

    // the stray scan, slot by slot (8/8 token), and its bound
    let f8 = fx8();
    run_ok(
        &f8.net,
        &with_name(
            condb_stray_at_slot(&f8, 7, false),
            "PAU-CB02 conditional-buy fill with eight token inputs (every scan slot), no stray",
        ),
    );
    for k in 0..8 {
        run_bad(
            &f8.net,
            &with_name(condb_stray_at_slot(&f8, k, true), &format!("NAU-CBS{k} stray of the order at token slot {k} (to the taker)")),
            0,
        );
    }
    run_bad(
        &f8.net,
        &with_name(condb_stray_at_slot(&f8, 8, true), "NAU-CB30 stray of the order as a 9th token input (beyond the scan)"),
        0,
    );
    // the same scan on the 3 / 3 program of the run (the reference, or KOB_KCC20_PROGRAM's): the slots its token takes
    let f3 = fx();
    run_ok(
        &f3.net,
        &with_name(
            condb_stray_at_slot(&f3, 2, false),
            "PAU-CB02s conditional-buy fill with three token inputs (every slot of a 3 / 3 token), no stray",
        ),
    );
    for k in 0..8 {
        let s =
            with_name(condb_stray_at_slot(&f3, k, true), &format!("NAU-CBS{k} stray of the order at token slot {k} (to the taker)"));
        if fits_slots(&f3.net.t, &s) {
            run_bad(&f3.net, &s, 0);
        }
    }
}

#[test]
fn v3_buy_audit_ifd_ask() {
    let f = fx();
    let n = &f.net;
    let t = &n.t;
    let i = cov(0xf1);
    let taker = pk(&f.taker);
    let ip = ifda_p(&f);
    // 4 of 10: [entry, custody (leads), taker KAS] -> [exit, continuation, rest custody, taker tokens, change]
    let part = || b7(&f);
    // sold out 6 of 6: -> [exit, taker tokens, change]
    let sold = || b7b(&f);

    // the custody
    for (id, look) in [("NAU-IA01", false), ("NAU-IA02", true)] {
        let what = if look { "P2SH of a look-alike template" } else { "not the P2SH of the holder script it pushes" };
        let mut s =
            with_name(sold(), &format!("{id} planted custody carrying the token's covenant id ({what}): sold out, no token anywhere"));
        plant_tok(&f, &mut s, 1, look);
        let o = s.outputs.remove(1);
        let l = s.outputs.len() - 1;
        s.outputs[l].value += o.value;
        run_bad(n, &s, 0);
    }
    let mut s = with_name(part(), "NAU-IA03 a sibling UTXO of the entry's covenant id spent beside its fill");
    add_sibling(&mut s, &f.taker, i, KAS);
    run_bad(n, &s, 0);
    let mut s =
        with_name(sold(), "NAU-IA04 custody of another token (same program) owned by the entry: sold out, that token to the taker");
    set_cov(&mut s, 1, Some(OTHER_COV));
    s.outputs[1].covenant = Some(CovenantBinding { authorizing_input: 1, covenant_id: OTHER_COV });
    run_bad(n, &s, 0);
    let x = cov(0xd5);
    let mut s = with_name(
        sold(),
        "NAU-IA05 custody owned by another covenant id (the taker's tokens, owned by its UTXO of id X): sold out, the entry's custody orphaned",
    );
    set_tok_redeem(&mut s, 1, tok_redeem_x(t, 6 * WHOLE, &x.as_bytes(), SCHEME_COVID, 0, &EXT));
    set_cov(&mut s, 2, Some(x));
    run_bad(n, &s, 0);
    let mut s = with_name(sold(), "NAU-IA06 custody of the entry's id with borrowing enabled (borrow scheme 1)");
    set_tok_redeem(&mut s, 1, tok_redeem_x(t, 6 * WHOLE, &i.as_bytes(), SCHEME_COVID, 1, &EXT));
    run_bad(n, &s, 0);
    let x2 = [0xef; 32];
    let mut s =
        with_name(sold(), "NAU-IA07 custody of another extension commitment (another token of the same covenant id): sold out");
    set_tok_redeem(&mut s, 1, tok_redeem_x(t, 6 * WHOLE, &i.as_bytes(), SCHEME_COVID, 0, &x2));
    set_leader_next(&mut s, 1, vec![tok_state_x(6 * WHOLE, &taker, SCHEME_P2PK, 0, &x2)]);
    s.outputs[1].script_public_key = pay_to_script_hash_script(&tok_redeem_x(t, 6 * WHOLE, &taker, SCHEME_P2PK, 0, &x2));
    run_bad(n, &s, 0);

    // refund (settle nb = 0)
    run_ok(n, &with_name(ifda_refund(&f, EXPIRY as u64), "PAU-IA02 refund of an entry holding 3 whole at its soft expiry"));
    run_bad(n, &with_name(ifda_refund(&f, EXPIRY as u64 - 1), "NAU-IA08 refund one DAA before the soft expiry"), 0);
    let mut s =
        with_name(ifda_refund(&f, EXPIRY as u64), "NAU-IA09 refund paying the maker 1 sompi below the carriers minus refundTip");
    s.outputs[0].value -= 1;
    run_bad(n, &s, 0);

    // merge: m > 0. A merge argument -(1 * 2^53 + 0) names the exit at input 1 and m = 0 (a no-op re-arm); the exit must
    // then run its settle with n = 0, which it refuses itself (n > 0; its committed minFill is 0 here, so only that check):
    // defence in depth, judged at the exit input (the catalog removes both checks to flip it)
    let mut zp = rpta_p(&f, 6, 21);
    zp.exit.min_fill = 0;
    let zx = booked_exit_b(&zp, 4, 0);
    let x_value = 4 * (sell_proceeds(&zp) + zp.prefund) + zp.exit_carrier;
    let e_value = CARRIER + 6 * (IFDA_PREFUND + IFDA_EXIT_CARRIER);
    let mut s = Scn {
        name: "NAU-IA10 merge of m = 0 (argument -(1 * 2^53)) beside the booked exit's zero fill".into(),
        inputs: vec![
            p2pk_in(&f.taker, 10 * KAS),
            call(&condb(n, &zx), "settle", vec![nb(0), iv(3), iv(0), iv(0), iv(0)], "condb.settle", x_value, cov(RPTA_EXIT), 2_000),
            call(
                &ifda(n, &zp),
                "settle",
                vec![nb_merge(1, 0), iv(3), iv(3), iv(0), Arg::V(bytes(&[])), Arg::V(bytes(&[])), iv(0), iv(0), iv(0)],
                "ifda.merge",
                e_value,
                i,
                1_000,
            ),
            tok_in(
                t,
                CARRIER,
                6 * WHOLE,
                &i.as_bytes(),
                SCHEME_COVID,
                TOKEN_COV,
                Some(vec![tok_state(6 * WHOLE, &i.as_bytes(), SCHEME_COVID)]),
                Wit::CovId,
                1_000,
            ),
        ],
        outputs: vec![
            out(0, p2pk_spk(&taker), None),
            out(0, p2pk_spk(&zp.maker), None),
            out(x_value, spk_of(&condb(n, &zx)), Some((1, cov(RPTA_EXIT)))),
            out(CARRIER, t.spk(6 * WHOLE, &i.as_bytes(), SCHEME_COVID), Some((3, TOKEN_COV))),
            out(e_value, spk_of(&ifda(n, &zp)), Some((2, i))),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    balance(&mut s, 0);
    run_bad(n, &s, 1);
    // the merge exit's terms beyond [0..223): slipBps .. minRestDaa ([231..286)), bandDaa / keeperTip ([303..321))
    let x6 = booked_exit_b(&rpta_p(&f, 6, 21), 4, 0);
    run_bad(
        n,
        &with_name(
            rpta_merge(&f, &MergeBKnobs { exit: Some(CondBP { slip_bps: 1_000, ..x6.clone() }), ..MergeBKnobs::new(&f, 6, 4, 3) }),
            "NAU-IA11 look-alike exit with another stop band (slipBps 10%) re-arms the entry",
        ),
        2,
    );
    run_bad(
        n,
        &with_name(
            rpta_merge(&f, &MergeBKnobs { exit: Some(CondBP { band_daa: 300, ..x6.clone() }), ..MergeBKnobs::new(&f, 6, 4, 3) }),
            "NAU-IA12 look-alike exit with another auction length (bandDaa 300) re-arms the entry",
        ),
        2,
    );
    // state byte 294 (the push opcode of the exit's `armed`): a genuine KobCondBid whose armed field is pushed as
    // OP_DATA_7 + 7 bytes + OP_NOP (the same stack item, state [303..) unchanged) sells out and re-arms the entry
    let mut s = rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 4));
    let art = condb(n, &CondBP { qty: 4, ..x6.clone() });
    let mut rs = bytecode(&art);
    assert_eq!((rs[295], &rs[296..304]), (0x08, &[0u8; 8][..]), "armed push at state 294 (bytecode 295)");
    rs[295] = 0x07;
    rs[296..303].copy_from_slice(&[0u8; 7]);
    rs[303] = 0x61; // OP_NOP
    let mut ss = encode_entry_sig_script(&art, "settle", &[bytes(&(4 * WHOLE).to_le_bytes()), int(1), int(0), int(0), int(0), int(0)])
        .expect("encode settle");
    ss.extend_from_slice(&push(&rs));
    let x_in = s.inputs[0].entry.clone();
    s.inputs[0] = Inp {
        entry: UtxoEntry::new(x_in.amount, pay_to_script_hash_script(&rs), x_in.block_daa_score, false, x_in.covenant_id),
        role: Role::RawSs { ss, name: "exit.data7" },
        seq: 0,
    };
    run_bad(n, &with_name(s, "NAU-IA38 look-alike exit whose armed field is pushed as OP_DATA_7 + OP_NOP re-arms the entry"), 2);
    // merge: scale > 0. An entry at scale -1000 (hostile) merges its booked exit (exitState at the same scale, as the
    // merge requires); that exit refuses its own negative scale (KobCondBid scale > 0): defence in depth, judged at the
    // exit input (the catalog removes both checks to flip it). The sell-out floor is in + x_in + 4 x rate there.
    let mut k = MergeBKnobs::new(&f, 6, 4, 4);
    k.entry.scale = -SCALE;
    k.entry.exit.scale = -SCALE;
    k.cont_delta = 8 * sell_proceeds(&k.entry);
    let mut s = rpta_merge(&f, &k);
    s.inputs.push(p2pk_in(&f.taker, 100 * KAS));
    let l = s.outputs.len() - 1;
    balance(&mut s, l);
    run_bad(n, &with_name(s, "NAU-IA36 merge of an entry and its booked exit at scale -1000 (the entry takes 4 x the rate more)"), 0);

    // fill: activeFrom and the hostile fields
    let late = IfdAP { active_from: NOW as i64 + 1, ..ip.clone() };
    run_bad(n, &with_name(ifda_fill(&f, &late, 10, 4, IFDA_VALUE), "NAU-IA13 entry filled one DAA before its activeFrom"), 0);
    let hs = IfdAP { scale: -SCALE, ..ip.clone() };
    let mut s = with_name(
        ifda_fill(&f, &hs, 4, 4, IFDA_VALUE),
        "NAU-IA14 hostile field: an entry at scale -1000 sells out at negative proceeds (the taker takes 4 x the rate from it)",
    );
    let real = ask_all_in(4, hs.price, hs.tip);
    let raw = quote_raw(4 * WHOLE, hs.price - hs.tip, -SCALE, -SCALE - 1);
    assert!(raw < 0);
    s.outputs[0].value -= (real - raw) as u64;
    let l = s.outputs.len() - 1;
    s.outputs[l].value += (real - raw) as u64;
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);
    let np = IfdAP { prefund: -IFDA_PREFUND, ..ip.clone() };
    run_bad(
        n,
        &with_name(
            ifda_fill(&f, &np, 10, 4, IFDA_VALUE),
            "NAU-IA15 hostile field: a negative prefund (the exit gets less than its proceeds)",
        ),
        0,
    );
    let nc = IfdAP { exit_carrier: -KAS, ..ip.clone() };
    run_bad(
        n,
        &with_name(ifda_fill(&f, &nc, 10, 4, IFDA_VALUE), "NAU-IA16 hostile field: a negative exit carrier (the exit gets less)"),
        0,
    );
    // n > amountLeft: 11 whole sold from a 10-whole custody (the exit buys back 11)
    let mut s = with_name(ifda_fill(&f, &ip, 10, 10, IFDA_VALUE), "NAU-IA17 fill of 11 whole from a 10-whole custody (sold out)");
    set_arg(&mut s, 0, 0, nb(11 * WHOLE));
    s.outputs[0].script_public_key = spk_of(&condb(n, &ip.exit.with_qty(11)));
    let extra = ask_all_in(1, ip.price, ip.tip);
    s.outputs[0].value += extra as u64;
    let l = s.outputs.len() - 1;
    s.outputs[l].value -= extra as u64;
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);

    // the sell-stop auction time
    let au = IfdAP { entry_stop: 260_000_000, band_daa: 1_000, armed: NOW as i64 - 100, ..ip.clone() };
    run_bad(
        n,
        &with_name(
            ifda_fill_x(&f, &au, 10, 4, IFDA_VALUE, P250, None, NOW as i64 + 900, NOW as i64 - 100),
            "NAU-IA18 sell-stop auction time t in the future (the limit 2.50 900 DAA early)",
        ),
        0,
    );
    let a1 = IfdAP { entry_stop: 260_000_000, band_daa: 1_000, armed: 1, ..ip.clone() };
    run_bad(
        n,
        &with_name(
            ifda_fill_x(&f, &a1, 10, 4, IFDA_VALUE, 260_010_000, None, 999, 1_000),
            "NAU-IA19 sell-stop auction time one DAA before its origin (priced above the stop)",
        ),
        0,
    );

    // the exit template: an anyone-can-spend script around the exit's state ("0 IF <state> ENDIF TRUE")
    let mut s = with_name(part(), "NAU-IA20 exit built from an anyone-can-spend template (the taker takes the proceeds and prefund)");
    let real = bytecode(&condb(n, &ip.exit.with_qty(4)));
    let tpl = condb_tpl(n);
    let (cpre, csuf) = (vec![0x00u8, 0x63], vec![0x68u8, 0x51]);
    let fake = [cpre.clone(), real[tpl.pre.len()..real.len() - tpl.suf.len()].to_vec(), csuf.clone()].concat();
    s.outputs[0].script_public_key = pay_to_script_hash_script(&fake);
    set_arg(&mut s, 0, 4, Arg::V(bytes(&cpre)));
    set_arg(&mut s, 0, 5, Arg::V(bytes(&csuf)));
    regen(&mut s, 0, 0);
    run_bad(n, &s, 0);

    // the remainder, the continuation, termination, the token output
    let mut s = with_name(part(), "NAU-IA21 partial fill: the rest custody's carrier taken by the taker");
    s.outputs[2].value = 0;
    s.outputs[4].value += CARRIER as u64;
    run_bad(n, &s, 0);
    let mut s = with_name(part(), "NAU-IA22 partial fill leaving a second output bound to the entry's id (to the taker)");
    bind_extra(&mut s, i, 0, &taker, KAS);
    run_bad(n, &s, 0);
    let mut s = with_name(sold(), "NAU-IA23 sold-out fill leaving an output bound to the entry's id (to the taker)");
    bind_extra(&mut s, i, 0, &taker, KAS);
    run_bad(n, &s, 0);
    let mut s =
        with_name(part(), "NAU-IA24 partial fill: the rest is an unbound copy of its holder script, the taker takes all 10 whole");
    s.outputs[2].covenant = None;
    s.outputs[3].script_public_key = t.spk(10 * WHOLE, &taker, SCHEME_P2PK);
    set_leader_next(&mut s, 1, vec![tok_state(10 * WHOLE, &taker, SCHEME_P2PK)]);
    run_bad(n, &s, 0);

    // close
    let keeper = keypair();
    let mut s = with_name(ifda_close(&f), "NAU-IA25 a sibling UTXO of the entry's covenant id spent beside its close");
    add_sibling(&mut s, &keeper, i, KAS);
    run_bad(n, &s, 0);
    let mut s = with_name(ifda_close(&f), "NAU-IA26 close leaving an output bound to the entry's id (the keeper's UTXO of the id)");
    s.outputs.push(out(REFUND_TIP / 2, p2pk_spk(&pk(&keeper)), Some((0, i))));
    run_bad(n, &s, 0);
    let mut s = with_name(ifda_close(&f), "NAU-IA27 close paying the maker 1 sompi below the carrier minus refundTip");
    s.outputs[0].value -= 1;
    run_bad(n, &s, 0);

    // update
    let sp = IfdAP { entry_stop: 260_000_000, ..ip.clone() };
    let down = Ev::ask(255_000_000);
    let mut s = with_name(
        ifda_update(&f, &sp, &IfdAP { armed: 1, ..sp.clone() }, &down, 0, false),
        "NAU-IA28 a sibling UTXO of the entry's covenant id spent beside its update",
    );
    add_sibling(&mut s, &f.taker, i, KAS);
    run_bad(n, &s, 0);
    // a limit entry at price 0 (tip 0, entryStop 0) "armed" next to an ask fill quoting 0: the keeper takes keeperTip for
    // nothing (settle never reads armed without entryStop > 0)
    let z = IfdAP { price: 0, tip: 0, entry_stop: 0, keeper_tip: 1_000_000, ..ip.clone() };
    let mut s = ifda_update(&f, &z, &IfdAP { armed: 1, ..z.clone() }, &Ev::ask(0), 1_000_000, false);
    let ei = input_named(&s, "ev.ask.settle");
    set_art(&mut s, ei, n.ask(&AskP { qty: 5, tip: 0, ..AskP::new(pk(&f.maker_c), 0) }));
    let d = 2 * CARRIER as u64 - s.outputs[ei].value;
    s.outputs[ei].value += d;
    let l = s.outputs.len() - 1;
    s.outputs[l].value -= d;
    run_bad(n, &with_name(s, "NAU-IA29 arm update of a limit entry (entryStop 0, price 0): the keeper paid for a useless arm"), 0);
    let kp = IfdAP { keeper_tip: 1_000_000, armed: 1, ..sp.clone() };
    run_bad(
        n,
        &with_name(
            ifda_update(&f, &kp, &kp, &down, 1_000_000, false),
            "NAU-IA30 update of an already armed entry (the keeper paid again)",
        ),
        0,
    );
    let late = IfdAP { active_from: NOW as i64 + 1, ..sp.clone() };
    run_bad(
        n,
        &with_name(
            ifda_update(&f, &late, &IfdAP { armed: 1, ..late.clone() }, &down, 0, false),
            "NAU-IA31 arm update one DAA before the entry's activeFrom",
        ),
        0,
    );
    let mut s = with_name(
        ifda_update(&f, &sp, &IfdAP { armed: 1, ..sp.clone() }, &down, 0, false),
        "NAU-IA32 arm update leaving a second output bound to the entry's id",
    );
    bind_extra(&mut s, i, 0, &taker, KAS);
    run_bad(n, &s, 0);
    run_bad(
        n,
        &with_name(
            ifda_update(&f, &sp, &IfdAP { armed: 1, price: 240_000_000, ..sp.clone() }, &down, 0, false),
            "NAU-IA33 arm update reprices the entry (limit 2.50 -> 2.40)",
        ),
        0,
    );

    // keeperTip -1 (hostile field): the keeper tops the entry up by 1 sompi
    let nk = IfdAP { keeper_tip: -1, ..sp.clone() };
    run_bad(
        n,
        &with_name(
            ifda_update(&f, &nk, &IfdAP { armed: 1, ..nk.clone() }, &down, -1, false),
            "NAU-IA39 hostile field: a negative keeperTip (the keeper tops the entry up by 1 sompi)",
        ),
        0,
    );

    // cancel
    run_ok(n, &with_name(ifda_cancel(&f, f.maker_a, 0x01), "PAU-IA03 entry cancelled by its maker (SIGHASH_ALL)"));
    run_bad(n, &with_name(ifda_cancel(&f, f.maker_a, 0x81), "NAU-IA34 entry cancel signed SIGHASH_ALL|ANYONECANPAY"), 0);
    run_bad(n, &with_name(ifda_cancel(&f, f.taker, 0x01), "NAU-IA35 entry cancel signed by another key"), 0);

    // the stray scan, slot by slot (8/8 token), and its bound
    let f8 = fx8();
    run_ok(
        &f8.net,
        &with_name(ifda_stray_at_slot(&f8, 7, false), "PAU-IA01 entry fill with eight token inputs (every scan slot), no stray"),
    );
    for k in 0..8 {
        run_bad(
            &f8.net,
            &with_name(ifda_stray_at_slot(&f8, k, true), &format!("NAU-IAS{k} stray of the entry at token slot {k} (to the taker)")),
            0,
        );
    }
    run_bad(
        &f8.net,
        &with_name(ifda_stray_at_slot(&f8, 8, true), "NAU-IA37 stray of the entry as a 9th token input (beyond the scan)"),
        0,
    );
    // the same scan on the 3 / 3 program of the run (the reference, or KOB_KCC20_PROGRAM's): the slots its token takes
    let f3 = fx();
    run_ok(
        &f3.net,
        &with_name(
            ifda_stray_at_slot(&f3, 2, false),
            "PAU-IA01s entry fill with three token inputs (every slot of a 3 / 3 token), no stray",
        ),
    );
    for k in 0..8 {
        let s =
            with_name(ifda_stray_at_slot(&f3, k, true), &format!("NAU-IAS{k} stray of the entry at token slot {k} (to the taker)"));
        if fits_slots(&f3.net.t, &s) {
            run_bad(&f3.net, &s, 0);
        }
    }
}

// ---------------------------------------------------------------- terminal conditional-buy fills: the maker's refund (BRC)

/// A terminal fill (the limit leg buys the last 4 whole tokens, no re-arm) of maker B's conditional buy: the escrow holds
/// the spend, the delivery carrier and `extra` more. Layout: [order, taker tokens] -> [delivery, taker KAS, refund (when
/// extra >= REFUND_MIN)].
fn brc_fill(f: &Fx, extra: i64) -> Scn {
    let cp = CondBP::oco(pk(&f.maker_b)).with_qty(4);
    let v = bid_all_in(4, cp.tp, cp.tip) + cp.dc + extra;
    condb_fill_v(f, &cp, 4, 0, &cp, None, 0, cp.tp, v)
}

/// One order of a multi-order fill: a terminal limit-leg fill of `n` whole tokens with `extra` KAS beyond the spend and the
/// carrier, or (`extra < 0`) the first `n` of 10 whole tokens of a continuing order.
#[derive(Clone)]
struct BrcLeg {
    cp: CondBP,
    n: i64,
    extra: i64,
}
/// Several conditional buys (inputs 0..k, the ones with a refund first) filled by the tokens of one taker (input k).
/// Outputs: the deliveries (output i), the continuations, the taker's KAS, then the refunds (push_refunds).
fn brc_multi(f: &Fx, legs: &[BrcLeg]) -> Scn {
    let t = &f.net.t;
    let taker = pk(&f.taker);
    let k = legs.len();
    let (mut inputs, mut outs, mut conts, mut refunds, mut states) = (vec![], vec![], vec![], vec![], vec![]);
    let (mut kas, mut total) = (0, 0);
    for (i, l) in legs.iter().enumerate() {
        let order = condb(&f.net, &l.cp);
        let spend = bid_all_in(l.n, l.cp.tp, l.cp.tip);
        let c = cov(0xe1 + i as u8);
        let (v, delivery) = if l.extra < 0 {
            let v = condb_value(&l.cp);
            let next = CondBP { qty: l.cp.qty - l.n, ..l.cp.clone() };
            conts.push(out(v - spend - l.cp.dc, spk_of(&condb(&f.net, &next)), Some((i as u16, c))));
            (v, l.cp.dc)
        } else if l.extra >= REFUND_MIN {
            assert_eq!(refunds.len(), i, "fixture: the orders with a refund come first");
            refunds.push((l.extra, l.cp.maker));
            (spend + l.cp.dc + l.extra, l.cp.dc)
        } else {
            (spend + l.cp.dc + l.extra, l.cp.dc + l.extra)
        };
        inputs.push(call(&order, "settle", vec![nb(l.n * WHOLE), iv(k as i64), iv(0), iv(0), iv(0)], "condb.settle", v, c, 2_000));
        outs.push(out(delivery, t.spk(l.n * WHOLE, &l.cp.maker, SCHEME_P2PK), Some((k as u16, TOKEN_COV))));
        states.push(tok_state(l.n * WHOLE, &l.cp.maker, SCHEME_P2PK));
        kas += spend;
        total += l.n * WHOLE;
    }
    inputs.push(tok_in(t, CARRIER, total, &taker, SCHEME_P2PK, TOKEN_COV, Some(states), Wit::P2pk(f.taker), 1_000));
    outs.extend(conts);
    outs.push(out(kas + CARRIER - NET_FEE, p2pk_spk(&taker), None));
    let mut s = Scn { name: "BRC multi-order fill".into(), inputs, outputs: outs, lock_time: NOW, payload: vec![] };
    push_refunds(&mut s, &refunds);
    s
}
fn brc_legs(f: &Fx, same_maker: bool) -> Vec<BrcLeg> {
    let second = if same_maker { pk(&f.maker_b) } else { pk(&f.maker_c) };
    vec![
        BrcLeg { cp: CondBP::oco(pk(&f.maker_b)).with_qty(4), n: 4, extra: 14 * KAS },
        BrcLeg { cp: CondBP { tp: 210_000_000, ..CondBP::oco(second) }.with_qty(3), n: 3, extra: 6 * KAS },
    ]
}
/// Maker B's conditional buy (input 0, refund of 3 KAS) and maker B's own full-fill ask (input 2, custody token at 3): the
/// ask pays at output 2, which the order names as its refund when `alias`; honestly a further output, 3, carries the refund.
fn brc_alias(f: &Fx, alias: bool) -> Scn {
    let t = &f.net.t;
    let (e1, a1) = (cov(0xe1), cov(0xa1));
    let m = pk(&f.maker_b);
    let buyer = pk(&f.matcher);
    let cp = CondBP::oco(m).with_qty(4);
    let ap = AskP { qty: 2, ..AskP::new(m, P250) };
    let v = bid_all_in(4, cp.tp, cp.tip) + cp.dc + 3 * KAS;
    let pay = ask_all_in(2, ap.price, ap.tip);
    let mut outputs = vec![
        out(cp.dc, t.spk(4 * WHOLE, &m, SCHEME_P2PK), Some((1, TOKEN_COV))),
        out(CARRIER, t.spk(2 * WHOLE, &buyer, SCHEME_P2PK), Some((1, TOKEN_COV))),
        // the tag of input 0, so that only the slot is wrong when `alias`
        out(kob_protocol::tx::refund_value(0, (pay + 2 * CARRIER) as u64) as i64, p2pk_spk(&m), None),
    ];
    if !alias {
        outputs.push(out(3 * KAS, p2pk_spk(&m), None));
    }
    Scn {
        name: format!("BRC alias: order refund slot {} the ask payout", if alias { "is" } else { "is not" }),
        inputs: vec![
            call(
                &condb(&f.net, &cp),
                "settle",
                vec![nb(4 * WHOLE), iv(1), iv(0), iv(0), iv(0), iv(0), iv(if alias { 2 } else { 3 })],
                "condb.settle",
                v,
                e1,
                2_000,
            ),
            tok_in(
                t,
                CARRIER,
                4 * WHOLE,
                &pk(&f.taker),
                SCHEME_P2PK,
                TOKEN_COV,
                Some(vec![tok_state(4 * WHOLE, &m, SCHEME_P2PK), tok_state(2 * WHOLE, &buyer, SCHEME_P2PK)]),
                Wit::P2pk(f.taker),
                1_000,
            ),
            call(&f.net.ask(&ap), "settle", vec![nb(2 * WHOLE), iv(3), iv(0), iv(0)], "ask.settle", CARRIER, a1, 1_000),
            tok_in(t, CARRIER, 2 * WHOLE, &a1.as_bytes(), SCHEME_COVID, TOKEN_COV, None, Wit::CovId, 1_000),
        ],
        outputs,
        lock_time: NOW,
        payload: vec![],
    }
}
/// brc_fill(14 KAS) with an extra input at index 2, that of the order's refund output: a plain key input, or an OpTrue
/// covenant UTXO of another covenant id (what a router intent or another order looks like to the order).
fn brc_slot_input(f: &Fx, covenant: bool) -> Scn {
    let mut s = brc_fill(f, 14 * KAS);
    if covenant {
        s.inputs.push(Inp {
            entry: utxo(KAS, ScriptPublicKey::new(0, vec![OpTrue].into()), cov(0x99), 1_000),
            role: Role::Raw,
            seq: 0,
        });
    } else {
        s.inputs.push(p2pk_in(&f.taker, KAS));
    }
    s
}

/// Terminal fills of a conditional buy (the fill that sells out amountLeft, no re-arm): the KAS beyond the delivery
/// carrier goes back to the maker as a plain P2PK output the fill names once it is REFUND_MIN or more. Honest layouts,
/// then every way a filler could keep or redirect the refund.
#[test]
fn v3_buy_cond_refund() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_b);

    // ---- honest fills
    let s = brc_fill(&f, 14 * KAS);
    assert_eq!(s.outputs.len(), 3, "fixture: delivery, taker KAS, refund");
    run_ok(n, &with_name(s, "BRC01+ limit-leg sell-out, 14 KAS beyond the carrier: refund output, delivery keeps the carrier"));
    let s = brc_fill(&f, KAS);
    assert_eq!(s.outputs.len(), 3);
    run_ok(n, &with_name(s, "BRC02+ limit-leg sell-out, remainder exactly REFUND_MIN: refunded"));
    let s = brc_fill(&f, KAS - 1);
    assert_eq!(s.outputs.len(), 2, "fixture: no refund output below REFUND_MIN");
    assert_eq!(s.outputs[0].value as i64, DC + KAS - 1);
    run_ok(n, &with_name(s, "BRC03+ limit-leg sell-out, remainder REFUND_MIN - 1 sompi: everything stays on the delivery"));
    // the armed stop leg sells out (3.09 all-in), 3 KAS beyond the carrier
    let armed = CondBP::oco(m).armed().with_qty(4);
    let s = condb_fill_v(
        &f,
        &armed,
        4,
        1,
        &armed,
        None,
        0,
        armed.stop_leg(),
        bid_all_in(4, armed.stop_leg(), armed.tip) + armed.dc + 3 * KAS,
    );
    assert_eq!(s.outputs.len(), 3);
    run_ok(n, &with_name(s, "BRC04+ armed stop-leg sell-out: refund of the 3 KAS beyond the carrier"));
    // the fully funded order (qty * worst-leg quote): a limit-leg sell-out refunds the difference to the worst case
    let full = CondBP::oco(m).with_qty(4);
    let s = condb_fill(&f, &full, 4, 0, &full, None);
    assert_eq!(s.outputs.len(), 3);
    run_ok(n, &with_name(s, "BRC05+ limit-leg sell-out of an order funded at the stop leg's worst case: the difference is refunded"));

    let legs = brc_legs(&f, true);
    let s = brc_multi(&f, &legs);
    assert_eq!(s.outputs.len(), 5, "fixture: d0, d1, taker KAS, refund 1, refund 0");
    run_ok(n, &with_name(s, "BRC06+ two orders of one maker terminal in one tx: one refund each, orders at inputs 0 and 1"));
    run_ok(
        n,
        &with_name(
            brc_multi(&f, &brc_legs(&f, false)),
            "BRC07+ two orders of two makers terminal in one tx: each refund to its own maker",
        ),
    );
    let mixed = vec![legs[0].clone(), BrcLeg { cp: CondBP::oco(pk(&f.maker_c)), n: 4, extra: -1 }];
    let s = brc_multi(&f, &mixed);
    assert_eq!(s.outputs.len(), 5, "fixture: d0, d1, continuation, taker KAS, refund 0");
    run_ok(n, &with_name(s, "BRC08+ a terminal order with a refund beside a continuing order"));
    let mut s = brc_fill(&f, 14 * KAS);
    s.outputs.remove(1); // [delivery, refund]: input 1 is the taker's token input
    set_refund_out(&mut s, 0, 1);
    run_ok(n, &with_name(s, "BRC09+ refund slot at a token input of the token covenant"));
    run_ok(n, &with_name(brc_slot_input(&f, false), "BRC10+ refund slot at a plain funding input"));
    run_ok(
        n,
        &with_name(
            brc_alias(&f, false),
            "BRC11+ refund behind the same maker's ask payout: the slot is the ask's custody token input",
        ),
    );

    // ---- attacks, all refused by the order input
    let mut s = brc_fill(&f, 14 * KAS);
    let r = s.outputs.len() - 1;
    s.outputs[r].script_public_key = p2pk_spk(&pk(&f.maker_c));
    run_bad(n, &with_name(s, "BRC21 refund redirected to another key's P2PK"), 0);
    let mut s = brc_fill(&f, 14 * KAS);
    let r = s.outputs.len() - 1;
    s.outputs[r].script_public_key = ScriptPublicKey::new(0, vec![OpTrue].into());
    run_bad(n, &with_name(s, "BRC22 refund to a non-P2PK script of the filler's choosing (an OpTrue)"), 0);
    let mut s = brc_fill(&f, 14 * KAS);
    let r = s.outputs.len() - 1;
    s.outputs[r].script_public_key = pay_to_script_hash_script(&[0x51]);
    run_bad(n, &with_name(s, "BRC23 refund to a P2SH script of the filler's choosing"), 0);
    let mut s = brc_fill(&f, 14 * KAS);
    let r = s.outputs.len() - 1;
    s.outputs[r].value -= 256;
    s.outputs[1].value += 256;
    run_bad(n, &with_name(s, "BRC24 refund 256 sompi short (the filler keeps them)"), 0);
    let mut s = brc_fill(&f, 14 * KAS);
    let rv = s.outputs.pop().expect("refund").value;
    s.outputs[0].value += rv;
    run_bad(n, &with_name(s, "BRC25 refund omitted, the delivery keeps everything (the old layout) at 14 KAS"), 0);
    let mut s = brc_fill(&f, 14 * KAS);
    let r = s.outputs.len() - 1;
    s.outputs[0].value -= 256;
    s.outputs[r].value += 256;
    run_bad(n, &with_name(s, "BRC26 refund present but the delivery carries 256 sompi less than deliveryCarrier"), 0);
    let mut s = brc_fill(&f, KAS);
    let rv = s.outputs.pop().expect("refund").value;
    s.outputs[0].value += rv;
    run_bad(n, &with_name(s, "BRC27 remainder exactly REFUND_MIN with everything on the delivery (the old layout)"), 0);
    let mut s = brc_fill(&f, KAS - 1);
    s.outputs.push(out(KAS - 1, p2pk_spk(&m), None));
    s.outputs[0].value -= (KAS - 1) as u64;
    run_bad(n, &with_name(s, "BRC28 remainder REFUND_MIN - 1 split off to the maker (the delivery must hold all of it)"), 0);
    let mut s = brc_fill(&f, 14 * KAS);
    let l = s.outputs.len();
    s.outputs.swap(l - 1, l - 2);
    run_bad(n, &with_name(s, "BRC29 refund one output before the one the fill names (the taker's KAS)"), 0);
    // a continuation output beside a refund
    let mut s = brc_fill(&f, 14 * KAS);
    let order = condb(n, &CondBP::oco(m).with_qty(4));
    s.outputs.insert(1, out(5 * KAS, spk_of(&order), Some((0, cov(0xe1)))));
    set_refund_out(&mut s, 0, 3);
    run_bad(n, &with_name(s, "BRC31 terminal fill with a continuation output beside the refund"), 0);

    // two orders sharing one refund output (the X14 pattern), swapped refunds
    let two = || brc_multi(&f, &brc_legs(&f, true));
    let (r0, r1) = (14 * KAS, 6 * KAS);
    let mut s = two();
    s.outputs.truncate(3);
    s.outputs.push(out(r0 + r1, p2pk_spk(&m), None));
    set_refund_out(&mut s, 0, 3);
    run_bad(n, &with_name(s, "BRC32 two orders of one maker share one refund output holding the sum"), 1);
    let mut s = two();
    s.outputs.truncate(3);
    s.outputs.push(out(0, p2pk_spk(&m), None));
    s.outputs.push(out(r0 + r1, p2pk_spk(&m), None));
    run_bad(
        n,
        &with_name(s, "BRC33 two orders of one maker: the first's refund holds the sum, the second's is an empty P2PK of the maker"),
        1,
    );
    let mut s = two();
    let l = s.outputs.len();
    s.outputs.swap(l - 1, l - 2);
    run_bad(
        n,
        &with_name(s, "BRC34 two orders of one maker: the refunds in the wrong order (the smaller one at the first's slot)"),
        0,
    );
    let mut s = brc_multi(&f, &brc_legs(&f, false));
    let l = s.outputs.len();
    s.outputs.swap(l - 1, l - 2);
    run_bad(n, &with_name(s, "BRC35 two orders of two makers: the refunds swapped (each to the other maker)"), 0);
    let mut s = brc_multi(&f, &brc_legs(&f, false));
    let rv = s.outputs.pop().expect("refund 0").value;
    s.outputs[0].value += rv;
    set_refund_out(&mut s, 0, 3);
    run_bad(n, &with_name(s, "BRC36 two orders of two makers: the first order's refund omitted, it names the second's"), 0);

    // refund index aliasing: the slot is another order input's positional output
    run_bad(
        n,
        &with_name(
            brc_alias(&f, true),
            "BRC37 one P2PK(maker) output is both the maker's ask payout and the order's refund (the slot is the ask)",
        ),
        0,
    );
    run_bad(
        n,
        &with_name(brc_slot_input(&f, true), "BRC38 refund slot at a covenant input of another covenant id (a router intent / order)"),
        0,
    );

    refund_out_cases!(
        "BRC",
        || brc_fill(&f, 14 * KAS),
        || brc_multi(&f, &brc_legs(&f, true)),
        |s: Scn| run_ok(n, &s),
        |s: Scn, i: usize| run_bad(n, &s, i)
    );
}

// ================================================================ delivery modes (docs/design/bid-delivery-spec.md)
//
// KobCondBid with the delivery block (mode, recvThreshold, topupTip, bought) and KobIfdAsk handing its three immutable exit
// fields to every exit it creates. Mode 0 is today's delivery, so every older test above runs in mode 0. Each new rule has a
// positive scenario and a negative one that a contract without the rule accepts (KOB_ABLATION runs print ABLATION-PASS).

/// The conditional buy's covenant id byte in the delivery-mode scenarios.
const DMC: u8 = 0xe1;
/// recvThreshold of a mode-2 order: minFill - 1, the wallet's cap.
const DM_THR: i64 = DEFAULT_MIN_FILL - 1;
/// topupTip of a mode-2 order: 0.02 KAS.
const DM_TT: i64 = 2_000_000;
/// Units and KAS of the maker's receive UTXO, the KAS on a bought-custody (the carrier of its first fill).
const DM_RECV_HAVE: i64 = 7_000;
const DM_RECV_KAS: i64 = KAS;
const DM_CUST_KAS: i64 = DC;
/// Size of the templates before the delivery modes (state 381 B / 594 B), and the spec's ceiling on the growth (section 9),
/// raised by the pre-mainnet re-pin (TPLGEN: the native-lane pin on every entry and the state-span check on every
/// entry but the cancel, about 1.8 kB on KobCondBid and 1.5 kB on KobIfdAsk).
const CONDB_SIZE_BEFORE: usize = 3_725;
const IFDA_SIZE_BEFORE: usize = 5_197;
const DM_GROWTH_CEILING: usize = 1_150 + 1_800;

fn thr_guard(t: i64) -> [u8; 32] {
    let mut g = [0u8; 32];
    g[..8].copy_from_slice(&t.to_le_bytes());
    g
}
/// A KCC-20 holder state with every field free.
#[derive(Clone, Copy)]
struct TSt {
    amount: i64,
    owner: [u8; 32],
    scheme: u8,
    borrow: u8,
    guard: [u8; 32],
    ext: [u8; 32],
}
impl TSt {
    /// Plain: the key's, borrow disabled, zero guard.
    fn plain(amount: i64, owner: &[u8; 32]) -> Self {
        TSt { amount, owner: *owner, scheme: SCHEME_P2PK, borrow: 0, guard: [0; 32], ext: EXT }
    }
    /// Receive UTXO: the key's, borrow scheme amount-threshold with threshold `thr`.
    fn recv(amount: i64, owner: &[u8; 32], thr: i64) -> Self {
        TSt { borrow: 1, guard: thr_guard(thr), ..TSt::plain(amount, owner) }
    }
    /// Custody owned by covenant id `owner` (scheme 0x04).
    fn custody(amount: i64, owner: Hash) -> Self {
        TSt { scheme: SCHEME_COVID, ..TSt::plain(amount, &owner.as_bytes()) }
    }
    fn with(mut self, f: impl FnOnce(&mut TSt)) -> Self {
        f(&mut self);
        self
    }
    fn bytes(&self) -> Vec<u8> {
        let mut v = vec![0x08];
        v.extend_from_slice(&self.amount.to_le_bytes());
        v.push(0x20);
        v.extend_from_slice(&self.owner);
        v.extend_from_slice(&[0x01, self.scheme, 0x01, self.borrow, 0x20]);
        v.extend_from_slice(&self.guard);
        v.push(0x20);
        v.extend_from_slice(&self.ext);
        v
    }
    fn val(&self) -> ArtifactValue {
        BTreeMap::from([
            ("amount".to_string(), int(self.amount)),
            ("owner".to_string(), bytes(&self.owner)),
            ("owner_scheme".to_string(), ArtifactValue::Byte(self.scheme)),
            ("borrow_scheme".to_string(), ArtifactValue::Byte(self.borrow)),
            ("borrow_guard".to_string(), bytes(&self.guard)),
            ("extension_commitment".to_string(), bytes(&self.ext)),
        ])
        .into()
    }
}
fn t_redeem(t: &Token, s: &TSt) -> Vec<u8> {
    [t.prefix.clone(), s.bytes(), t.suffix.clone()].concat()
}
/// A token input holding `s`: the leader (with the states of its outputs) or a delegate.
fn t_in(t: &Token, value: i64, s: &TSt, next: Option<&[TSt]>, wit: Wit, daa: u64) -> Inp {
    let redeem = t_redeem(t, s);
    let entry = utxo(value, pay_to_script_hash_script(&redeem), TOKEN_COV, daa);
    let role = match next {
        Some(n) => Role::TokLeader { redeem, next: n.iter().map(TSt::val).collect(), wit },
        None => Role::TokDelegate { redeem, wit },
    };
    Inp { entry, role, seq: 0 }
}
fn t_out(t: &Token, value: i64, s: &TSt, leader: usize) -> TransactionOutput {
    out(value, pay_to_script_hash_script(&t_redeem(t, s)), Some((leader as u16, TOKEN_COV)))
}
/// Output 0 (the delivery) becomes `d`, in the output and in the leader's states.
fn dm_set_d(f: &Fx, s: &mut Scn, lead: usize, d: &TSt) {
    dm_set_tok_out(f, s, lead, 0, 0, d);
}
/// Token output `o`, the leader's state `k`, becomes `st`.
fn dm_set_tok_out(f: &Fx, s: &mut Scn, lead: usize, o: usize, k: usize, st: &TSt) {
    s.outputs[o].script_public_key = pay_to_script_hash_script(&t_redeem(&f.net.t, st));
    if let Role::TokLeader { next, .. } = &mut s.inputs[lead].role {
        next[k] = st.val();
    }
}
/// A new token output `st` (KAS `v`) of the leader's group, after every output.
fn dm_add_tok_out(f: &Fx, s: &mut Scn, lead: usize, v: i64, st: &TSt) {
    s.outputs.push(t_out(&f.net.t, v, st, lead));
    if let Role::TokLeader { next, .. } = &mut s.inputs[lead].role {
        next.push(st.val());
    }
}

/// The buy OCO of CondBP::oco in delivery mode `mode` (mode 2: recvThreshold DM_THR, topupTip DM_TT), holding `bought`.
fn dm_cp(maker: [u8; 32], mode: i64, bought: i64) -> CondBP {
    let (thr, tt) = if mode == 2 { (DM_THR, DM_TT) } else { (0, 0) };
    CondBP { mode, recv_threshold: thr, topup_tip: tt, bought, ..CondBP::oco(maker) }
}
/// The escrow of an order: its quantity at the dearest leg, plus one carrier unless it already has its bought-custody (the
/// wallet funds a mode-1 order with one carrier).
fn dm_value(cp: &CondBP) -> i64 {
    cp.qty * (cp.worst() + cp.tip) + if cp.mode == 1 && cp.bought > 0 { 0 } else { cp.dc }
}
/// KAS the escrow releases beyond the price on a fill of `form` (spec section 4).
fn dm_released(cp: &CondBP, form: i64) -> i64 {
    if cp.mode == 1 && cp.bought > 0 {
        0
    } else if cp.mode == 2 && form == 2 {
        cp.topup_tip
    } else {
        cp.dc
    }
}

/// Knobs of a delivery-mode fill.
#[derive(Clone)]
struct DmK {
    /// the order before the fill (qty = whole tokens left)
    cp: CondBP,
    /// whole tokens bought
    n: i64,
    leg: i64,
    form: i64,
    /// trigger evidence read by the fill (an unarmed stop leg)
    ev: Option<Ev>,
    /// the escrow (default dm_value)
    v: Option<i64>,
    /// the maker's receive UTXO a top-up continues (default DM_RECV_HAVE units, threshold DM_THR)
    recv: Option<TSt>,
}
impl DmK {
    fn new(cp: CondBP, n: i64) -> Self {
        DmK { cp, n, leg: 0, form: 0, ev: None, v: None, recv: None }
    }
}
/// Where a delivery-mode fill put things.
struct DmIx {
    /// the token leader (input)
    lead: usize,
    /// the token input the fill names (tokIn)
    tok: usize,
    /// the continuation (output), if any
    cont: Option<usize>,
    /// the taker's KAS change (output)
    change: usize,
}
/// A taker sells k.n whole tokens into the conditional buy (input 0, cov 0xe1) as the spec's fill table builds it. Output 0 is
/// the delivery D, then the continuation, the taker's change and, for an ending fill, the maker's refund (last). Token inputs:
/// a top-up's receive UTXO leads (borrow path) and the taker's tokens delegate; otherwise the taker's tokens lead and a
/// bought-custody (mode 1, bought > 0) delegates.
fn dm_fill(f: &Fx, k: &DmK) -> (Scn, DmIx) {
    let t = &f.net.t;
    let c = cov(DMC);
    let cp = &k.cp;
    let taker = pk(&f.taker);
    let n = k.n * WHOLE;
    let v = k.v.unwrap_or_else(|| dm_value(cp));
    let spend = bid_all_in(k.n, cp.leg_price(k.leg), cp.tip);
    let left = v - spend;
    let cont = k.n < cp.qty;
    let custody = cp.mode == 1 && cp.bought > 0;
    let topup = cp.mode == 2 && k.form == 2;
    let released = dm_released(cp, k.form);
    let (have, on_d) = if custody {
        (DM_CUST_KAS, 0)
    } else if topup {
        (DM_RECV_KAS, 0)
    } else {
        (0, cp.dc)
    };
    let recv = k.recv.unwrap_or_else(|| TSt::recv(DM_RECV_HAVE, &cp.maker, DM_THR));
    let d = if cp.mode == 1 {
        if cont {
            TSt::custody(cp.bought + n, c)
        } else {
            TSt::plain(cp.bought + n, &cp.maker)
        }
    } else if topup {
        recv.with(|r| r.amount += n)
    } else if cp.mode == 2 && k.form == 1 {
        TSt::recv(n, &cp.maker, cp.recv_threshold)
    } else {
        TSt::plain(n, &cp.maker)
    };
    let rem = left - released;
    let refund = !cont && rem >= REFUND_MIN;
    let d_kas = if cont || refund { have + on_d } else { have + rem + on_d };
    let sold = TSt::plain(n, &taker);
    let mut toks = vec![];
    let tok = if topup {
        toks.push(t_in(t, DM_RECV_KAS, &recv, Some(&[d]), Wit::Borrow, 1_000));
        toks.push(t_in(t, CARRIER, &sold, None, Wit::P2pk(f.taker), 1_000));
        1
    } else {
        toks.push(t_in(t, CARRIER, &sold, Some(&[d]), Wit::P2pk(f.taker), 1_000));
        if custody {
            toks.push(t_in(t, DM_CUST_KAS, &TSt::custody(cp.bought, c), None, Wit::CovId, 1_500));
            2
        } else {
            1
        }
    };
    let mut inputs = vec![call(
        &condb(&f.net, cp),
        "settle",
        vec![nb(n), iv(tok as i64), iv(k.leg), iv(0), iv(0), iv(k.form)],
        "condb.settle",
        v,
        c,
        2_000,
    )];
    inputs.extend(toks);
    let mut outputs = vec![t_out(t, d_kas.max(0), &d, 1)];
    let mut cont_idx = None;
    if cont {
        let armed = if k.leg == 1 && cp.armed == 0 { 1 } else { cp.armed };
        let bought = if cp.mode == 1 { cp.bought + n } else { cp.bought };
        let next = CondBP { qty: cp.qty - k.n, armed, bought, ..cp.clone() };
        cont_idx = Some(outputs.len());
        outputs.push(out(left - released, spk_of(&condb(&f.net, &next)), Some((0, c))));
    }
    let change = outputs.len();
    outputs.push(out(0, p2pk_spk(&taker), None));
    let mut s = Scn {
        name: format!(
            "DM fill mode {} form {} bought {} leg {} {}/{} whole{}",
            cp.mode,
            k.form,
            cp.bought,
            k.leg,
            k.n,
            cp.qty,
            if cont {
                ""
            } else if refund {
                ", ends with a refund"
            } else {
                ", ends, the rest rides on D"
            }
        ),
        inputs,
        outputs,
        lock_time: NOW,
        payload: vec![],
    };
    if let Some(e) = &k.ev {
        // add_ev pads the outputs to the inputs with zero-value outputs, which the storage-mass formula cannot price: pad
        // with KAS of the taker instead
        while s.outputs.len() < s.inputs.len() {
            s.outputs.push(out(KAS, p2pk_spk(&taker), None));
        }
        let (ei, _) = add_ev(f, &mut s, e);
        set_arg(&mut s, 0, 3, iv(ei));
    }
    if refund {
        push_refunds(&mut s, &[(rem, cp.maker)]);
    }
    balance(&mut s, change);
    (s, DmIx { lead: 1, tok, cont: cont_idx, change })
}
/// The three shapes of a fill of 4 whole from `cp` (10 whole): partial on the limit leg; ending on the limit leg (the rest,
/// REFUND_MIN or more, is refunded); ending on the armed stop leg with 1,000 sompi beyond the price and the release (rides
/// on D).
fn dm_shapes(cp: &CondBP, form: i64) -> Vec<DmK> {
    let end_stop = cp.with_qty(4).armed();
    let v = 4 * (end_stop.worst() + end_stop.tip) + dm_released(&end_stop, form) + 1_000;
    vec![
        DmK { form, ..DmK::new(cp.clone(), 4) },
        DmK { form, ..DmK::new(cp.with_qty(4), 4) },
        DmK { form, leg: 1, v: Some(v), ..DmK::new(end_stop, 4) },
    ]
}
fn rebalance(s: &mut Scn, ix: &DmIx) {
    balance(s, ix.change);
}

/// DM1: every mode x form x shape fills, with the delivery the spec's table pins. Prints the relay fee of each.
#[test]
fn dm_modes_and_forms_positive() {
    for f in [fx(), fx_pm()] {
        let m = pk(&f.maker_b);
        for (mode, forms) in [(0, vec![0, 7]), (1, vec![0, 7]), (2, vec![0, 1, 2])] {
            let boughts = if mode == 1 { vec![0, 3 * WHOLE] } else { vec![0] };
            for form in forms {
                for &bought in &boughts {
                    for k in dm_shapes(&dm_cp(m, mode, bought), form) {
                        let (s, _) = dm_fill(&f, &k);
                        let name = s.name.clone();
                        let fee = run_ok(&f.net, &s);
                        println!("DM-FEE {} {name}: {fee} sompi", f.net.t.name);
                    }
                }
            }
        }
        // a mode-1 order bought in three fills: its custody, then the custody grown, then one plain UTXO of all it bought
        let cp = dm_cp(m, 1, 0);
        let v0 = dm_value(&cp);
        let s1 = bid_all_in(3, cp.tp, cp.tip);
        run_ok(&f.net, &with_name(dm_fill(&f, &DmK::new(cp.clone(), 3)).0, "DM1 lifecycle: 3 of 10 into a new custody"));
        let cp2 = CondBP { qty: 7, bought: 3 * WHOLE, ..cp.clone() };
        let v1 = v0 - s1 - DC;
        let s2 = bid_all_in(3, cp.tp, cp.tip);
        let k2 = DmK { v: Some(v1), ..DmK::new(cp2, 3) };
        run_ok(&f.net, &with_name(dm_fill(&f, &k2).0, "DM1 lifecycle: 3 of 7 into the custody (now 6)"));
        let cp3 = CondBP { qty: 4, bought: 6 * WHOLE, ..cp.clone() };
        let k3 = DmK { v: Some(v1 - s2), ..DmK::new(cp3, 4) };
        run_ok(&f.net, &with_name(dm_fill(&f, &k3).0, "DM1 lifecycle: the last 4 end the order, 10 whole to the maker"));
    }
}

/// DM2: the delivery rules of each mode. Every scenario is a positive of DM1 with one thing changed.
#[test]
fn dm_delivery_rules_negative() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_b);
    let taker = pk(&f.taker);
    let c = cov(DMC);
    let held = dm_cp(m, 1, 3 * WHOLE);
    let fresh1 = dm_cp(m, 1, 0);
    let mode2 = dm_cp(m, 2, 0);
    let bad = |s: Scn, name: &str| run_bad(n, &with_name(s, name), 0);

    // field checks (nothing checks the state at placement)
    for (mode, name) in [(3, "DM2-01 mode 3"), (-1, "DM2-02 mode -1")] {
        bad(dm_fill(&f, &DmK::new(CondBP { mode, ..dm_cp(m, 0, 0) }, 4)).0, name);
    }
    bad(dm_fill(&f, &DmK::new(CondBP { bought: 3 * WHOLE, ..dm_cp(m, 0, 0) }, 4)).0, "DM2-03 mode 0 with bought > 0");
    bad(dm_fill(&f, &DmK::new(CondBP { bought: 3 * WHOLE, ..mode2.clone() }, 4)).0, "DM2-04 mode 2 with bought > 0");
    bad(dm_fill(&f, &DmK::new(CondBP { bought: -1, ..fresh1.clone() }, 4)).0, "DM2-05 mode 1 with bought < 0");
    // a top-up named with another form: without the range check, any form but 0 and 1 would read as a top-up
    for (form, name) in [(3, "DM2-06 mode 2 form 3 (a top-up shape)"), (-1, "DM2-07 mode 2 form -1 (a top-up shape)")] {
        let (mut s, _) = dm_fill(&f, &DmK { form: 2, ..DmK::new(mode2.clone(), 4) });
        set_arg(&mut s, 0, 5, iv(form));
        bad(s, name);
    }
    for form in [1, 2] {
        let k = |cp: CondBP| DmK { form, ..DmK::new(cp, 4) };
        bad(dm_fill(&f, &k(CondBP { recv_threshold: 0, ..mode2.clone() })).0, &format!("DM2-08 form {form}: recvThreshold 0"));
        bad(dm_fill(&f, &k(CondBP { topup_tip: DC + 1, ..mode2.clone() })).0, &format!("DM2-09 form {form}: topupTip > carrier"));
        bad(dm_fill(&f, &k(CondBP { topup_tip: -1, ..mode2.clone() })).0, &format!("DM2-10 form {form}: topupTip < 0"));
    }
    // form 0 reads neither field: a mode-2 order with recvThreshold 0 still fills by a new plain UTXO
    run_ok(
        n,
        &with_name(dm_fill(&f, &DmK::new(CondBP { recv_threshold: 0, ..mode2.clone() }, 4)).0, "DM2 form 0 ignores recvThreshold"),
    );

    // mode 1, the first fill: the delivery is the custody of n with the carrier
    let (mut s, ix) = dm_fill(&f, &DmK::new(fresh1.clone(), 4));
    dm_set_d(&f, &mut s, ix.lead, &TSt::plain(4 * WHOLE, &m));
    bad(s, "DM2-11 mode 1 continues: n delivered plain to the maker instead of into the custody");
    let (mut s, ix) = dm_fill(&f, &DmK::new(fresh1.clone(), 4));
    s.outputs[0].value -= 1;
    rebalance(&mut s, &ix);
    bad(s, "DM2-12 mode 1 first fill: the custody gets less than the carrier");
    let (mut s, _) = dm_fill(&f, &DmK::new(fresh1.clone(), 4));
    s.outputs[1].script_public_key = spk_of(&condb(n, &CondBP { qty: 6, ..fresh1.clone() }));
    bad(s, "DM2-13 mode 1 continues: bought not raised in the continuation");
    // mode 1 with a custody
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    dm_set_d(&f, &mut s, ix.lead, &TSt::plain(7 * WHOLE, &m));
    bad(s, "DM2-14 mode 1 continues: the custody released plain to the maker");
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    dm_set_d(&f, &mut s, ix.lead, &TSt::custody(7 * WHOLE, c).with(|x| x.borrow = 1));
    bad(s, "DM2-15 mode 1 continues: the new custody borrow-enabled");
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    let cont = ix.cont.unwrap();
    s.outputs[cont].value -= DC as u64;
    s.outputs[0].value += DC as u64;
    rebalance(&mut s, &ix);
    bad(s, "DM2-16 mode 1 with a custody: a second carrier leaves the escrow");
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    s.outputs[0].value -= 1;
    rebalance(&mut s, &ix);
    bad(s, "DM2-17 mode 1 with a custody: the custody's KAS taken");
    let ending = dm_shapes(&held, 0);
    let (mut s, ix) = dm_fill(&f, &ending[1]);
    dm_set_d(&f, &mut s, ix.lead, &TSt::custody(7 * WHOLE, c));
    bad(s, "DM2-18 mode 1 ends: the bought units left behind in a custody of the order's id");
    let (mut s, ix) = dm_fill(&f, &ending[1]);
    dm_set_d(&f, &mut s, ix.lead, &TSt::plain(7 * WHOLE, &taker));
    bad(s, "DM2-19 mode 1 ends: the bought units delivered to another key");
    let (mut s, ix) = dm_fill(&f, &ending[2]);
    s.outputs[0].value -= 1;
    rebalance(&mut s, &ix);
    bad(s, "DM2-20 mode 1 ends without a refund: D short of the custody's KAS plus the rest");

    // mode 2 form 1: a receive UTXO of exactly recvThreshold
    let k1 = DmK { form: 1, ..DmK::new(mode2.clone(), 4) };
    let (mut s, ix) = dm_fill(&f, &k1);
    dm_set_d(&f, &mut s, ix.lead, &TSt::recv(4 * WHOLE, &m, DM_THR + 1));
    bad(s, "DM2-21 form 1: the receive UTXO with another threshold");
    let (mut s, ix) = dm_fill(&f, &k1);
    dm_set_d(&f, &mut s, ix.lead, &TSt::plain(4 * WHOLE, &m));
    bad(s, "DM2-22 form 1: a plain UTXO delivered");
    let (mut s, ix) = dm_fill(&f, &DmK::new(mode2.clone(), 4));
    dm_set_d(&f, &mut s, ix.lead, &TSt::recv(4 * WHOLE, &m, DM_THR));
    bad(s, "DM2-23 form 0: a receive UTXO delivered");

    // mode 2 form 2: the top-up
    let k2 = DmK { form: 2, ..DmK::new(mode2.clone(), 4) };
    let recv = TSt::recv(DM_RECV_HAVE, &m, DM_THR);
    let topup = |r: TSt| dm_fill(&f, &DmK { recv: Some(r), ..k2.clone() }).0;
    run_ok(n, &with_name(topup(recv.with(|r| r.guard = thr_guard(2_000))), "DM2 top-up of a receive UTXO above recvThreshold"));
    // the successor is pinned to the maker's key and the order's commitment anyway, so these two deliver what the order
    // pins and only the order's check of the receive UTXO refuses them
    let (mut s, ix) = dm_fill(&f, &DmK { recv: Some(TSt::recv(DM_RECV_HAVE, &taker, DM_THR)), ..k2.clone() });
    dm_set_d(&f, &mut s, ix.lead, &recv.with(|r| r.amount += 4 * WHOLE));
    bad(s, "DM2-24 top-up of another key's receive UTXO");
    bad(topup(recv.with(|r| r.guard = thr_guard(DM_THR - 1))), "DM2-25 top-up of a receive UTXO below recvThreshold");
    bad(topup(recv.with(|r| r.guard[20] = 1)), "DM2-26 top-up of a receive UTXO with a non-canonical guard");
    let (mut s, ix) = dm_fill(&f, &DmK { recv: Some(recv.with(|r| r.ext = [0xef; 32])), ..k2.clone() });
    dm_set_d(&f, &mut s, ix.lead, &recv.with(|r| r.amount += 4 * WHOLE));
    bad(s, "DM2-27 top-up of a receive UTXO of another commitment");
    bad(topup(recv.with(|r| r.scheme = SCHEME_COVID)), "DM2-28 top-up of a receive UTXO with owner scheme 0x04");
    let (mut s, ix) = dm_fill(&f, &k2);
    if let Role::TokLeader { wit, .. } = &mut s.inputs[ix.lead].role {
        *wit = Wit::P2pk(f.maker_b);
    }
    set_tok_redeem(&mut s, ix.lead, t_redeem(&f.net.t, &TSt::plain(DM_RECV_HAVE, &m)));
    dm_set_d(&f, &mut s, ix.lead, &TSt::plain(DM_RECV_HAVE + 4 * WHOLE, &m));
    bad(s, "DM2-29 top-up of a plain UTXO of the maker (borrow disabled)");
    let (mut s, ix) = dm_fill(&f, &k2);
    let e = &s.inputs[ix.tok].entry;
    s.inputs[ix.tok].entry =
        UtxoEntry::new(e.amount, ScriptPublicKey::new(0, vec![OpTrue].into()), e.block_daa_score, false, e.covenant_id);
    bad(s, "DM2-30 top-up: the receive UTXO is not the P2SH of the script it pushes");
    let (mut s, ix) = dm_fill(&f, &k2);
    dm_set_d(
        &f,
        &mut s,
        ix.lead,
        &recv.with(|r| {
            r.amount += 4 * WHOLE;
            r.guard = thr_guard(DM_THR + 1);
        }),
    );
    bad(s, "DM2-31 top-up: the successor's threshold changed");
    let (mut s, ix) = dm_fill(&f, &k2);
    let cont = ix.cont.unwrap();
    s.outputs[cont].value -= 1;
    rebalance(&mut s, &ix);
    bad(s, "DM2-32 top-up: the escrow leaves topupTip + 1");
    let (mut s, ix) = dm_fill(&f, &k2);
    s.outputs[0].value -= 1;
    rebalance(&mut s, &ix);
    bad(s, "DM2-33 top-up: the receive UTXO's KAS taken");
    // an order whose escrow does not cover the price and the tip cannot end by a top-up (rem + KAS put on D >= 0)
    let end = mode2.with_qty(4).armed();
    let short = DmK { form: 2, leg: 1, v: Some(4 * (end.worst() + end.tip) + DM_TT - 1), ..DmK::new(end.clone(), 4) };
    let (mut s, ix) = dm_fill(&f, &short);
    s.outputs[0].value = DM_RECV_KAS as u64;
    rebalance(&mut s, &ix);
    bad(s, "DM2-34 top-up ends with an escrow short of the tip (rem + KAS on D < 0)");
    run_ok(
        n,
        &with_name(
            dm_fill(&f, &DmK { v: Some(4 * (end.worst() + end.tip) + DM_TT), ..short.clone() }).0,
            "DM2 top-up ends, escrow exactly price + tip",
        ),
    );
    // the token program: a top-up must raise the receive UTXO above its threshold (spec section 6.6), the builder uses form 1
    let (s, ix) = dm_fill(&f, &DmK { recv: Some(recv.with(|r| r.guard = thr_guard(4 * WHOLE))), ..k2.clone() });
    run_bad(n, &with_name(s, "DM2-35 top-up of n <= the receive UTXO's threshold (token program)"), ix.lead);
}

/// DLV-07: two conditional buys of one maker (inputs 0, 1), the receive UTXO leading at input 2. Order 0 tops it up (output
/// 0, its successor); order 1 delivers a new receive UTXO (form 1), or with `both` names the receive UTXO as form 2 and
/// delivers a copy of its state at output 1 (the attack).
fn dm_two_topups(f: &Fx, both: bool) -> Scn {
    let t = &f.net.t;
    let m = pk(&f.maker_b);
    let (ca, cb) = (dm_cp(m, 2, 0), dm_cp(m, 2, 0).with_qty(8));
    let (c0, c1) = (cov(DMC), cov(DMC + 1));
    let recv = TSt::recv(DM_RECV_HAVE, &m, DM_THR);
    let (na, nb_) = (2 * WHOLE, 3 * WHOLE);
    let d0 = recv.with(|r| r.amount += na);
    let d1 = if both { recv.with(|r| r.amount += nb_) } else { TSt::recv(nb_, &m, DM_THR) };
    let sold = TSt::plain(na + nb_ + if both { DM_RECV_HAVE } else { 0 }, &pk(&f.taker));
    let form1 = if both { 2 } else { 1 };
    let settle = |cp: &CondBP, n: i64, form: i64, c: Hash| {
        call(&condb(&f.net, cp), "settle", vec![nb(n), iv(2), iv(0), iv(0), iv(0), iv(form)], "condb.settle", dm_value(cp), c, 2_000)
    };
    let cont = |cp: &CondBP, n: i64, form: i64, c: Hash, i: u16| {
        let left = dm_value(cp) - bid_all_in(n / WHOLE, cp.leg_price(0), cp.tip) - dm_released(cp, form);
        out(left, spk_of(&condb(&f.net, &CondBP { qty: cp.qty - n / WHOLE, ..cp.clone() })), Some((i, c)))
    };
    let mut s = Scn {
        name: String::new(),
        inputs: vec![
            settle(&ca, na, 2, c0),
            settle(&cb, nb_, form1, c1),
            t_in(t, DM_RECV_KAS, &recv, Some(&[d0, d1]), Wit::Borrow, 1_000),
            t_in(t, CARRIER, &sold, None, Wit::P2pk(f.taker), 1_000),
        ],
        outputs: vec![
            t_out(t, DM_RECV_KAS, &d0, 2),
            t_out(t, if both { DM_RECV_KAS } else { DC }, &d1, 2),
            cont(&ca, na, 2, c0, 0),
            cont(&cb, nb_, form1, c1, 1),
            out(0, p2pk_spk(&pk(&f.taker)), None),
        ],
        lock_time: NOW,
        payload: vec![],
    };
    balance(&mut s, 4);
    s
}

/// DLV-07: a top-up's delivery is the receive UTXO's successor, so a second order cannot claim the same receive UTXO.
#[test]
fn dm_second_topup() {
    for f in [fx(), fx_pm()] {
        let n = &f.net;
        run_ok(n, &with_name(dm_two_topups(&f, false), "DM2-36+ one maker, two orders: order 0 tops up, order 1 a new receive UTXO"));
        run_bad(n, &with_name(dm_two_topups(&f, true), "DM2-36 one maker, two orders both top up the receive UTXO"), 1);
    }
}

/// DM3: the stray guard. A fill lets through only the bought-custody it names and authenticates.
#[test]
fn dm_stray_guard() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_b);
    let taker = pk(&f.taker);
    let c = cov(DMC);
    let t = &f.net.t;
    let held = dm_cp(m, 1, 3 * WHOLE);
    // a further token input, its units to the taker: owned by the order's id it is a stray, owned by the taker it is fine
    let extra = |stray: bool| {
        let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
        let (st, wit) =
            if stray { (TSt::custody(2 * WHOLE, c), Wit::CovId) } else { (TSt::plain(2 * WHOLE, &taker), Wit::P2pk(f.taker)) };
        s.inputs.push(t_in(t, CARRIER, &st, None, wit, 1_500));
        dm_add_tok_out(&f, &mut s, ix.lead, CARRIER, &TSt::plain(2 * WHOLE, &taker));
        rebalance(&mut s, &ix);
        s
    };
    run_ok(n, &with_name(extra(false), "DM3 control: a further token input of the taker next to the custody"));
    run_bad(n, &with_name(extra(true), "DM3-01 a second UTXO of the order's id next to its custody (a stray)"), 0);
    // a look-alike custody: one more unit than bought (the extra unit to the taker)
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    set_tok_redeem(&mut s, ix.tok, t_redeem(t, &TSt::custody(4 * WHOLE, c)));
    dm_add_tok_out(&f, &mut s, ix.lead, 0, &TSt::plain(WHOLE, &taker));
    run_bad(n, &with_name(s, "DM3-02 the named custody holds more than bought"), 0);
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    set_tok_redeem(&mut s, ix.tok, t_redeem(t, &TSt::custody(3 * WHOLE, c).with(|x| x.ext = [0xef; 32])));
    run_bad(n, &with_name(s, "DM3-03 the named custody carries another commitment"), 0);
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    set_tok_redeem(&mut s, ix.tok, t_redeem(t, &TSt::custody(3 * WHOLE, c).with(|x| x.borrow = 1)));
    run_bad(n, &with_name(s, "DM3-04 the named custody is borrow-enabled"), 0);
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    let e = &s.inputs[ix.tok].entry;
    s.inputs[ix.tok].entry =
        UtxoEntry::new(e.amount, ScriptPublicKey::new(0, vec![OpTrue].into()), e.block_daa_score, false, e.covenant_id);
    run_bad(n, &with_name(s, "DM3-05 the named custody is not the P2SH of the script it pushes"), 0);
    // the fill names the taker's tokens: the custody is then an unnamed input of the order's id
    let (mut s, ix) = dm_fill(&f, &DmK::new(held.clone(), 4));
    set_arg(&mut s, 0, 1, iv(ix.lead as i64));
    run_bad(n, &with_name(s, "DM3-06 the custody present but not named by the fill"), 0);
    // bought == 0: no input of the order's id at all, even one named by the fill
    let (mut s, ix) = dm_fill(&f, &DmK::new(dm_cp(m, 1, 0), 4));
    s.inputs.push(t_in(t, CARRIER, &TSt::custody(2 * WHOLE, c), None, Wit::CovId, 1_500));
    dm_add_tok_out(&f, &mut s, ix.lead, CARRIER, &TSt::plain(2 * WHOLE, &taker));
    set_arg(&mut s, 0, 1, iv(2));
    rebalance(&mut s, &ix);
    run_bad(n, &with_name(s, "DM3-07 bought 0: a UTXO of the order's id named by the fill"), 0);
    // on the 8 / 8 program, the custody at every token slot, and a stray at every slot next to it
    let f8 = fx8();
    let taker = pk(&f8.taker);
    for slot in 0..4usize {
        for stray in [false, true] {
            let (mut s, ix) = dm_fill(&f8, &DmK::new(held.clone(), 4));
            // move the custody (input 2) to token slot `slot` by putting `slot` taker units before it
            let cust = s.inputs.remove(ix.tok);
            for _ in 0..slot.saturating_sub(1) {
                s.inputs.push(t_in(&f8.net.t, CARRIER, &TSt::plain(WHOLE, &taker), None, Wit::P2pk(f8.taker), 1_000));
                dm_add_tok_out(&f8, &mut s, ix.lead, CARRIER, &TSt::plain(WHOLE, &taker));
            }
            let at = if slot == 0 { 1 } else { s.inputs.len() };
            if slot == 0 {
                // the custody leads: it takes the leader's states, the taker's tokens delegate
                let mut lead = s.inputs.remove(1);
                let mut cust = cust;
                if let (Role::TokLeader { next, .. }, Role::TokDelegate { redeem, wit }) = (&lead.role, &cust.role) {
                    cust.role = Role::TokLeader { redeem: redeem.clone(), next: next.clone(), wit: wit.clone() };
                }
                if let Role::TokLeader { redeem, wit, .. } = &lead.role {
                    lead.role = Role::TokDelegate { redeem: redeem.clone(), wit: wit.clone() };
                }
                s.inputs.insert(1, cust);
                s.inputs.insert(2, lead);
            } else {
                s.inputs.push(cust);
            }
            set_arg(&mut s, 0, 1, iv(at as i64));
            if stray {
                s.inputs.push(t_in(&f8.net.t, CARRIER, &TSt::custody(2 * WHOLE, c), None, Wit::CovId, 1_500));
                dm_add_tok_out(&f8, &mut s, 1, CARRIER, &TSt::plain(2 * WHOLE, &taker));
            }
            rebalance(&mut s, &ix);
            let name = format!("DM3-08 8/8: custody at token slot {slot}{}", if stray { ", a stray after it" } else { "" });
            if stray {
                run_bad(&f8.net, &with_name(s, &name), 0);
            } else {
                run_ok(&f8.net, &with_name(s, &name));
            }
        }
    }
}

/// DM4: trigger and condition interplay. The stop leg arms in its own fill from a resting bid's fill in every mode, the
/// update arms an order that holds bought units without touching them, and neither reads the custody as evidence.
#[test]
fn dm_trigger_interplay() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_b);
    let t = &f.net.t;
    let c = cov(DMC);
    for (mode, form, bought) in [(0, 0, 0), (1, 0, 0), (1, 0, 3 * WHOLE), (2, 0, 0), (2, 1, 0), (2, 2, 0)] {
        let cp = dm_cp(m, mode, bought);
        for qty in [10, 4] {
            let mut k = DmK { form, leg: 1, ev: Some(arm_ev()), ..DmK::new(cp.with_qty(qty), 4) };
            if qty == 4 {
                // the ending stop fill spends the whole escrow: 1,000 sompi ride on D
                k.v = Some(4 * (cp.worst() + cp.tip) + dm_released(&cp, form) + 1_000);
            }
            let (s, _) = dm_fill(&f, &k);
            let name = format!("DM4 {} (stop leg armed in its fill by a resting bid's fill)", s.name);
            run_ok(n, &with_name(s, &name));
        }
        let (s, _) = dm_fill(&f, &DmK { form, leg: 1, ..DmK::new(cp.clone(), 4) });
        run_bad(n, &with_name(s, &format!("DM4-01 mode {mode} form {form} bought {bought}: unarmed stop fill without evidence")), 0);
        let (s, _) = dm_fill(&f, &DmK { form, leg: 1, ev: Some(Ev::bid(cp.stop - 1)), ..DmK::new(cp.clone(), 4) });
        run_bad(n, &with_name(s, &format!("DM4-02 mode {mode} form {form} bought {bought}: evidence below the stop")), 0);
    }
    // update arms a mode-1 order holding 3 whole and keeps bought
    let held = dm_cp(m, 1, 3 * WHOLE);
    run_ok(n, &with_name(condb_update(&f, &held, &held.armed(), &arm_ev(), 0), "DM4 update arms an order with a custody"));
    run_bad(
        n,
        &with_name(condb_update(&f, &held, &CondBP { bought: 0, ..held.armed() }, &arm_ev(), 0), "DM4-03 update zeroes bought"),
        0,
    );
    let mut s = condb_update(&f, &held, &held.armed(), &arm_ev(), 0);
    let l = push_tok(
        &f,
        &mut s,
        DM_CUST_KAS,
        3 * WHOLE,
        &c.as_bytes(),
        SCHEME_COVID,
        TOKEN_COV,
        Wit::CovId,
        1_500,
        vec![tok_state(3 * WHOLE, &c.as_bytes(), SCHEME_COVID)],
    );
    s.outputs.push(out(DM_CUST_KAS, t.spk(3 * WHOLE, &c.as_bytes(), SCHEME_COVID), Some((l as u16, TOKEN_COV))));
    run_bad(n, &with_name(s, "DM4-04 update spends the order's custody (pinned nowhere)"), 0);
}

/// One order of a batch.
struct DmLeg {
    cp: CondBP,
    n: i64,
    form: i64,
    c: u8,
}
/// A taker sells into several partially filled orders at once (order i at input i delivers at output i, continues at
/// output legs + i). Token inputs: the top-ups' receive UTXOs, then the custodies, then the taker's tokens; the first leads
/// and authorises every delivery.
fn dm_batch(f: &Fx, legs: &[DmLeg], name: &str) -> Scn {
    let t = &f.net.t;
    let taker = pk(&f.taker);
    let k = legs.len();
    let mut toks: Vec<(i64, TSt, Wit)> = vec![];
    let mut tok_of = vec![usize::MAX; k];
    for (i, l) in legs.iter().enumerate() {
        if l.cp.mode == 2 && l.form == 2 {
            tok_of[i] = k + toks.len();
            toks.push((DM_RECV_KAS, TSt::recv(DM_RECV_HAVE, &l.cp.maker, DM_THR), Wit::Borrow));
        }
    }
    for (i, l) in legs.iter().enumerate() {
        if l.cp.mode == 1 && l.cp.bought > 0 {
            tok_of[i] = k + toks.len();
            toks.push((DM_CUST_KAS, TSt::custody(l.cp.bought, cov(l.c)), Wit::CovId));
        }
    }
    let total: i64 = legs.iter().map(|l| l.n * WHOLE).sum();
    let taker_at = k + toks.len();
    toks.push((CARRIER, TSt::plain(total, &taker), Wit::P2pk(f.taker)));
    let mut inputs = vec![];
    let mut ds = vec![];
    let mut outputs = vec![];
    let mut conts = vec![];
    for (i, l) in legs.iter().enumerate() {
        assert!(l.n < l.cp.qty, "dm_batch: partial fills only");
        let cp = &l.cp;
        let c = cov(l.c);
        let nn = l.n * WHOLE;
        let tok = if tok_of[i] == usize::MAX { taker_at } else { tok_of[i] };
        let v = dm_value(cp);
        let spend = bid_all_in(l.n, cp.tp, cp.tip);
        let custody = cp.mode == 1 && cp.bought > 0;
        let topup = cp.mode == 2 && l.form == 2;
        let (d, d_kas) = if cp.mode == 1 {
            (TSt::custody(cp.bought + nn, c), if custody { DM_CUST_KAS } else { cp.dc })
        } else if topup {
            (TSt::recv(DM_RECV_HAVE + nn, &cp.maker, DM_THR), DM_RECV_KAS)
        } else if cp.mode == 2 && l.form == 1 {
            (TSt::recv(nn, &cp.maker, cp.recv_threshold), cp.dc)
        } else {
            (TSt::plain(nn, &cp.maker), cp.dc)
        };
        inputs.push(call(
            &condb(&f.net, cp),
            "settle",
            vec![nb(nn), iv(tok as i64), iv(0), iv(0), iv(0), iv(l.form)],
            "condb.settle",
            v,
            c,
            2_000,
        ));
        outputs.push(t_out(t, d_kas, &d, k));
        ds.push(d);
        let next = CondBP { qty: cp.qty - l.n, bought: if cp.mode == 1 { cp.bought + nn } else { 0 }, ..cp.clone() };
        conts.push(out(v - spend - dm_released(cp, l.form), spk_of(&condb(&f.net, &next)), Some((i as u16, c))));
    }
    for (j, (kas, st, wit)) in toks.into_iter().enumerate() {
        inputs.push(t_in(t, kas, &st, (j == 0).then_some(&ds[..]), wit, 1_500));
    }
    outputs.extend(conts);
    outputs.push(out(0, p2pk_spk(&taker), None));
    let change = outputs.len() - 1;
    let mut s = Scn { name: name.into(), inputs, outputs, lock_time: NOW, payload: vec![] };
    balance(&mut s, change);
    s
}

/// DM5: positional and ordering rules (spec section 6) on the 3 / 3 program.
#[test]
fn dm_ordering_rules() {
    let f = fx();
    let n = &f.net;
    let (ma, mb) = (pk(&f.maker_a), pk(&f.maker_b));
    let leg = |cp: CondBP, form: i64, c: u8| DmLeg { cp, n: 2, form, c };
    run_ok(
        n,
        &dm_batch(
            &f,
            &[leg(dm_cp(ma, 2, 0), 2, 0xe1), leg(dm_cp(mb, 1, 3 * WHOLE), 0, 0xe2)],
            "DM5 top-up first + a mode-1 order with a custody",
        ),
    );
    run_ok(
        n,
        &dm_batch(
            &f,
            &[leg(dm_cp(ma, 1, 3 * WHOLE), 0, 0xe1), leg(dm_cp(mb, 1, 4 * WHOLE), 0, 0xe2)],
            "DM5 two mode-1 orders with their custodies",
        ),
    );
    run_ok(n, &dm_batch(&f, &[leg(dm_cp(ma, 2, 0), 2, 0xe1), leg(dm_cp(mb, 2, 0), 1, 0xe2)], "DM5 top-up first + a new receive UTXO"));
    run_ok(
        n,
        &dm_batch(&f, &[leg(dm_cp(ma, 1, 3 * WHOLE), 0, 0xe1), leg(dm_cp(mb, 0, 0), 0, 0xe2)], "DM5 custody first, mode 0 second"),
    );
    // the topped-up order is the token's lowest-index delivering order: its delivery is the leader's first output
    let s = dm_batch(&f, &[leg(dm_cp(ma, 0, 0), 0, 0xe1), leg(dm_cp(mb, 2, 0), 2, 0xe2)], "DM5-01 top-up behind another delivery");
    run_bad(n, &s, 2);
    // at most one top-up per token per transaction (only the leader borrows)
    let s = dm_batch(&f, &[leg(dm_cp(ma, 2, 0), 2, 0xe1), leg(dm_cp(mb, 2, 0), 2, 0xe2)], "DM5-02 two top-ups in one transaction");
    run_bad(n, &s, 3);
    // the receive UTXO must lead: as a delegate it has no borrow path
    let (mut s, ix) = dm_fill(&f, &DmK { form: 2, ..DmK::new(dm_cp(mb, 2, 0), 4) });
    let recv = s.inputs.remove(1);
    let mut sold = s.inputs.remove(1);
    if let (Role::TokLeader { next, .. }, Role::TokDelegate { redeem, wit }) = (&recv.role, &sold.role) {
        sold.role = Role::TokLeader { redeem: redeem.clone(), next: next.clone(), wit: wit.clone() };
    }
    let mut recv = recv;
    if let Role::TokLeader { redeem, wit, .. } = &recv.role {
        recv.role = Role::TokDelegate { redeem: redeem.clone(), wit: wit.clone() };
    }
    s.inputs.insert(1, sold);
    s.inputs.insert(2, recv);
    set_arg(&mut s, 0, 1, iv(2));
    rebalance(&mut s, &ix);
    run_bad(n, &with_name(s, "DM5-03 the receive UTXO as a delegate (not the leader)"), 2);
    // the delivery of order i is output i: a top-up's successor at output 1 is not order 0's delivery
    let (mut s, ix) = dm_fill(&f, &DmK { form: 2, ..DmK::new(dm_cp(mb, 2, 0), 4) });
    s.outputs.swap(0, 1);
    rebalance(&mut s, &ix);
    run_bad(n, &with_name(s, "DM5-04 top-up successor not at the order's own index"), 0);
    // DLV-07 with one order (KobBid's PO08 / NO08): the order at input 1 tops up the receive UTXO (input 2), its delivery D
    // at output 1. With `fake`, the receive UTXO's real successor (the leader's first output, grown by DM_THR + 1 that the
    // seller pays) is output 0 and D a copy of the receive state grown by n: OpAuthOutputIdx(tokIn, 0) is 0, not the order
    let one = |fake: bool, name: &str| {
        let t = &f.net.t;
        let (mut s, ix) = dm_fill(&f, &DmK { form: 2, ..DmK::new(dm_cp(mb, 2, 0), 4) });
        s.inputs.insert(0, p2pk_in(&f.taker, KAS));
        for o in s.outputs.iter_mut() {
            if let Some(b) = o.covenant.as_mut() {
                b.authorizing_input += 1;
            }
        }
        set_arg(&mut s, 1, 1, iv(2));
        if fake {
            let recv = TSt::recv(DM_RECV_HAVE, &mb, DM_THR);
            let succ = recv.with(|r| r.amount += DM_THR + 1);
            s.outputs.insert(0, t_out(t, DM_RECV_KAS, &succ, 2));
            if let Role::TokLeader { next, .. } = &mut s.inputs[2].role {
                next.insert(0, succ.val());
            }
            let sold = TSt::plain(4 * WHOLE + DM_RECV_HAVE + DM_THR + 1, &pk(&f.taker));
            s.inputs[3] = t_in(t, CARRIER, &sold, None, Wit::P2pk(f.taker), 1_000);
        } else {
            s.outputs.insert(0, out(KAS, p2pk_spk(&pk(&f.taker)), None));
        }
        balance(&mut s, ix.change + 1);
        with_name(s, name)
    };
    run_ok(n, &one(false, "DM5-05+ one order at input 1 tops up the receive UTXO (output 0 a KAS output)"));
    let s = one(true, "DM5-05 one order: the receive UTXO's successor at output 0, the order's output 1 a copy of its state");
    run_bad(n, &s, 1);
    // only the order refuses it: the token accepts the successor at output 0 and the copy at output 1
    let (tx, entries) = build(n, &s, &[]);
    let res = execute(&tx, &entries).expect("DM5-05 executes");
    assert!(res.iter().enumerate().all(|(i, r)| i == 1 || r.is_ok()), "DM5-05: only the order (input 1) refuses");
    // a terminal top-up with a refund: the refund at M - 1 - i, the successor at i
    let ending = dm_shapes(&dm_cp(mb, 2, 0), 2);
    run_ok(n, &with_name(dm_fill(&f, &ending[1]).0, "DM5 terminal top-up with its refund last"));
}

/// The bought-custody of `cp` (cov 0xe1, 3 whole) refunded with the escrow by anyone at expiry: [0] the escrow to the maker,
/// [1] the custody released plain to the maker at its own input index.
fn dm_refund(f: &Fx, cp: &CondBP) -> Scn {
    let t = &f.net.t;
    let c = cov(DMC);
    let v = dm_value(cp);
    let rel = TSt::plain(cp.bought, &cp.maker);
    Scn {
        name: "DM refund".into(),
        inputs: vec![
            call(&condb(&f.net, cp), "refund", vec![], "condb.refund", v, c, (EXPIRY - 1_000) as u64),
            t_in(t, DM_CUST_KAS, &TSt::custody(cp.bought, c), Some(&[rel]), Wit::CovId, 1_500),
        ],
        outputs: vec![out(v - REFUND_TIP, p2pk_spk(&cp.maker), None), t_out(t, DM_CUST_KAS, &rel, 1)],
        lock_time: EXPIRY as u64,
        payload: vec![],
    }
}

/// DM6: the order's end without the maker's signature never leaves a bought-custody behind (refund()).
#[test]
fn dm_refund_releases_the_custody() {
    let f = fx();
    let n = &f.net;
    let t = &f.net.t;
    let m = pk(&f.maker_b);
    let taker = pk(&f.taker);
    let c = cov(DMC);
    let held = dm_cp(m, 1, 3 * WHOLE);
    run_ok(n, &with_name(dm_refund(&f, &held), "DM6 refund: escrow at i, the custody released whole at its own index"));
    run_ok(n, &with_name(condb_refund(&f, &dm_cp(m, 1, 0)), "DM6 refund of a mode-1 order that bought nothing"));
    let bad = |s: Scn, name: &str| run_bad(n, &with_name(s, name), 0);
    let mut s = dm_refund(&f, &held);
    dm_set_tok_out(&f, &mut s, 1, 1, 0, &TSt::plain(3 * WHOLE, &taker));
    bad(s, "DM6-01 refund: the custody released to another key");
    let mut s = dm_refund(&f, &held);
    dm_set_tok_out(&f, &mut s, 1, 1, 0, &TSt::custody(3 * WHOLE, c));
    bad(s, "DM6-02 refund: the custody kept under the order's id");
    let mut s = dm_refund(&f, &held);
    dm_set_tok_out(&f, &mut s, 1, 1, 0, &TSt::recv(3 * WHOLE, &m, DM_THR));
    bad(s, "DM6-03 refund: the custody released borrow-enabled");
    let mut s = dm_refund(&f, &held);
    s.outputs[1].value -= 1;
    bad(s, "DM6-04 refund: the custody's KAS taken");
    let mut s = dm_refund(&f, &held);
    s.outputs.insert(1, out(0, p2pk_spk(&taker), None));
    bad(s, "DM6-05 refund: the release not at the custody's own index");
    let mut s = dm_refund(&f, &held);
    s.inputs.push(t_in(t, CARRIER, &TSt::custody(2 * WHOLE, c), None, Wit::CovId, 1_500));
    dm_add_tok_out(&f, &mut s, 1, CARRIER, &TSt::plain(2 * WHOLE, &taker));
    bad(s, "DM6-06 refund: a stray of the order's id next to the custody");
    let mut s = dm_refund(&f, &held);
    set_tok_redeem(&mut s, 1, t_redeem(t, &TSt::custody(4 * WHOLE, c)));
    dm_add_tok_out(&f, &mut s, 1, 0, &TSt::plain(WHOLE, &taker));
    bad(s, "DM6-07 refund: a look-alike custody (more than bought)");
    let mut s = dm_refund(&f, &held);
    s.inputs.truncate(1);
    s.outputs.truncate(1);
    bad(s, "DM6-08 refund of an order holding bought units without its custody");
    let mut s = condb_refund(&f, &dm_cp(m, 1, 0));
    let st = TSt::plain(2 * WHOLE, &taker);
    s.inputs.push(t_in(t, CARRIER, &TSt::custody(2 * WHOLE, c), Some(&[st]), Wit::CovId, 1_500));
    s.outputs.push(t_out(t, CARRIER, &st, 1));
    bad(s, "DM6-09 refund with bought 0 and a token UTXO of the order's id");
    // output 1 carries the release's script but no covenant binding; the bound release behind it goes to the taker
    let mut s = dm_refund(&f, &held);
    let copy = out(DM_CUST_KAS, s.outputs[1].script_public_key.clone(), None);
    dm_set_tok_out(&f, &mut s, 1, 1, 0, &TSt::plain(3 * WHOLE, &taker));
    s.outputs.insert(1, copy);
    s.inputs.push(p2pk_in(&f.taker, DM_CUST_KAS));
    bad(s, "DM6-10 refund: output 1 an unbound copy of the release, the custody to the taker");
}

/// DM7: claims through cancel (spec section 7): the maker's SIGHASH_ALL signature moves the custody in every shape.
#[test]
fn dm_claims_through_cancel() {
    let f = fx();
    let n = &f.net;
    let t = &f.net.t;
    let m = pk(&f.maker_b);
    let c = cov(DMC);
    let held = CondBP { qty: 6, ..dm_cp(m, 1, 3 * WHOLE) };
    let v = dm_value(&held);
    let fresh = CondBP { bought: 0, ..held.clone() };
    let order = |kp: Keypair| call(&condb(n, &held), "cancel", vec![Arg::Sig(kp, 0x01)], "condb.cancel", v, c, 2_000);
    let custody = |next: &[TSt]| t_in(t, DM_CUST_KAS, &TSt::custody(3 * WHOLE, c), Some(next), Wit::CovId, 1_500);
    let wallet = |units: i64| t_in(t, CARRIER, &TSt::plain(units, &m), None, Wit::P2pk(f.maker_b), 1_000);
    let fund = || p2pk_in(&f.maker_b, 20 * KAS);
    let close = |mut s: Scn| {
        s.outputs.push(out(0, p2pk_spk(&m), None));
        let l = s.outputs.len() - 1;
        balance(&mut s, l);
        s
    };
    // CL1 claim: the order continues with bought 0 and one more carrier, the maker gets the custody plain
    let cl1 = |kp: Keypair| {
        let st = TSt::plain(3 * WHOLE, &m);
        close(Scn {
            name: "DM7 CL1 claim".into(),
            inputs: vec![order(kp), custody(&[st]), fund()],
            outputs: vec![out(v + DC, spk_of(&condb(n, &fresh)), Some((0, c))), t_out(t, DM_CUST_KAS, &st, 1)],
            lock_time: NOW,
            payload: vec![],
        })
    };
    run_ok(n, &cl1(f.maker_b));
    run_bad(n, &with_name(cl1(f.taker), "DM7-01 CL1 signed by another key"), 0);
    // CL2 claim and merge: custody + two wallet UTXOs -> one plain UTXO
    let st = TSt::plain(6 * WHOLE, &m);
    run_ok(
        n,
        &close(Scn {
            name: "DM7 CL2 claim and merge with 2 wallet UTXOs".into(),
            inputs: vec![order(f.maker_b), custody(&[st]), wallet(WHOLE), wallet(2 * WHOLE), fund()],
            outputs: vec![out(v + DC, spk_of(&condb(n, &fresh)), Some((0, c))), t_out(t, DM_CUST_KAS + 2 * CARRIER, &st, 1)],
            lock_time: NOW,
            payload: vec![],
        }),
    );
    // CL3 claim and place: the escrow back to the maker, custody + one wallet UTXO -> the custody of a new KobAsk of 4 whole
    let ask = n.ask(&AskP { qty: 4, ..AskP::new(m, P250) });
    let mut s = Scn {
        name: "DM7 CL3 claim and place a KobAsk".into(),
        inputs: vec![order(f.maker_b), custody(&[TSt::plain(0, &m)]), fund(), wallet(WHOLE)],
        outputs: vec![out(v, p2pk_spk(&m), None), out(CARRIER, spk_of(&ask), None)],
        lock_time: NOW,
        payload: vec![],
    };
    let ask_id = regen(&mut s, 1, 2);
    s.outputs.push(t_out(t, CARRIER, &TSt::custody(4 * WHOLE, ask_id), 1));
    dm_set_tok_out(&f, &mut s, 1, 2, 0, &TSt::custody(4 * WHOLE, ask_id));
    run_ok(n, &close(s));
    // CL4 cancel: escrow and custody to the maker
    let st = TSt::plain(3 * WHOLE, &m);
    run_ok(
        n,
        &close(Scn {
            name: "DM7 CL4 cancel with the custody".into(),
            inputs: vec![order(f.maker_b), custody(&[st]), fund()],
            outputs: vec![out(v, p2pk_spk(&m), None), t_out(t, DM_CUST_KAS, &st, 1)],
            lock_time: NOW,
            payload: vec![],
        }),
    );
}

/// DM8: KobIfdAsk hands exitMode, exitRecvThreshold and exitTopupTip to every exit, with bought = 0; a repeating entry's
/// exits are mode 0; the merge reads the delivery block as the entry books it.
#[test]
fn dm_ifd_exit_fields() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_a);
    let with_exit = |mode: i64, thr: i64, tip: i64| {
        let exit = CondBP { mode, recv_threshold: thr, topup_tip: tip, ..ifda_exit(m) };
        IfdAP { exit_mode: mode, exit_thr: thr, exit_tip: tip, exit, ..ifda_p(&f) }
    };
    for (mode, thr, tip) in [(0, 0, 0), (1, 0, 0), (2, DM_THR, DM_TT)] {
        let ip = with_exit(mode, thr, tip);
        run_ok(n, &with_name(ifda_fill(&f, &ip, 10, 4, IFDA_VALUE), &format!("DM8 entry fill, exit mode {mode}")));
        run_ok(n, &with_name(ifda_fill(&f, &ip, 4, 4, IFDA_VALUE), &format!("DM8 entry sells out, exit mode {mode}")));
    }
    // the exit's state the entry writes: any other delivery block is refused
    let ip = with_exit(1, 0, 0);
    for (x, name) in [
        (CondBP { mode: 0, ..ip.exit.clone() }, "DM8-01 exit written with mode 0 (entry: 1)"),
        (CondBP { bought: WHOLE, ..ip.exit.clone() }, "DM8-02 exit written with bought > 0"),
        (CondBP { recv_threshold: 5, ..ip.exit.clone() }, "DM8-03 exit written with another recvThreshold"),
        (CondBP { topup_tip: 5, ..ip.exit.clone() }, "DM8-04 exit written with another topupTip"),
    ] {
        let mut s = ifda_fill(&f, &ip, 10, 4, IFDA_VALUE);
        s.outputs[0].script_public_key = spk_of(&condb(n, &x.with_qty(4)));
        regen(&mut s, 0, 0);
        run_bad(n, &with_name(s, name), 0);
    }
    // an exit of mode 1 then buys back into its own custody and ends with one plain UTXO
    let x = ip.exit.with_qty(4);
    let xv = ask_all_in(4, ip.price, ip.tip) + 4 * ip.prefund + ip.exit_carrier;
    run_ok(
        n,
        &with_name(dm_fill(&f, &DmK { v: Some(xv), ..DmK::new(x.clone(), 2) }).0, "DM8 the mode-1 exit buys 2 of 4 into its custody"),
    );
    let x2 = CondBP { qty: 2, bought: 2 * WHOLE, ..x.clone() };
    let xv2 = xv - bid_all_in(2, x.tp, x.tip) - DC;
    run_ok(n, &with_name(dm_fill(&f, &DmK { v: Some(xv2), ..DmK::new(x2, 2) }).0, "DM8 the mode-1 exit ends: 4 whole to the maker"));

    // a repeating entry: its exits are mode 0
    let s = rpta_fill(&f, &RaKnobs::new(10, 4, 21));
    run_ok(n, &with_name(s.clone(), "DM8 repeating entry books a mode-0 exit"));
    let ip1 = IfdAP { exit_mode: 1, exit: CondBP { mode: 1, ..ifda_exit(m) }, ..rpta_p(&f, 10, 21) };
    let mut s1 = s.clone();
    set_art(&mut s1, 0, ifda(n, &ip1));
    s1.outputs[0].script_public_key = spk_of(&condb(n, &booked_exit_b(&ip1, 4, 0)));
    s1.outputs[1].script_public_key = spk_of(&ifda(n, &IfdAP { qty: 6, rpt: 17, ..ip1.clone() }));
    regen(&mut s1, 0, 0);
    run_bad(n, &with_name(s1, "DM8-05 repeating entry with exitMode 1"), 0);
    // the same entry once its re-arms are used up (rptAmount 1) still writes mode-0 exits only
    let ip2 = IfdAP { rpt_base: Some(1), ..ip1.clone() };
    let mut s2 = ifda_fill(&f, &IfdAP { rpt_base: Some(1), ..rpta_p(&f, 10, 0) }, 10, 4, IFDA_VALUE);
    run_ok(n, &with_name(s2.clone(), "DM8 repeating entry with no re-arms left, exit mode 0"));
    set_art(&mut s2, 0, ifda(n, &ip2));
    s2.outputs[0].script_public_key = spk_of(&condb(n, &ip2.exit.with_qty(4)));
    s2.outputs[1].script_public_key = spk_of(&ifda(n, &IfdAP { qty: 6, ..ip2.clone() }));
    regen(&mut s2, 0, 0);
    run_bad(n, &with_name(s2, "DM8-06 repeating entry (no re-arms left) with exitMode 1"), 0);

    // merge: the booked exit's delivery block is compared; the exit refuses a re-arm while it holds bought units
    run_ok(n, &with_name(rpta_merge(&f, &MergeBKnobs::new(&f, 6, 4, 3)), "DM8 merge of a mode-0 booked exit"));
    let k = MergeBKnobs::new(&f, 6, 4, 3);
    let xb = booked_exit_b(&k.entry, 4, 0);
    let s = rpta_merge(&f, &MergeBKnobs { exit: Some(CondBP { recv_threshold: 5, ..xb.clone() }), ..k.clone() });
    run_bad(n, &with_name(s, "DM8-07 merge of a look-alike exit with another delivery block"), 2);
    let s = rpta_merge(&f, &MergeBKnobs { exit: Some(CondBP { mode: 1, bought: WHOLE, ..xb.clone() }), ..k.clone() });
    run_bad(n, &with_name(s, "DM8-08 a booked exit holding bought units re-arms"), 0);
}

/// DM9: layouts, sizes and the sig-op bound of the changed templates (spec sections 2 and 9).
#[test]
fn dm_layout_and_budget() {
    let f = fx();
    let n = &f.net;
    let m = pk(&f.maker_b);
    let le = |s: &[u8], a: usize| i64::from_le_bytes(s[a..a + 8].try_into().unwrap());
    let cp = CondBP { mode: 2, recv_threshold: 777, topup_tip: 555, bought: 4_321, qty: 7, armed: 1, ..CondBP::oco(m) };
    let a = condb(n, &cp);
    let b = bytecode(&a);
    assert_eq!(state_layout(&a).len, 417, "KobCondBid state");
    for (at, v, name) in [(382, 2, "mode"), (391, 777, "recvThreshold"), (400, 555, "topupTip"), (409, 4_321, "bought")] {
        assert_eq!((b[at], le(&b, at + 1)), (0x08, v), "KobCondBid {name} at redeem {at}");
    }
    // the existing windows do not move
    assert_eq!((b[223], le(&b, 224)), (0x08, cp.stop), "stopPrice");
    assert_eq!((b[286], le(&b, 287)), (0x08, 7 * UNIT), "amountLeft");
    assert_eq!((b[295], le(&b, 296)), (0x08, 1), "armed");
    let ip = IfdAP { exit_mode: 1, exit_thr: 888, exit_tip: 999, ..ifda_p(&f) };
    let ia = ifda(n, &ip);
    let ib = bytecode(&ia);
    assert_eq!(state_layout(&ia).len, 621, "KobIfdAsk state");
    for (at, v, name) in [(595, 1, "exitMode"), (604, 888, "exitRecvThreshold"), (613, 999, "exitTopupTip")] {
        assert_eq!((ib[at], le(&ib, at + 1)), (0x08, v), "KobIfdAsk {name} at redeem {at}");
    }
    assert_eq!((ib[244], ib[253], ib[262]), (0x08, 0x08, 0x08), "KobIfdAsk mutable windows unchanged");
    for (name, bc, before) in [("KobCondBid", b, CONDB_SIZE_BEFORE), ("KobIfdAsk", ib, IFDA_SIZE_BEFORE)] {
        let so = kaspa_txscript::get_sig_op_count_upper_bound::<PopulatedTransaction, SigHashReusedValuesUnsync>(
            &push(&bc),
            &pay_to_script_hash_script(&bc),
        );
        println!("DM-SIZE {name}: {} B (before {before} B, +{} B), static sig-op bound {so}", bc.len(), bc.len() - before);
        assert!(bc.len() <= before + DM_GROWTH_CEILING, "{name}: growth above the spec's ceiling");
        assert!(so <= 15, "{name}: sig-op cap");
    }
}
