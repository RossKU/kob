//! Tests `kob` end to end against a mock wRPC node, with no network.
//!
//! The fixtures are real orders built with kob-protocol, a kob-backup, an export file and indexer
//! views on disk. The tests run `kob recover` (search, report, `--cancel --dry-run`, submit) and
//! `kob sweep|cancel` on saved views (`--view`). Every signed transaction is re-validated in the
//! rusty-kaspa engine from the file that the command wrote.
//!
//! Amounts are base units and prices are sompi per whole token. The fixtures use `SCALE = 1000`
//! base units per whole token, which is a token of three decimals.

use std::path::{Path, PathBuf};

use kaspa_consensus_core::tx::ScriptPublicKey;
use kob_protocol::artifacts::{template, token_template, TemplateId};
use kob_protocol::json::to_hex;
use kob_protocol::script::p2pk_spk;
use kob_protocol::state::{AnyState, AskState, BidState, CondPairState, IfdPairState, PairState, TokenState, SIDE_ASK, SIDE_BID};
use kob_protocol::tx::{pubkey_of, spk_to_string, FeeMode, FeeOptions, SignedTx};
use kob_protocol::verify::validate_signed;
use kob_protocol::Family;
use serde_json::{json, Value};

use crate::common::{address_of, decode_state, encode_state, order_template, spk_bytes};
use crate::recover::{VIA_FALLBACK, VIA_HINT, VIA_KNOWN};
use crate::wrpc::{mock, NodeUtxo};
use crate::{inputs, order, recover};

const NET: &str = "testnet-10";
const KAS: u64 = 100_000_000;
const CARRIER: u64 = 10 * KAS;
/// Base units per whole token of the fixtures' tokens (three decimals).
const SCALE: i64 = 1_000;
const TOKEN: [u8; 32] = [0x70; 32];
const TOKEN_B: [u8; 32] = [0x71; 32];
const TOKEN_F: [u8; 32] = [0x72; 32];
const EXT: [u8; 32] = [0xee; 32];
const P: TemplateId = TemplateId::Kcc20Ref8x8;
const PF: TemplateId = TemplateId::KronToken2433;

const A1: [u8; 32] = [0xa1; 32];
const A2: [u8; 32] = [0xa2; 32];
const A3: [u8; 32] = [0xa3; 32];
const A5: [u8; 32] = [0xa5; 32];
const A6: [u8; 32] = [0xa6; 32];
const A7: [u8; 32] = [0xa7; 32];
const A9: [u8; 32] = [0xa9; 32];

fn sk(n: u8) -> [u8; 32] {
    [n; 32]
}
fn pk(n: u8) -> [u8; 32] {
    pubkey_of(&sk(n)).unwrap()
}
fn v(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

fn tok_fields(p: TemplateId) -> ([u8; 32], i64, i64) {
    let t = token_template(p);
    (t.hash, t.prefix.len() as i64, t.suffix.len() as i64)
}

fn rtip() -> i64 {
    kob_protocol::defaults::tips(P).map(|t| t.refund_tip as i64).unwrap_or(10_000_000)
}

/// A plain ask of `amount` base units at 0.25 KAS per whole token, with a minimum fill of 1 token.
fn ask(maker: u8, amount: i64) -> AskState {
    let (h, p, s) = tok_fields(P);
    AskState {
        maker: pk(maker),
        token_cov_id: TOKEN,
        token_tpl_hash: h,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        scale: SCALE,
        min_fill: SCALE,
        price: 250_000_000,
        tip: 100_000,
        tif: 0,
        active_from: 0,
        expiry_daa: 400_000_000,
        refund_tip: rtip(),
        interval: 0,
        max_fill: 0,
        slope: 0,
        price_end: 0,
        decay_step: 1_000,
        amount_left: amount,
        extension_commitment: EXT,
    }
}

fn bid(maker: u8) -> BidState {
    let (h, p, s) = tok_fields(P);
    BidState {
        maker: pk(maker),
        token_cov_id: TOKEN,
        token_tpl_hash: h,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        extension_commitment: EXT,
        scale: SCALE,
        min_fill: SCALE,
        price: 245_000_000,
        tip: 100_000,
        tif: 0,
        active_from: 0,
        expiry_daa: 400_000_000,
        refund_tip: rtip(),
        reserve: 0,
        delivery_carrier: CARRIER as i64,
        interval: 0,
        max_fill: 0,
        slope: 0,
        price_end: 0,
        decay_step: 1_000,
        mode: 0,
        recv_threshold: 0,
        topup_tip: 0,
        bought: 0,
    }
}

/// A pair order of 10 whole TOKEN (A) for TOKEN_B (B) at 1000 base units of B per whole A.
///
/// It is an ASK with a custody of 10 000 of A, or a BID with the B escrow of four fills as custody.
fn pair_order(maker: u8, ask: bool) -> PairState {
    let (h, p, s) = tok_fields(P);
    let (sc, tc) = if ask { (TOKEN, TOKEN_B) } else { (TOKEN_B, TOKEN) };
    let mut x = PairState {
        maker: pk(maker),
        side: if ask { SIDE_ASK } else { SIDE_BID },
        s_cov_id: sc,
        s_tpl_hash: h,
        s_pre: p,
        s_suf: s,
        s_family: Family::Kcc20.code() as i64,
        s_scale: SCALE,
        t_cov_id: tc,
        t_tpl_hash: h,
        t_pre: p,
        t_suf: s,
        t_family: Family::Kcc20.code() as i64,
        t_ext: EXT,
        t_scale: SCALE,
        min_fill: SCALE,
        price: SCALE,
        tip: 0,
        tif: 0,
        active_from: 0,
        expiry_daa: 400_000_000,
        refund_tip: rtip(),
        delivery_carrier: 2 * KAS as i64,
        interval: 0,
        max_fill: 0,
        slope: 0,
        price_end: 0,
        decay_step: 0,
        amount_left: 10 * SCALE,
        custody: 10 * SCALE,
        s_ext: EXT,
        mode: 0,
        recv_threshold: 0,
        topup_tip: 0,
        bought: 0,
    };
    if !ask {
        x.custody = x.bid_escrow(x.amount_left, 4).unwrap();
    }
    x
}

/// A sell-first pair entry of 10 whole TOKEN (A) at 1000 B per whole A, with a prefund of 200 B per
/// whole A.
///
/// It holds two custodies, its A and its B prefund. Its exit buys A back at limit 800, stop 1100.
fn ifd_sell_first(maker: u8) -> IfdPairState {
    let (h, p, s) = tok_fields(P);
    let b = pair_order(maker, false);
    let exit = CondPairState {
        maker: b.maker,
        side: SIDE_BID,
        s_cov_id: b.s_cov_id,
        s_tpl_hash: b.s_tpl_hash,
        s_pre: b.s_pre,
        s_suf: b.s_suf,
        s_family: b.s_family,
        s_scale: b.s_scale,
        t_cov_id: b.t_cov_id,
        t_tpl_hash: b.t_tpl_hash,
        t_pre: b.t_pre,
        t_suf: b.t_suf,
        t_family: b.t_family,
        t_ext: EXT,
        t_scale: b.t_scale,
        min_fill: SCALE,
        tip: 0,
        active_from: 0,
        expiry_daa: 499_999_999_999,
        refund_tip: rtip(),
        delivery_carrier: 2 * KAS as i64,
        tp_price: 800,
        slip_bps: 300,
        trail_step: 0,
        trail_gap: 0,
        trail_wait: 0,
        min_touch: SCALE,
        min_rest_daa: 50,
        band_daa: 300,
        keeper_tip: 5_000_000,
        stop_price: 1_100,
        armed: 0,
        amount_left: 0,
        custody: 0,
        parent: [0; 32],
        rpt_price: 0,
        rpt_pre: 0,
        rpt_until: 0,
        s_ext: EXT,
        mode: 0,
        recv_threshold: 0,
        topup_tip: 0,
        bought: 0,
    };
    let mut e = IfdPairState {
        maker: pk(maker),
        side: SIDE_ASK,
        a_cov_id: TOKEN,
        a_tpl_hash: h,
        a_pre: p,
        a_suf: s,
        a_family: Family::Kcc20.code() as i64,
        a_scale: SCALE,
        a_ext: EXT,
        b_cov_id: TOKEN_B,
        b_tpl_hash: h,
        b_pre: p,
        b_suf: s,
        b_family: Family::Kcc20.code() as i64,
        b_scale: SCALE,
        b_ext: EXT,
        price: SCALE,
        prefund: 200,
        tip: 0,
        active_from: 0,
        expiry_daa: 400_000_000,
        refund_tip: rtip(),
        delivery_carrier: 2 * KAS as i64,
        exit_carrier: 6 * KAS as i64,
        min_fill: SCALE,
        entry_stop: 0,
        band_daa: 300,
        min_touch: SCALE,
        min_rest_daa: 50,
        keeper_tip: 5_000_000,
        armed: 0,
        amount_left: 10 * SCALE,
        custody: 0,
        rpt_amount: 0,
        exit_state: IfdPairState::commit_exit(&exit),
        exit_mode: 0,
        exit_recv_threshold: 0,
        exit_topup_tip: 0,
    };
    e.custody = e.b_custody_needed().unwrap();
    e
}

fn node_utxo(spk: &ScriptPublicKey, tag: u8, index: u32, amount: u64, cov: Option<[u8; 32]>) -> NodeUtxo {
    NodeUtxo {
        address: Some(address_of(spk, NET).unwrap()),
        txid: [tag; 32],
        index,
        amount,
        spk: spk_bytes(spk),
        daa: 1_000,
        coinbase: false,
        covenant_id: cov,
    }
}

/// A covenant-owned token state of `p` (KCC-20 with EXT, KRON without).
fn owned(p: TemplateId, amount: i64, owner: [u8; 32]) -> TokenState {
    let ext = if p.family() == Family::Kron { [0; 32] } else { EXT };
    TokenState::custody(p.family(), amount, owner, ext)
}

fn token_node_utxo(p: TemplateId, token: [u8; 32], tag: u8, amount: i64, owner: [u8; 32]) -> NodeUtxo {
    node_utxo(&owned(p, amount, owner).spk_with(token_template(p)), tag, 0, CARRIER, Some(token))
}

/// The orders of the fixture and their node outputs.
struct Fixture {
    a1: AnyState,
    a2: AnyState,
    a3_placed: AnyState,
    a3_now: AnyState,
    a5: AnyState,
    a6: AnyState,
    a7_placed: AnyState,
    a7_now: AnyState,
    /// A plain ask partly filled to 6500 base units, which is not on the `amountLeft - k x minFill`
    /// grid of its placed state.
    a9_placed: AnyState,
    a9_now: AnyState,
    bid_value: u64,
    utxos: Vec<NodeUtxo>,
}

fn fixture() -> Fixture {
    let a1 = AnyState::KobAsk(ask(1, 10 * SCALE));
    let b = bid(1);
    let bid_value = b.escrow(10 * SCALE, 3).unwrap() as u64;
    let a2 = AnyState::KobBid(b);
    let a3_placed = AnyState::KobAsk(ask(1, 10 * SCALE));
    let a3_now = AnyState::KobAsk(ask(1, 7 * SCALE));
    let a5 = AnyState::KobAsk(AskState { price: 260_000_000, ..ask(1, 10 * SCALE) });
    let a6 = AnyState::KobAsk(ask(2, 10 * SCALE));
    let a7_placed = AnyState::KobAsk(AskState { price: 270_000_000, ..ask(1, 10 * SCALE) });
    let a7_now = AnyState::KobAsk(AskState { price: 270_000_000, ..ask(1, 6 * SCALE) });
    let a9_placed = AnyState::KobAsk(AskState { price: 280_000_000, ..ask(1, 10 * SCALE) });
    let a9_now = AnyState::KobAsk(AskState { price: 280_000_000, ..ask(1, 6_500) });
    let mut utxos = vec![
        node_utxo(&a1.spk(), 0x11, 0, CARRIER, Some(A1)),
        token_node_utxo(P, TOKEN, 0x12, 10 * SCALE, A1),
        node_utxo(&a2.spk(), 0x21, 0, bid_value, Some(A2)),
        // A partially filled ask whose carrier is too small to pay its cancel. Funding comes from
        // the node.
        node_utxo(&a3_now.spk(), 0x31, 0, 5_000, Some(A3)),
        token_node_utxo(P, TOKEN, 0x32, 7 * SCALE, A3),
        node_utxo(&a6.spk(), 0x61, 0, CARRIER, Some(A6)),
        token_node_utxo(P, TOKEN, 0x62, 10 * SCALE, A6),
        node_utxo(&a7_now.spk(), 0x71, 0, CARRIER, Some(A7)),
        token_node_utxo(P, TOKEN, 0x72, 6 * SCALE, A7),
        // The ask partly filled to 6500 base units.
        node_utxo(&a9_now.spk(), 0xc1, 0, CARRIER, Some(A9)),
        token_node_utxo(P, TOKEN, 0xc2, 6_500, A9),
        // The maker's plain KAS: a dust-sized one (tried first, too small) and a sufficient one.
        node_utxo(&p2pk_spk(&pk(1)), 0x92, 0, 1_000, None),
        node_utxo(&p2pk_spk(&pk(1)), 0x91, 0, 50 * KAS, None),
        // Strays of A1: two of its own token, one foreign (KRON).
        token_node_utxo(P, TOKEN, 0x13, 3, A1),
        token_node_utxo(P, TOKEN, 0x14, 4, A1),
        token_node_utxo(PF, TOKEN_F, 0x15, 9, A1),
        // A stray of A2 (bid).
        token_node_utxo(P, TOKEN, 0x23, 5, A2),
    ];
    // An unrelated output at the same address as A5 but without A5's covenant id: never counts.
    utxos.push(node_utxo(&a5.spk(), 0x51, 0, CARRIER, Some([0x55; 32])));
    Fixture { a1, a2, a3_placed, a3_now, a5, a6, a7_placed, a7_now, a9_placed, a9_now, bid_value, utxos }
}

fn hex_state(s: &AnyState) -> String {
    to_hex(&s.encode())
}

fn record(cov: [u8; 32], kind: &str, tpl_hash: [u8; 32], state: &str, maker: [u8; 32]) -> Value {
    json!({
        "version": 1, "network": NET, "maker": to_hex(&maker), "txid": null, "output": null, "covenantId": to_hex(&cov),
        "kind": kind, "templateHash": to_hex(&tpl_hash), "state": state, "amount": "10000", "custody": null, "value": "0",
        "placedAtUnix": "0", "placedAtDaa": "0",
    })
}

fn write(dir: &Path, name: &str, v: &Value) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, serde_json::to_string_pretty(v).unwrap()).unwrap();
    p
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kob-cli-e2e-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// The backup and the export.
///
/// The backup holds A1 with its custody state, A3 as placed, A5, and A7 with a later `last`. The
/// export holds A2, A6, A1 again, A9 as placed, a template this build does not pin and two
/// malformed entries.
fn files(f: &Fixture, dir: &Path) -> (PathBuf, PathBuf) {
    let ask_hash = template(TemplateId::KobAsk).hash;
    let mut r1 = record(A1, "KobAsk", ask_hash, &hex_state(&f.a1), pk(1));
    r1["custody"] = json!({"output": 1, "value": CARRIER.to_string(), "tokenState": owned(P, 10 * SCALE, A1)});
    let mut r3 = record(A3, "KobAsk", ask_hash, &hex_state(&f.a3_placed), pk(1));
    r3["ext"] = json!(to_hex(&EXT));
    let r5 = record(A5, "KobAsk", ask_hash, &hex_state(&f.a5), pk(1));
    let mut r7 = record(A7, "KobAsk", ask_hash, &hex_state(&f.a7_placed), pk(1));
    r7["ext"] = json!(to_hex(&EXT));
    r7["last"] = json!({"state": hex_state(&f.a7_now), "txid": to_hex(&[0x71; 32]), "index": 0, "daa": "1000"});
    let backup = json!({"format": "kob-backup", "version": 1, "network": NET, "exportedAt": "2026-10-02T00:00:00Z",
                        "records": [r1, r3, r5, r7, {"version": 1, "network": NET, "covenantId": "zz"}], "txs": {}});
    let entry = |cov: [u8; 32], tpl: [u8; 32], s: &str| json!({"template_hash": to_hex(&tpl), "state": s, "covenant_id": to_hex(&cov), "extension_commitment": to_hex(&EXT)});
    let export = json!({"version": 2, "network": NET, "orders": [
        entry(A2, template(TemplateId::KobBid).hash, &hex_state(&f.a2)),
        entry(A6, ask_hash, &hex_state(&f.a6)),
        entry(A1, ask_hash, &hex_state(&f.a1)),
        entry(A9, ask_hash, &hex_state(&f.a9_placed)),
        entry([0xb0; 32], [0x99; 32], "00"),
        {"template_hash": to_hex(&ask_hash), "state": "zz", "covenant_id": to_hex(&[0xb1; 32])},
        {"template_hash": to_hex(&ask_hash), "state": hex_state(&f.a1)},
    ]});
    (write(dir, "backup.json", &backup), write(dir, "export.json", &export))
}

fn by_cov(report: &Value, cov: [u8; 32]) -> Value {
    report["orders"].as_array().unwrap().iter().find(|o| o["covenant_id"] == to_hex(&cov)).cloned().unwrap_or(Value::Null)
}

/// The signed transaction a command wrote, re-validated in the engine.
fn signed_from(path: &str) -> SignedTx {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(doc["submit_request"]["method"], "submitTransaction");
    let s: SignedTx = serde_json::from_value(doc["signed"].clone()).unwrap();
    validate_signed(&s).unwrap_or_else(|e| panic!("{path}: {e}"));
    s
}

#[test]
fn recover_finds_cancels_and_submits() {
    let f = fixture();
    let (url, node) = mock::start(f.utxos.clone());
    let dir = tmp("recover");
    let (backup, export) = files(&f, &dir);
    let base =
        format!("--from {} --from {} --node {url} --network {NET} --maker {}", backup.display(), export.display(), to_hex(&pk(1)));

    // The search.
    let a = recover::parse_args(&v(&base)).unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(ok);
    let st = |cov| by_cov(&report, cov)["status"].as_str().unwrap_or("absent").to_string();
    assert_eq!(st(A1), "live");
    assert_eq!(by_cov(&report, A1)["custody"]["status"], "verified", "the custody state of the record gives the extension");
    assert_eq!(by_cov(&report, A1)["amount_left"], "10000");
    assert_eq!((by_cov(&report, A1)["scale"].as_str(), by_cov(&report, A1)["min_fill"].as_str()), (Some("1000"), Some("1000")));
    assert_eq!(by_cov(&report, A1)["found_by"], VIA_KNOWN);
    assert_eq!(st(A2), "live");
    assert_eq!(by_cov(&report, A2)["custody"]["status"], "none");
    assert_eq!(
        by_cov(&report, A2)["amount_left"],
        bid(1).buying_power(f.bid_value as i64).to_string(),
        "a bid's amount left is its remaining buying power"
    );
    assert_eq!(st(A3), "live");
    assert_eq!(by_cov(&report, A3)["amount_left"], "7000", "found by the amountLeft - k x minFill search");
    assert_eq!(by_cov(&report, A3)["found_by"], VIA_FALLBACK);
    assert_eq!(by_cov(&report, A3)["state"], hex_state(&f.a3_now));
    assert_eq!(by_cov(&report, A3)["custody"]["amount"], (7 * SCALE).to_string());
    assert_eq!(st(A5), "not_found", "an output at the script without the covenant id does not count");
    assert!(by_cov(&report, A5)["note"].as_str().unwrap().starts_with("spent"));
    assert_eq!(st(A6), "other_maker");
    assert_eq!(st(A7), "live");
    assert_eq!(by_cov(&report, A7)["amount_left"], "6000", "the last proven state is a candidate");
    assert_eq!(by_cov(&report, A7)["found_by"], VIA_KNOWN);
    // 6500 is not on the `amountLeft - k x minFill` grid of the placed state. It is not found
    // without a hint, and the report says so.
    assert_eq!(st(A9), "not_found");
    let note = by_cov(&report, A9)["note"].as_str().unwrap().to_string();
    assert!(note.contains("--amount-left") && note.contains("not exhaustive"), "{note}");
    // A template this build does not pin is unknown: unsupported, never searched.
    assert_eq!(st([0xb0; 32]), "unsupported");
    assert_eq!(by_cov(&report, [0xb0; 32])["note"], "template is neither pinned by this build nor in its cancel-only table");
    assert_eq!(by_cov(&report, [0xb0; 32])["candidates"], 0);
    assert_eq!(report["summary"]["live"], 4);
    assert_eq!(report["summary"]["not_found"], 2);
    assert_eq!(report["rejected"].as_array().unwrap().len(), 3, "{}", report["rejected"]);
    assert_eq!(report["orders"].as_array().unwrap().len(), 8, "A1 is in both files: one order");
    assert!(by_cov(&report, A1)["source"].as_str().unwrap().contains("export.json"));
    assert!(node.lock().unwrap().submitted.is_empty());

    // --cancel --dry-run: engine-validated signed cancels written, nothing submitted.
    let out = dir.join("signed");
    let a = recover::parse_args(&v(&format!(
        "{base} --cancel --dry-run --key-file {} --out-dir {} --out {}",
        keyf(1),
        out.display(),
        dir.join("report.json").display()
    )))
    .unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(ok, "{report}");
    for cov in [A1, A2, A3, A7] {
        let c = &by_cov(&report, cov)["cancel"];
        assert_eq!(c["status"], "signed", "{}: {c}", to_hex(&cov));
        let s = signed_from(c["file"].as_str().unwrap());
        assert_eq!(s.tx.inputs[0].transaction_id, by_cov(&report, cov)["outpoint"].as_str().unwrap()[..64].parse_hex());
    }
    assert!(by_cov(&report, A5).get("cancel").is_none());
    assert!(by_cov(&report, A6).get("cancel").is_none());
    assert_eq!(by_cov(&report, A1)["cancel"]["funding"], "order");
    assert_eq!(by_cov(&report, A3)["cancel"]["funding"], format!("{}:0", to_hex(&[0x91; 32])), "the smallest SUFFICIENT UTXO");
    assert!(node.lock().unwrap().submitted.is_empty(), "a dry run submits nothing");

    // Submit without `--yes`: with no terminal to ask, every cancel is refused and nothing is
    // signed or sent.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        let a = recover::parse_args(&v(&format!("{base} --cancel --key-file {}", keyf(1)))).unwrap();
        let (report, ok) = recover::execute(&a).unwrap();
        assert!(!ok, "a refusal is an exit code 1: {report}");
        assert_eq!(by_cov(&report, A1)["cancel"]["status"], "refused");
        assert!(by_cov(&report, A1)["cancel"]["reason"].as_str().unwrap().contains("pass --yes"), "{report}");
        assert!(node.lock().unwrap().submitted.is_empty(), "nothing submitted");
    }
    // With --yes: one transaction per live order of the key.
    let a = recover::parse_args(&v(&format!("{base} --cancel --yes --key-file {}", keyf(1)))).unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(ok, "{report}");
    assert_eq!(by_cov(&report, A7)["cancel"]["status"], "submitted");
    assert!(by_cov(&report, [0xb0; 32]).get("cancel").is_none());
    assert_eq!(node.lock().unwrap().submitted.len(), 4);

    // Without `--maker`, the order of another maker is found live. Its cancel is skipped and never
    // attempted with this key.
    let a = recover::parse_args(&v(&format!(
        "--from {} --node {url} --network {NET} --cancel --dry-run --key-file {}",
        export.display(),
        keyf(1)
    )))
    .unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(ok);
    assert_eq!(by_cov(&report, A6)["status"], "live");
    assert_eq!(by_cov(&report, A6)["cancel"]["status"], "skipped");
    // The exit code path end to end, with the report file.
    let code = recover::run(&v(&format!("{base} --out {}", dir.join("r2.json").display())));
    assert_eq!(code, 0);
    let r2: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("r2.json")).unwrap()).unwrap();
    assert_eq!(r2["summary"]["live"], 4);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn amount_left_hint_finds_a_partial_fill_the_fallback_misses() {
    let f = fixture();
    let (url, _node) = mock::start(f.utxos.clone());
    let dir = tmp("hint");
    let (_, export) = files(&f, &dir);
    let run = |extra: &str| {
        let a = recover::parse_args(&v(&format!(
            "--from {} --node {url} --network {NET} --maker {} {extra}",
            export.display(),
            to_hex(&pk(1))
        )))
        .unwrap();
        recover::execute(&a).unwrap().0
    };
    // No hint: the fallback grid (10000, 9000, ..., 1000) does not reach 6500.
    assert_eq!(by_cov(&run(""), A9)["status"], "not_found");
    // Base units or whole tokens, for this order or for every order. The scale of the order gives
    // the decimals.
    for hint in
        [format!("{}=6500", to_hex(&A9)), "6500".to_string(), format!("{}=6.5", to_hex(&A9)), "6.5".to_string(), "6.500".to_string()]
    {
        let report = run(&format!("--amount-left {hint}"));
        let o = by_cov(&report, A9);
        assert_eq!(o["status"], "live", "{hint}: {o}");
        assert_eq!(o["found_by"], VIA_HINT, "{hint}");
        assert_eq!(o["amount_left"], "6500");
        assert_eq!(o["state"], hex_state(&f.a9_now));
        assert_eq!(o["custody"]["status"], "verified");
        assert_eq!(o["custody"]["amount"], "6500");
        // The orders found without a hint stay as they were.
        assert_eq!(by_cov(&report, A1)["found_by"], VIA_KNOWN);
    }
    // A hint for another order does not apply to this one.
    assert_eq!(by_cov(&run(&format!("--amount-left {}=6500", to_hex(&A1))), A9)["status"], "not_found");
    // More decimals than the token has (3): ignored, and said so.
    let report = run("--amount-left 6.5001");
    assert_eq!(by_cov(&report, A9)["status"], "not_found");
    assert!(by_cov(&report, A9)["note"].as_str().unwrap().contains("--amount-left ignored"), "{report}");
    // The hinted order is cancellable like any other.
    let out = dir.join("signed");
    let report = run(&format!("--amount-left 6.5 --cancel --dry-run --key-file {} --out-dir {}", keyf(1), out.display()));
    let c = &by_cov(&report, A9)["cancel"];
    assert_eq!(c["status"], "signed", "{c}");
    let s = signed_from(c["file"].as_str().unwrap());
    assert_eq!(s.tx.inputs.len(), 2, "order + custody of 6500");
    // Arguments. `--yes` belongs to `--cancel` and excludes `--dry-run`.
    let e = recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --yes")).unwrap_err();
    assert!(e.contains("belong to --cancel"), "{e}");
    let e = recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --cancel --key-file k.txt --yes --dry-run"))
        .unwrap_err();
    assert!(e.contains("exclude each other"), "{e}");
    assert!(recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --cancel --key-file k.txt -y")).unwrap().yes);
    assert!(recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --amount-left abc")).is_err());
    assert!(recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --amount-left 1.2.3")).is_err());
    assert!(recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --amount-left zz=5")).is_err());
    assert!(recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --amount-left")).is_err());
    let a = recover::parse_args(&v(&format!(
        "--from a.json --node ws://x:1 --network testnet-10 --amount-left {}=1.5 --amount-left 7",
        to_hex(&A9)
    )))
    .unwrap();
    assert_eq!(a.amount_left, vec![(Some(A9), "1.5".to_string()), (None, "7".to_string())]);
    let _ = std::fs::remove_dir_all(dir);
}

trait ParseHex {
    fn parse_hex(&self) -> [u8; 32];
}
impl ParseHex for str {
    fn parse_hex(&self) -> [u8; 32] {
        kob_protocol::json::hex32(self).unwrap()
    }
}

fn tview(p: TemplateId, token: [u8; 32], tag: u8, amount: i64, owner: [u8; 32], foreign: bool, proven: bool) -> Value {
    let mut t = json!({
        "txid": to_hex(&[tag; 32]), "index": 0, "token": to_hex(&token), "owner": to_hex(&owner), "amount": amount.to_string(),
        "value": CARRIER.to_string(), "role": "stray", "created_daa": 1000, "spent": false, "settled": true,
    });
    if proven {
        t["state"] = serde_json::to_value(owned(p, amount, owner)).unwrap();
        t["program"] = json!(p.name());
    }
    if foreign {
        t["foreign"] = json!(true);
    }
    t
}

fn any_json(s: &AnyState) -> Value {
    serde_json::to_value(s).unwrap()
}

/// An indexer order view; `state` is the state JSON (`{"kind": .., "state": {..}}`).
fn view(
    cov: [u8; 32],
    tpl_hash: [u8; 32],
    state: Value,
    cur: (u8, u32),
    value: u64,
    custody: Option<Value>,
    strays: Vec<Value>,
) -> Value {
    let mut v = json!({
        "covenant_id": to_hex(&cov), "template_hash": to_hex(&tpl_hash), "status": "open", "state_known": true,
        "state": state,
        "current": {"txid": to_hex(&[cur.0; 32]), "index": cur.1, "value": value.to_string()},
        "current_daa": 1000, "extension_commitment": to_hex(&EXT), "strays": strays,
    });
    if let Some(c) = custody {
        v["custody"] = json!({"utxo": c, "ok": true});
    }
    v
}

fn a1_view(f: &Fixture, cur: (u8, u32)) -> Value {
    let mut custody = tview(P, TOKEN, 0x12, 10 * SCALE, A1, false, true);
    custody["role"] = json!("custody");
    view(
        A1,
        template(TemplateId::KobAsk).hash,
        any_json(&f.a1),
        cur,
        CARRIER,
        Some(custody),
        vec![
            tview(P, TOKEN, 0x13, 3, A1, false, true),
            tview(P, TOKEN, 0x14, 4, A1, false, true),
            tview(PF, TOKEN_F, 0x15, 9, A1, true, true),
            tview(P, TOKEN, 0x16, 1, A1, false, false),
            tview(PF, [0x73; 32], 0x17, 1, A1, true, false),
        ],
    )
}

/// The path of a file that holds the key of `sk(n)` (a key never goes on the command line).
fn keyf(n: u8) -> String {
    let dir = std::env::temp_dir().join(format!("kob-cli-e2e-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("k{n}"));
    // Written aside and renamed in one step: tests run in parallel and read the file while another writes it.
    let tmp = dir.join(format!("k{n}.{:?}.tmp", std::thread::current().id()));
    std::fs::write(&tmp, format!("{}\n", to_hex(&sk(n)))).unwrap();
    std::fs::rename(&tmp, &p).unwrap();
    p.display().to_string()
}

/// The options of `prepare` at the relay floor.
fn opts(op: order::Op, url: &str) -> order::Opts {
    order::Opts {
        op,
        node: url.to_string(),
        network: NET.to_string(),
        fee: FeeOptions { fee_rate: None, fee_mode: FeeMode::Relay },
        abandon_strays: false,
    }
}

/// The sweep or cancel of the view `doc` for `maker`, built and not signed; `Err` is a skip or a refusal.
fn prep(o: &order::Opts, doc: &Value, maker: u8) -> Result<order::Prepared, order::Outcome> {
    let parsed = inputs::parse(doc, "v", NET).unwrap();
    order::prepare(&parsed.views[0], o, pk(maker)).unwrap()
}

/// The reason of a skipped or refused order, with its status.
fn why(r: Result<order::Prepared, order::Outcome>) -> (&'static str, String) {
    let o = r.err().expect("skipped or refused");
    (o.status, o.json["reason"].as_str().unwrap_or("").to_string())
}

/// `kob sweep` or `kob cancel` on a view file, as a user runs it, and the exit code.
fn run_op(op: order::Op, url: &str, file: &Path, extra: &str) -> i32 {
    let args = v(&format!("--view {} --key-file {} --node {url} --network {NET} {extra}", file.display(), keyf(1)));
    match op {
        order::Op::Sweep => crate::trade::actions::run_sweep(&args),
        order::Op::Cancel => crate::trade::actions::run_cancel(&args),
    }
}

#[test]
fn recover_takes_the_priority_fee_flag_and_a_sweep_builds_it() {
    // Parsing: off by default, a switch without a value. `kob recover` takes it with --cancel only.
    let r = |extra: &str| recover::parse_args(&v(&format!("--from a.json --node ws://x:1 --network {NET} {extra}")));
    assert!(!r("--cancel --key-file k.txt").unwrap().priority_fee);
    assert!(r("--cancel --key-file k.txt --priority-fee --fee-rate 150").unwrap().priority_fee);
    assert!(r("--priority-fee").unwrap_err().contains("belong to --cancel"));
    assert!(recover::USAGE.contains("--priority-fee") && recover::USAGE.contains("--allow-high-fee"));
    assert!(crate::trade::actions::SWEEP_USAGE.contains("--view") && crate::trade::actions::CANCEL_USAGE.contains("--view"));

    // The fee actually built: a bid's sweep pays its fee from a plain UTXO of the maker.
    let f = fixture();
    let (url, _node) = mock::start(f.utxos.clone());
    let bid_view = view(
        A2,
        template(TemplateId::KobBid).hash,
        any_json(&f.a2),
        (0x21, 0),
        f.bid_value,
        None,
        vec![tview(P, TOKEN, 0x23, 5, A2, false, true)],
    );
    let sweep = |mode: FeeMode| {
        let mut o = opts(order::Op::Sweep, &url);
        o.fee.fee_mode = mode;
        prep(&o, &bid_view, 1).ok().expect("built").built.fee
    };
    let (relay, prio) = (sweep(FeeMode::Relay), sweep(FeeMode::Priority));
    assert_eq!(relay.fee_mode, FeeMode::Relay);
    assert_eq!(prio.fee_mode, FeeMode::Priority);
    // The priority fee is the relay floor or above it, charged on the storage-inclusive mass at the
    // default rate.
    assert_eq!(prio.min_fee, kob_protocol::tx::priority_fee(&prio.mass, relay.fee_rate));
    assert!(prio.min_fee >= relay.min_fee && prio.fee >= relay.fee, "{prio:?} {relay:?}");
}

/// The fee ceiling of a sweep: a fee above 4 times the estimate is refused (exit 1, nothing signed or sent), and
/// `--allow-high-fee` pays it.
#[test]
fn a_fee_above_the_ceiling_is_refused_and_allowed_with_the_flag() {
    let f = fixture();
    let (url, node) = mock::start(f.utxos.clone());
    let dir = tmp("ceiling");
    let bid_view = view(
        A2,
        template(TemplateId::KobBid).hash,
        any_json(&f.a2),
        (0x21, 0),
        f.bid_value,
        None,
        vec![tview(P, TOKEN, 0x23, 5, A2, false, true)],
    );
    let file = write(&dir, "a2.json", &bid_view);
    let out = dir.join("out");
    let out_arg = format!("--out-dir {}", out.display());
    // The relay floor passes, and so does a rate of 3 times the floor.
    assert_eq!(run_op(order::Op::Sweep, &url, &file, &format!("--dry-run {out_arg}")), 0);
    assert_eq!(run_op(order::Op::Sweep, &url, &file, &format!("--dry-run --fee-rate 300 {out_arg}")), 0);
    // 40 times the floor is above the ceiling, even with --yes: refused, nothing written, nothing sent.
    assert_eq!(run_op(order::Op::Sweep, &url, &file, &format!("--yes --fee-rate 4000 {out_arg}")), 1);
    assert_eq!(run_op(order::Op::Sweep, &url, &file, "--dry-run --fee-rate 4000"), 1, "a dry run shows the refusal too");
    assert!(node.lock().unwrap().submitted.is_empty() && !out.exists());
    // With the flag it is paid.
    assert_eq!(
        run_op(order::Op::Sweep, &url, &file, &format!("--yes --fee-rate 4000 --allow-high-fee --max-fee 100KAS {out_arg}")),
        0
    );
    assert_eq!(node.lock().unwrap().submitted.len(), 1);
    let s = signed_from(out.join(format!("{}.sweep.json", to_hex(&A2))).to_str().unwrap());
    assert_eq!(s.fee.fee_rate, 4000);
    // The node's own estimate moves the ceiling: at 300 sompi per gram a rate of 1000 is within 4 times, 6000 is not.
    node.lock().unwrap().fee_estimate = Some(json!({"estimate": {
        "priorityBucket": {"feerate": 300.0, "estimatedSeconds": 0.5},
        "normalBuckets": [{"feerate": 250.0, "estimatedSeconds": 20.0}],
        "lowBuckets": [{"feerate": 100.0, "estimatedSeconds": 3000.0}]
    }}));
    assert_eq!(run_op(order::Op::Sweep, &url, &file, "--dry-run --fee-rate 1000"), 0);
    assert_eq!(run_op(order::Op::Sweep, &url, &file, "--dry-run --fee-rate 6000"), 1);
    // `kob recover --cancel` and `kob cancel` obey it as well.
    assert_eq!(run_op(order::Op::Cancel, &url, &file, "--dry-run --fee-rate 6000"), 1);
    let (backup, _) = files(&f, &dir);
    let recover = |extra: &str| {
        let a = recover::parse_args(&v(&format!(
            "--from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {} --fee-rate 6000 {extra}",
            backup.display(),
            to_hex(&pk(1)),
            keyf(1)
        )))
        .unwrap();
        recover::execute(&a).unwrap().0
    };
    let report = recover("");
    let c = &by_cov(&report, A1)["cancel"];
    assert_eq!((c["status"].as_str(), c["code"].as_str()), (Some("refused"), Some("FEE_ABOVE_CEILING")), "{c}");
    assert!(c["reason"].as_str().unwrap().contains("--allow-high-fee"), "{c}");
    assert_eq!(by_cov(&recover("--allow-high-fee"), A1)["cancel"]["status"], "signed");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn sweep_and_cancel_from_views() {
    let f = fixture();
    let (url, node) = mock::start(f.utxos.clone());
    let dir = tmp("order");
    let out = dir.join("out");
    let o_sweep = opts(order::Op::Sweep, &url);
    let o_cancel = opts(order::Op::Cancel, &url);

    // An ask with own and foreign strays: swept in place, paid by its carrier.
    let a1 = a1_view(&f, (0x11, 0));
    let p = write(&dir, "a1.json", &a1);
    let sw = prep(&o_sweep, &a1, 1).ok().expect("built");
    assert!(matches!(sw.funding, crate::common::Funding::Own));
    assert_eq!(sw.returned.len(), 2, "own token and the foreign token: {:?}", sw.returned);
    assert_eq!(sw.left.len(), 2, "unproven stray and foreign stray without a program: {:?}", sw.left);
    assert!(sw.disclosure.contains("90-day idle window restarts"));
    assert_eq!(sw.built.tx.outputs[0].script_public_key, spk_to_string(&f.a1.spk()), "output 0 continues the order");
    assert_eq!(sw.built.tx.outputs[0].covenant.as_ref().unwrap().covenant_id, A1);
    assert_eq!(sw.built.tx.inputs.len(), 4, "order + 2 own strays + 1 foreign, no custody, no funding");
    // Signed and sent by the command, and engine-validated from its file.
    assert_eq!(run_op(order::Op::Sweep, &url, &p, &format!("--yes --out-dir {}", out.display())), 0);
    assert_eq!(node.lock().unwrap().submitted.len(), 1);
    let s = signed_from(out.join(format!("{}.sweep.json", to_hex(&A1))).to_str().unwrap());
    assert_eq!(s.tx.outputs[0].script_public_key, spk_to_string(&f.a1.spk()));
    assert_eq!(s.tx.inputs.len(), 4);

    // The sweep of a bid needs funding: the smallest sufficient plain KAS UTXO of the maker, from
    // the node.
    let bid_view = view(
        A2,
        template(TemplateId::KobBid).hash,
        any_json(&f.a2),
        (0x21, 0),
        f.bid_value,
        None,
        vec![tview(P, TOKEN, 0x23, 5, A2, false, true)],
    );
    let b = prep(&o_sweep, &bid_view, 1).ok().expect("built");
    match &b.funding {
        crate::common::Funding::Key(k) => assert_eq!((k.utxo.transaction_id, k.utxo.index), ([0x91; 32], 0)),
        crate::common::Funding::Own => panic!("a bid sweep needs funding"),
    }
    assert_eq!(b.built.tx.outputs[0].script_public_key, spk_to_string(&f.a2.spk()));
    assert_eq!(b.built.tx.outputs[0].value, f.bid_value, "a funded sweep keeps the bid's escrow");

    // A stale view (the order moved on): refused, nothing built, exit 1.
    let stale = a1_view(&f, (0x11, 5));
    let (status, reason) = why(prep(&o_sweep, &stale, 1));
    assert_eq!(status, "refused");
    assert!(reason.contains("stale view"), "{reason}");
    assert_eq!(run_op(order::Op::Sweep, &url, &write(&dir, "stale.json", &stale), "--dry-run"), 1);

    // A page: the key's order is swept and submitted, another maker's is skipped (not an error).
    let other = view(
        A6,
        template(TemplateId::KobAsk).hash,
        any_json(&f.a6),
        (0x61, 0),
        CARRIER,
        None,
        vec![tview(P, TOKEN, 0x63, 1, A6, false, true)],
    );
    let (status, reason) = why(prep(&o_sweep, &other, 1));
    assert_eq!(status, "skipped");
    assert!(reason.contains("another maker"), "{reason}");
    let page = json!({"items": [a1_view(&f, (0x11, 0)), other], "next_cursor": null});
    let pagef = write(&dir, "page.json", &page);
    let before = node.lock().unwrap().submitted.len();
    // Without `--yes` and without a terminal the sweep is refused, and nothing is signed or sent.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        assert_eq!(run_op(order::Op::Sweep, &url, &pagef, ""), 1, "a refusal is an exit code 1");
        assert_eq!(node.lock().unwrap().submitted.len(), before, "nothing submitted");
    }
    assert_eq!(run_op(order::Op::Sweep, &url, &pagef, "--yes"), 0);
    assert_eq!(node.lock().unwrap().submitted.len(), before + 1);

    // The maker's cancel: refused without --yes, submitted with it.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        assert_eq!(run_op(order::Op::Cancel, &url, &p, ""), 1);
        assert_eq!(node.lock().unwrap().submitted.len(), before + 1, "nothing more submitted");
    }
    assert_eq!(run_op(order::Op::Cancel, &url, &p, "-y"), 0);
    assert_eq!(node.lock().unwrap().submitted.len(), before + 2);
    // --yes and --dry-run exclude each other: a usage error.
    assert_eq!(run_op(order::Op::Cancel, &url, &p, "--yes --dry-run"), 2);
    // Neither an id nor a file: a usage error.
    assert_eq!(crate::trade::actions::run_cancel(&v(&format!("--key-file {} --node {url} --network {NET}", keyf(1)))), 2);
    assert_eq!(crate::trade::actions::run_sweep(&v(&format!("--key-file {} --node {url} --network {NET}", keyf(1)))), 2);

    // The maker's cancel from the view: custody, own and foreign strays back to the maker.
    let c = prep(&o_cancel, &a1, 1).ok().expect("built");
    assert_eq!(c.built.tx.inputs.len(), 5, "order + custody + 2 own strays + 1 foreign");
    assert!(c.disclosure.contains("the custody (10000 units)"), "{}", c.disclosure);
    let dry = dir.join("out2");
    assert_eq!(run_op(order::Op::Cancel, &url, &p, &format!("--yes --out-dir {}", dry.display())), 0);
    let s = signed_from(dry.join(format!("{}.cancel.json", to_hex(&A1))).to_str().unwrap());
    assert_eq!(s.tx.inputs.len(), 5);

    // An order of a template this build does not pin is unknown: neither cancelled nor swept. From a file that is a
    // skip, not an error.
    let mut unpinned = a1_view(&f, (0x11, 0));
    unpinned["template_hash"] = json!(to_hex(&[0x98; 32]));
    let up = write(&dir, "unpinned.json", &unpinned);
    for op in [&o_cancel, &o_sweep] {
        let (status, reason) = why(prep(op, &unpinned, 1));
        assert_eq!(status, "skipped");
        assert_eq!(reason, "template is neither pinned by this build nor in its cancel-only table");
    }
    let before = node.lock().unwrap().submitted.len();
    assert_eq!(run_op(order::Op::Cancel, &url, &up, "--yes"), 0);
    assert_eq!(node.lock().unwrap().submitted.len(), before);

    // A key that is not the maker builds nothing.
    assert_eq!(why(prep(&o_cancel, &a1, 2)).0, "skipped");
    // A backup is not a view: an error, and nothing sent.
    let (b, _) = files(&f, &dir);
    assert_eq!(run_op(order::Op::Sweep, &url, &b, "--yes"), 1);
    assert_eq!(node.lock().unwrap().submitted.len(), before);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn input_formats_and_bad_input() {
    let f = fixture();
    let dir = tmp("inputs");
    let (backup, export) = files(&f, &dir);
    let p = inputs::read_file(&backup, NET).unwrap();
    assert_eq!(p.entries.len(), 4);
    assert_eq!(p.rejected.len(), 1);
    let a7 = p.entries.iter().find(|e| e.covenant_id == A7).unwrap();
    assert_eq!(a7.spans, vec![f.a7_now.encode(), f.a7_placed.encode()], "the last proven state first");
    assert!(a7.later);
    let a1 = p.entries.iter().find(|e| e.covenant_id == A1).unwrap();
    assert_eq!(a1.ext, Some(EXT), "from the custody token state");
    assert_eq!(p.entries.iter().find(|e| e.covenant_id == A5).unwrap().ext, None);
    assert!(inputs::read_file(&backup, "mainnet").unwrap_err().contains("network"));
    let e = inputs::read_file(&export, NET).unwrap();
    assert_eq!((e.entries.len(), e.rejected.len()), (5, 2));
    assert!(e.rejected.iter().any(|r| r.reason.contains("covenant_id")));
    // A view and a page.
    let p = inputs::parse(&a1_view(&f, (0x11, 0)), "v", NET).unwrap();
    assert_eq!(p.views.len(), 1);
    let vw = &p.views[0];
    assert_eq!(vw.state.as_ref(), Some(&f.a1));
    assert_eq!(vw.strays.len(), 5);
    assert_eq!(vw.strays[2].program, Some(PF));
    assert!(vw.strays[2].foreign && vw.strays[3].state.is_none());
    assert_eq!(vw.custody.as_ref().unwrap().amount, 10 * SCALE);
    assert_eq!(vw.entry().spans, vec![f.a1.encode()]);
    let mut bad = a1_view(&f, (0x11, 0));
    bad["state"] = json!({"kind": "KobAsk", "state": {"maker": "nothex"}});
    let page = inputs::parse(&json!({"items": [a1_view(&f, (0x11, 0)), bad]}), "page", NET).unwrap();
    assert_eq!((page.views.len(), page.rejected.len()), (1, 1));
    let mut bad = a1_view(&f, (0x11, 0));
    bad["strays"][0]["program"] = json!("KobAsk");
    assert_eq!(inputs::parse(&bad, "v", NET).unwrap().rejected.len(), 1, "a stray's program must be a token program");
    // An unproven view has no state.
    let mut unproven = a1_view(&f, (0x11, 0));
    unproven["state_known"] = json!(false);
    assert!(inputs::parse(&unproven, "v", NET).unwrap().views[0].state.is_none());
    // Documents that are none of the three.
    for doc in [
        json!([1, 2]),
        json!({"hello": 1}),
        json!({"format": "kob-backup", "version": 2, "network": NET, "records": []}),
        json!({"version": 3, "network": NET, "orders": []}),
        json!({"version": 2, "orders": []}),
        json!({"items": 5}),
    ] {
        assert!(inputs::parse(&doc, "x", NET).is_err(), "{doc}");
    }
    std::fs::write(dir.join("nope.json"), "not json").unwrap();
    assert!(inputs::read_file(&dir.join("nope.json"), NET).unwrap_err().contains("not JSON"));
    assert!(inputs::read_file(&dir.join("missing.json"), NET).is_err());
    // Merging: one order per covenant id, every distinct span kept, the later entry first.
    let mut all = inputs::read_file(&backup, NET).unwrap().entries;
    all.extend(inputs::read_file(&export, NET).unwrap().entries);
    let (merged, notes) = inputs::merge(all);
    assert_eq!(merged.len(), 8);
    assert!(notes.is_empty());
    assert_eq!(merged.iter().find(|e| e.covenant_id == A1).unwrap().spans.len(), 1);
    // Arguments.
    assert!(recover::parse_args(&v("--node ws://x:1")).is_err(), "needs --from");
    // No `--node` and no `$KOB_NODE_WRPC`: the public nodes of the network. The Kaspa resolvers
    // name them when a node is first asked.
    if std::env::var(crate::wrpc::NODE_ENV).is_err() {
        let a = recover::parse_args(&v("--from a.json --network testnet-10")).unwrap();
        assert_eq!(a.node, "resolver:testnet-10");
        let a = recover::parse_args(&v("--from a.json --network testnet-10 --node resolver")).unwrap();
        assert_eq!(a.node, "resolver:testnet-10");
    }
    assert!(
        recover::parse_args_with(&v("--from a.json --node ws://x:1 --network testnet-10 --cancel"), None).is_err(),
        "--cancel needs a key"
    );
    // The new spellings, and one key only.
    let k =
        recover::parse_args_with(&v("--from a.json --node ws://x:1 --network testnet-10 --cancel --key-file k.txt"), None).unwrap();
    assert_eq!(k.key, Some(crate::token::KeySource::File("k.txt".into())));
    assert!(recover::parse_args_with(
        &v("--from a.json --node ws://x:1 --network testnet-10 --cancel --key-file a --key-env B"),
        None
    )
    .is_err());
    let k =
        recover::parse_args_with(&v("--from a.json --node ws://x:1 --network testnet-10 --cancel --key-env MY_KEY"), None).unwrap();
    assert_eq!(k.key, Some(crate::token::KeySource::Env("MY_KEY".into())));
    assert!(
        recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --dry-run")).is_err(),
        "--dry-run belongs to --cancel"
    );
    // No --network: the build's own network, else mainnet (never testnet-10 by default).
    let want = kob_protocol::artifacts::deployment_network().unwrap_or("mainnet");
    assert_eq!(recover::parse_args(&v("--from a.json --node ws://x:1")).unwrap().network, want);
    assert!(recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --network moon")).is_err());
    assert!(
        recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --fee-rate 5 --cancel --key-file k.txt")).is_err()
    );
    assert!(recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --bogus")).is_err());
    assert!(recover::parse_args(&v("--from a.json --node ws://x:1 --network testnet-10 --lots 3")).is_err(), "no lot flags remain");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn candidate_search() {
    let tpl = TemplateId::KobAsk;
    let placed = AnyState::KobAsk(ask(1, 10 * SCALE));
    let amounts = |c: &[recover::Candidate]| c.iter().map(|c| c.state.amount_left().unwrap()).collect::<Vec<_>>();
    // The known state, then amountLeft - k x minFill (minFill = 1000): 9000 .. 1000.
    let c = recover::candidates(tpl, std::slice::from_ref(&placed), &[]);
    assert_eq!(c.len(), 10, "known + 9000 .. 1000");
    assert_eq!(c[0].state, placed);
    assert_eq!(c[0].via, VIA_KNOWN);
    assert_eq!(amounts(&c), (1..=10).rev().map(|k| k * SCALE).collect::<Vec<_>>());
    assert!(c[1..].iter().all(|c| c.via == VIA_FALLBACK));
    assert_eq!(c[9].state.amount_left(), Some(SCALE));
    // The hints of the maker come right after the known states, before the fallback. A hint on the
    // grid is not repeated.
    let c = recover::candidates(tpl, std::slice::from_ref(&placed), &[6_500, 7_000]);
    assert_eq!(c.len(), 11, "known + two hints + the fallback grid without the 7000 the hint already gave");
    assert_eq!(amounts(&c)[..3], [10_000, 6_500, 7_000]);
    assert_eq!((c[1].via, c[2].via), (VIA_HINT, VIA_HINT));
    assert!(c[3..].iter().all(|c| c.via == VIA_FALLBACK));
    // A later state first, no duplicate scripts.
    let later = AnyState::KobAsk(ask(1, 6 * SCALE));
    let c = recover::candidates(tpl, &[later.clone(), placed.clone()], &[]);
    assert_eq!(c.len(), 10);
    assert_eq!((c[0].state.amount_left(), c[1].state.amount_left()), (Some(6000), Some(10000)));
    // Capped.
    let big = AnyState::KobAsk(ask(1, 1_000 * SCALE));
    assert_eq!(recover::candidates(tpl, &[big], &[]).len(), recover::MAX_CANDIDATES);
    // A bid has no amount left, because its quantity is its escrow, and its script is fixed. It has
    // one candidate, with or without hints.
    let bid_state = AnyState::KobBid(bid(1));
    assert_eq!(recover::candidates(TemplateId::KobBid, std::slice::from_ref(&bid_state), &[5_000]).len(), 1);
    assert!(crate::common::script_is_fixed(&bid_state));
    assert!(!crate::common::script_is_fixed(&placed));
    // A mode-1 bid keeps what it buys, and every fill splices `bought` into its script: its candidates
    // are the known state, the hints taken as `bought`, then `bought = k x minFill`. Modes 0 and 2 stay fixed.
    let collected = AnyState::KobBid(BidState { mode: 1, ..bid(1) });
    assert!(!crate::common::script_is_fixed(&collected));
    for mode in [0, 2] {
        let other = AnyState::KobBid(BidState { mode, recv_threshold: i64::from(mode == 2), ..bid(1) });
        assert!(crate::common::script_is_fixed(&other), "mode {mode}");
        assert_eq!(recover::candidates(TemplateId::KobBid, &[other], &[3_000]).len(), 1, "mode {mode}");
    }
    let c = recover::candidates(TemplateId::KobBid, std::slice::from_ref(&collected), &[3_000]);
    let bought = |c: &[recover::Candidate]| c.iter().map(|c| c.state.delivery().unwrap().bought).collect::<Vec<_>>();
    assert_eq!(c.len(), recover::MAX_CANDIDATES);
    assert_eq!(bought(&c)[..5], [0, 3_000, 1_000, 2_000, 4_000]);
    assert_eq!((c[0].via, c[1].via, c[2].via), (VIA_KNOWN, VIA_HINT, VIA_FALLBACK));
    // A later known state (it already holds 3000) is tried first and keeps its own grid.
    let later = collected.with_bought(3_000).unwrap();
    let c = recover::candidates(TemplateId::KobBid, &[later.clone(), collected.clone()], &[]);
    assert_eq!((c[0].state.clone(), bought(&c)[1]), (later, 0));
    assert!(crate::common::amount_is_the_only_mutable_field(TemplateId::KobAsk));
    assert!(!crate::common::amount_is_the_only_mutable_field(TemplateId::KobCondAsk));
    // Template resolution: only the order templates this build pins.
    assert_eq!(order_template(&template(TemplateId::KobAsk).hash), Some(TemplateId::KobAsk));
    assert_eq!(order_template(&token_template(P).hash), None, "a token program is not an order template");
    assert_eq!(order_template(&[0x99; 32]), None);
    // A non-canonical or foreign span does not decode. A state is encoded only under the template
    // of its own kind.
    assert!(decode_state(tpl, &[0u8; 3]).is_err());
    assert_eq!(decode_state(tpl, &placed.encode()).unwrap(), placed);
    assert!(encode_state(TemplateId::KobBid, &placed).is_err());
    // The custody a state implies: the whole state its order pins, its class included (finding R8F3c-1); a bid holds none.
    let (st, _) = recover::custody_target(&placed, A1).unwrap().unwrap();
    assert_eq!((st.amount(), st.owner(), st.extension()), (10 * SCALE, A1, EXT));
    assert!(recover::custody_target(&bid_state, A2).unwrap().is_none());
}

/// A Collected pair sell's fill moves both `amountLeft` (by the A sold) and `bought` (by the
/// B received, `tOut`, at least ceil(n x price / scale(A))) (finding R2A-1). With the amount left as a hint, the
/// search reaches the state of one fill at the limit price and of a few fills with rounding.
#[test]
fn a_collected_pair_sells_search_moves_amount_left_and_bought_together() {
    let placed = PairState { mode: 1, price: 3 * SCALE / 2 + 1, ..pair_order(1, true) };
    let after = |sold: i64, extra: i64| PairState {
        amount_left: placed.amount_left - sold,
        custody: placed.amount_left - sold,
        bought: placed.t_out_min(sold, placed.price).unwrap() + extra,
        ..placed.clone()
    };
    let c = recover::candidates(TemplateId::KobPair, &[AnyState::KobPair(placed.clone())], &[6 * SCALE]);
    for extra in [0, 1, 3] {
        let want = AnyState::KobPair(after(4 * SCALE, extra));
        assert!(c.iter().any(|c| c.state == want && c.via == VIA_HINT), "bought + {extra}");
    }
    // A pair bid's bought moves by n, which the hint grid already covers; a mode-0 sell has no bought.
    let mode0 = AnyState::KobPair(pair_order(1, true));
    assert!(recover::candidates(TemplateId::KobPair, &[mode0], &[6 * SCALE])
        .iter()
        .all(|c| c.state.delivery().is_none_or(|d| d.bought == 0)));
}

/// An order under a retired template of the cancel-only table (`KobBid` b995661f).
///
/// `kob cancel` (from the single-order view of the indexer, `cancel_only`) and
/// `kob recover --cancel` (from a backup record) cancel it through the own script of that
/// template, engine-validated. `kob sweep` skips it. A recover dry run submits nothing.
#[test]
fn retired_template_orders_are_cancelled_from_views_and_backups() {
    const AR: [u8; 32] = [0xd1; 32];
    let r = kob_protocol::retired::retired().iter().find(|r| r.label() == "KobBid b995661f").unwrap();
    let b = bid(1);
    let value = b.escrow(10 * SCALE, 3).unwrap() as u64;
    let s = AnyState::KobBid(b);
    let spk = r.spk(&r.encode_state(&s).unwrap()).unwrap();
    assert_ne!(spk, s.spk(), "the retired script is not today's");
    let (url, node) =
        mock::start(vec![node_utxo(&spk, 0xd2, 0, value, Some(AR)), node_utxo(&p2pk_spk(&pk(1)), 0x91, 0, 50 * KAS, None)]);
    let dir = tmp("retired");
    let key = keyf(1);
    let mut vw = view(AR, r.hash, any_json(&s), (0xd2, 0), value, None, vec![]);
    vw["cancel_only"] = json!(true);
    let p = write(&dir, "retired.json", &vw);
    let c = prep(&opts(order::Op::Cancel, &url), &vw, 1).ok().expect("built");
    assert!(c.disclosure.contains("older contract version, cancel only: KobBid b995661f"), "{}", c.disclosure);
    assert_eq!(c.built.tx.inputs[0].utxo.script_public_key, spk_to_string(&spk), "the order input is the retired template's script");
    // The command signs it, engine-validated from its file, and sends it.
    let out = dir.join("out");
    assert_eq!(run_op(order::Op::Cancel, &url, &p, &format!("--yes --out-dir {}", out.display())), 0);
    let signed = signed_from(out.join(format!("{}.cancel.json", to_hex(&AR))).to_str().unwrap());
    assert_eq!(signed.tx.inputs[0].utxo.script_public_key, spk_to_string(&spk));
    assert_eq!(why(prep(&opts(order::Op::Sweep, &url), &vw, 1)).0, "skipped", "a retired template is only cancelled");

    // The backup record of the web wallet for it is found on the node under the retired script and
    // cancelled with `--cancel`.
    let rec = record(AR, "KobBid", r.hash, &hex_state(&s), pk(1));
    let backup = write(
        &dir,
        "backup.json",
        &json!({"format": "kob-backup", "version": 1, "network": NET, "exportedAt": "2026-11-06T00:00:00Z", "records": [rec], "txs": {}}),
    );
    let a = recover::parse_args(&v(&format!(
        "--from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {key} --out-dir {}",
        backup.display(),
        to_hex(&pk(1)),
        dir.join("signed").display()
    )))
    .unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(ok, "{report}");
    let o = by_cov(&report, AR);
    assert_eq!(o["status"], "live", "{o}");
    assert_eq!(o["template"], "retired (cancel only): KobBid b995661f");
    assert_eq!(o["cancel"]["status"], "signed", "{o}");
    let signed = signed_from(o["cancel"]["file"].as_str().unwrap());
    assert_eq!(signed.tx.inputs[0].utxo.script_public_key, spk_to_string(&spk));
    assert_eq!(node.lock().unwrap().submitted.len(), 1, "only the cancel from the view was sent: the recover dry run sends nothing");
    let _ = std::fs::remove_dir_all(dir);
}

/// A web backup record of an order under a retired template placed before the delivery block
/// (`KobBid` dfcd78f1): its state span is in the legacy layout, shorter than today's.
///
/// `kob recover --from` decodes it as canonical in the template's own layout, finds it on the node
/// under that template's script, reports its state span in that layout and builds its cancel.
#[test]
fn recover_finds_a_retired_legacy_layout_bid_from_its_backup() {
    const AR: [u8; 32] = [0xd5; 32];
    let r = kob_protocol::retired::retired().iter().find(|r| r.label() == "KobBid dfcd78f1").unwrap();
    assert_eq!(r.layout, kob_protocol::state::StateLayout::Legacy);
    let b = bid(1);
    let value = b.escrow(10 * SCALE, 3).unwrap() as u64;
    let s = AnyState::KobBid(b);
    let span = r.encode_state(&s).unwrap();
    assert!(span.len() < s.encode().len(), "the legacy span is shorter than today's");
    assert!(decode_state(TemplateId::KobBid, &span).is_err(), "today's canonical check refuses the legacy span");
    let spk = r.spk(&span).unwrap();
    let (url, _node) =
        mock::start(vec![node_utxo(&spk, 0xd6, 0, value, Some(AR)), node_utxo(&p2pk_spk(&pk(1)), 0x92, 0, 50 * KAS, None)]);
    let dir = tmp("retired-legacy");
    let key = keyf(1);
    let mut rec = record(AR, "KobBid", r.hash, &to_hex(&span), pk(1));
    rec["last"] = json!({"state": to_hex(&span), "txid": to_hex(&[0xd6; 32]), "index": 0, "daa": "1000"});
    let backup = write(
        &dir,
        "backup.json",
        &json!({"format": "kob-backup", "version": 1, "network": NET, "exportedAt": "2026-11-06T00:00:00Z", "records": [rec], "txs": {}}),
    );
    let a = recover::parse_args(&v(&format!(
        "--from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {key} --out-dir {}",
        backup.display(),
        to_hex(&pk(1)),
        dir.join("signed").display()
    )))
    .unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(ok, "{report}");
    let o = by_cov(&report, AR);
    assert_eq!(o["status"], "live", "{o}");
    assert_eq!(o["template"], "retired (cancel only): KobBid dfcd78f1");
    assert_eq!(o["state"], to_hex(&span), "the report gives the span in the template's own layout");
    assert_eq!(o["cancel"]["status"], "signed", "{o}");
    let signed = signed_from(o["cancel"]["file"].as_str().unwrap());
    assert_eq!(signed.tx.inputs[0].utxo.script_public_key, spk_to_string(&spk));
    let _ = std::fs::remove_dir_all(dir);
}

/// Pair orders: a sell-first `KobIfdPair` holds two custodies (its A and its B prefund), and a
/// `KobPair` BID holds a custody of token B.
///
/// `kob cancel --view` returns both custodies, and a stray of token B (the order's own token), from
/// an indexer view. `kob recover` finds the entry and verifies both custodies, and its cancel
/// carries the prefund.
#[test]
fn pair_orders_cancel_from_views_and_recover_with_two_custodies() {
    const B1: [u8; 32] = [0xb2; 32];
    const B2: [u8; 32] = [0xb3; 32];
    let e = ifd_sell_first(1);
    let prefund = e.custody;
    assert_eq!(prefund, 2_009);
    let ev = AnyState::KobIfdPair(e.clone());
    let e_value = e.kas_value().unwrap() as u64 + CARRIER;
    let y = AnyState::KobPair(pair_order(1, false));
    let y_escrow = match &y {
        AnyState::KobPair(p) => p.custody,
        _ => unreachable!(),
    };
    let utxos = vec![
        node_utxo(&ev.spk(), 0xd1, 0, e_value, Some(B1)),
        token_node_utxo(P, TOKEN, 0xd2, 10 * SCALE, B1),
        token_node_utxo(P, TOKEN_B, 0xd3, prefund, B1),
        token_node_utxo(P, TOKEN_B, 0xd4, 7, B1),
        node_utxo(&y.spk(), 0xe1, 0, CARRIER + 8 * KAS, Some(B2)),
        token_node_utxo(P, TOKEN_B, 0xe2, y_escrow, B2),
        node_utxo(&p2pk_spk(&pk(1)), 0x91, 0, 50 * KAS, None),
    ];
    let (url, node) = mock::start(utxos);
    let dir = tmp("pair");
    let key = keyf(1);

    // The view of the entry: the A custody at `custody`, the B prefund at `pair.custodies[1]` and a
    // stray of B.
    let mut ca = tview(P, TOKEN, 0xd2, 10 * SCALE, B1, false, true);
    ca["role"] = json!("custody");
    let mut cb = tview(P, TOKEN_B, 0xd3, prefund, B1, false, true);
    cb["role"] = json!("custody");
    let mut bv = view(
        B1,
        template(TemplateId::KobIfdPair).hash,
        any_json(&ev),
        (0xd1, 0),
        e_value,
        Some(ca.clone()),
        vec![tview(P, TOKEN_B, 0xd4, 7, B1, false, true)],
    );
    bv["pair"] = json!({"custodies": [{"token": to_hex(&TOKEN), "utxo": ca}, {"token": to_hex(&TOKEN_B), "utxo": cb}]});
    let bp = write(&dir, "b1.json", &bv);
    let o_cancel = opts(order::Op::Cancel, &url);
    let out = dir.join("out");
    let cancel_file = |file: &Path, cov: [u8; 32]| {
        assert_eq!(run_op(order::Op::Cancel, &url, file, &format!("--yes --out-dir {}", out.display())), 0);
        signed_from(out.join(format!("{}.cancel.json", to_hex(&cov))).to_str().unwrap())
    };
    let c = prep(&o_cancel, &bv, 1).ok().expect("built");
    assert_eq!(c.built.tx.inputs.len(), 4, "order, both custodies and the stray of B");
    let s = cancel_file(&bp, B1);
    let spent: Vec<([u8; 32], u32)> = s.tx.inputs.iter().map(|i| (i.transaction_id, i.index)).collect();
    for tag in [0xd1u8, 0xd2, 0xd3, 0xd4] {
        assert!(spent.contains(&([tag; 32], 0)), "{tag:#x} spent");
    }
    let d = &c.disclosure;
    assert!(d.contains("the custody (10000 units of") && d.contains("the custody (2009 units of"), "{d}");
    // A view without the prefund custody: both are found from the state at their scripts, and both return (finding R8F3c-1).
    let mut no_b = bv.clone();
    no_b["pair"] = json!({"custodies": [{"token": to_hex(&TOKEN), "utxo": no_b["custody"]["utxo"].clone()}]});
    let nb = prep(&o_cancel, &no_b, 1).ok().expect("built");
    let spent: Vec<[u8; 32]> = nb.built.tx.inputs.iter().map(|i| i.transaction_id).collect();
    assert!(spent.contains(&[0xd2; 32]) && spent.contains(&[0xd3; 32]), "both custodies");

    // A pair BID: its custody is the B escrow (token B's program).
    let mut cy = tview(P, TOKEN_B, 0xe2, y_escrow, B2, false, true);
    cy["role"] = json!("custody");
    let yv = view(B2, template(TemplateId::KobPair).hash, any_json(&y), (0xe1, 0), CARRIER + 8 * KAS, Some(cy), vec![]);
    assert!(prep(&o_cancel, &yv, 1).is_ok());
    let s = cancel_file(&write(&dir, "b2.json", &yv), B2);
    assert!(s.tx.inputs.iter().any(|i| i.transaction_id == [0xe2; 32]), "the escrow custody is spent");

    // Recover: an export entry of each. Both custodies of the entry are verified, and the cancel
    // carries the prefund.
    let entry = |cov: [u8; 32], tpl: [u8; 32], s: &AnyState| json!({"template_hash": to_hex(&tpl), "state": hex_state(s), "covenant_id": to_hex(&cov), "extension_commitment": to_hex(&EXT)});
    let export = json!({"version": 2, "network": NET, "orders": [
        entry(B1, template(TemplateId::KobIfdPair).hash, &ev),
        entry(B2, template(TemplateId::KobPair).hash, &y),
    ]});
    let ep = write(&dir, "export.json", &export);
    let a = recover::parse_args(&v(&format!(
        "--from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {key} --out-dir {}",
        ep.display(),
        to_hex(&pk(1)),
        dir.join("signed").display()
    )))
    .unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(ok, "{report}");
    let b1 = by_cov(&report, B1);
    assert_eq!((b1["status"].as_str(), b1["custody"]["status"].as_str()), (Some("live"), Some("verified")), "{b1}");
    assert_eq!((b1["prefund"]["status"].as_str(), b1["prefund"]["amount"].as_str()), (Some("verified"), Some("2009")), "{b1}");
    assert_eq!(b1["cancel"]["status"], "signed", "{b1}");
    let s = signed_from(b1["cancel"]["file"].as_str().unwrap());
    let spent: Vec<[u8; 32]> = s.tx.inputs.iter().map(|i| i.transaction_id).collect();
    assert!(spent.contains(&[0xd2; 32]) && spent.contains(&[0xd3; 32]), "both custodies");
    let b2 = by_cov(&report, B2);
    assert_eq!((b2["status"].as_str(), b2["custody"]["status"].as_str()), (Some("live"), Some("verified")), "{b2}");
    assert!(b2.get("prefund").is_none());
    assert_eq!(b2["cancel"]["status"], "signed");
    assert_eq!(node.lock().unwrap().submitted.len(), 2, "the two cancels from views; the recover dry run sends nothing");
    let _ = std::fs::remove_dir_all(dir);
}

/// An unbound curve (created in its token's genesis: `tokenCovId` zero, its custody genesis output 0) is cancelled from
/// its indexer view and from a backup record: its token is its custody's, which must sit in the curve's own transaction.
/// The tokens go back to the maker under that token's covenant id, engine-validated. A custody from another
/// transaction is refused, nothing built.
#[test]
fn an_unbound_curve_is_cancelled_from_its_view_and_its_backup() {
    const CV: [u8; 32] = [0xc5; 32];
    let (h, pl, sl) = tok_fields(P);
    let curve = kob_protocol::state::CurveAskState {
        maker: pk(1),
        token_cov_id: [0; 32],
        token_tpl_hash: h,
        tpl_prefix_len: pl,
        tpl_suffix_len: sl,
        scale: SCALE,
        min_fill: SCALE,
        tip: 0,
        active_from: 0,
        level_size: 5 * SCALE,
        total: 10 * SCALE,
        amount_left: 10 * SCALE,
        extension_commitment: EXT,
        table: vec![250_000_000, 260_000_000],
    };
    let st = AnyState::KobCurveAsk(curve.clone());
    let tpl = template(TemplateId::KobCurveAsk).hash;
    // the genesis 0xd1: output 0 the custody (of TOKEN, owned by the curve), output 2 the curve
    let custody_spk = owned(P, 10 * SCALE, CV).spk_with(token_template(P));
    let mut utxos = vec![
        node_utxo(&st.spk(), 0xd1, 2, CARRIER, Some(CV)),
        node_utxo(&custody_spk, 0xd1, 0, CARRIER, Some(TOKEN)),
        node_utxo(&p2pk_spk(&pk(1)), 0x91, 0, 50 * KAS, None),
    ];
    // a look-alike of the custody in another transaction (a stray someone sent the curve)
    utxos.push(node_utxo(&custody_spk, 0xd2, 0, CARRIER, Some(TOKEN_B)));
    let (url, node) = mock::start(utxos);
    let dir = tmp("unbound-curve");
    let custody_view = |tag: u8, token: [u8; 32]| {
        let mut c = tview(P, token, tag, 10 * SCALE, CV, false, true);
        c["role"] = json!("custody");
        c
    };
    let doc = view(CV, tpl, any_json(&st), (0xd1, 2), CARRIER, Some(custody_view(0xd1, TOKEN)), vec![]);
    let c = prep(&opts(order::Op::Cancel, &url), &doc, 1).ok().expect("built");
    assert!(c.disclosure.contains("the custody (10000 units)"), "{}", c.disclosure);
    let back = TokenState::user(P, 10 * SCALE, pk(1), EXT).spk_with(token_template(P));
    let o = c.built.tx.outputs.iter().find(|o| o.script_public_key == spk_to_string(&back)).expect("the tokens back to the maker");
    assert_eq!(o.covenant.as_ref().map(|x| x.covenant_id), Some(TOKEN), "under the custody's token");
    let out = dir.join("out");
    let file = write(&dir, "curve.json", &doc);
    assert_eq!(run_op(order::Op::Cancel, &url, &file, &format!("--yes --out-dir {}", out.display())), 0);
    assert_eq!(node.lock().unwrap().submitted.len(), 1);
    let s = signed_from(out.join(format!("{}.cancel.json", to_hex(&CV))).to_str().unwrap());
    assert_eq!(s.tx.inputs.len(), 2, "the curve and its custody (its carrier pays the fee)");

    // the custody the view names sits in another transaction: refused
    let other = view(CV, tpl, any_json(&st), (0xd1, 2), CARRIER, Some(custody_view(0xd2, TOKEN_B)), vec![]);
    let (status, reason) = why(prep(&opts(order::Op::Cancel, &url), &other, 1));
    assert_eq!(status, "refused");
    assert!(reason.contains("own transaction"), "{reason}");

    // `kob recover --cancel` from a backup: the custody is the output of the curve's own transaction at its script
    let mut r = record(CV, "KobCurveAsk", tpl, &hex_state(&st), pk(1));
    r["ext"] = json!(to_hex(&EXT));
    let backup = write(
        &dir,
        "backup.json",
        &json!({"format": "kob-backup", "version": 1, "network": NET, "exportedAt": "2026-10-02T00:00:00Z", "records": [r], "txs": {}}),
    );
    let a = recover::parse_args(&v(&format!(
        "--from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {}",
        backup.display(),
        to_hex(&pk(1)),
        keyf(1)
    )))
    .unwrap();
    let report = recover::execute(&a).unwrap().0;
    let b = by_cov(&report, CV);
    assert_eq!(b["custody"]["status"], "verified", "{b}");
    assert_eq!(b["custody"]["outpoint"], json!(crate::common::outpoint_str(&[0xd1; 32], 0)), "{b}");
    assert_eq!(b["cancel"]["status"], "signed", "{b}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A Collected (mode 1) buy-stop of 10 whole tokens, unarmed: take-profit 2.00, stop 3.00 with a 3 % band.
fn collected_cond_bid(maker: u8) -> kob_protocol::state::CondBidState {
    let (h, p, s) = tok_fields(P);
    kob_protocol::state::CondBidState {
        maker: pk(maker),
        token_cov_id: TOKEN,
        token_tpl_hash: h,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        extension_commitment: EXT,
        scale: SCALE,
        min_fill: SCALE,
        tip: 0,
        active_from: 0,
        expiry_daa: 400_000_000,
        refund_tip: rtip(),
        delivery_carrier: CARRIER as i64,
        tp_price: 200_000_000,
        stop_price: 300_000_000,
        slip_bps: 300,
        trail_step: 0,
        trail_gap: 0,
        trail_wait: 0,
        min_touch: 1,
        min_rest_daa: 50,
        amount_left: 10 * SCALE,
        armed: 0,
        band_daa: 0,
        keeper_tip: kob_protocol::defaults::tips(P).map(|t| t.keeper_tip as i64).unwrap_or(10_000_000),
        parent: [0; 32],
        rpt_price: 0,
        rpt_pre: 0,
        rpt_until: 0,
        mode: 1,
        recv_threshold: 0,
        topup_tip: 0,
        bought: 0,
    }
}

/// `kob recover --cancel` cancels, from a backup and the node alone, a Collected order that holds bought tokens (finding R3A-1):
/// its bought-custody is looked up from the state and goes back to the maker in the cancel. A `KobBid` after one fill of
/// 3 whole tokens, a buy-stop (`KobCondBid`) after its arming fill of 4 (`amountLeft`, `bought` and `armed` all move)
/// and a pair sell after one fill of 4 whole A, each placed in mode 1; the latter two with `--amount-left`.
#[test]
fn recover_cancels_collected_orders_with_their_bought_custody() {
    const CB: [u8; 32] = [0xe1; 32];
    const CC: [u8; 32] = [0xe2; 32];
    const CP: [u8; 32] = [0xe3; 32];
    let b0 = BidState { mode: 1, ..bid(1) };
    let b_value = b0.escrow(10 * SCALE, 3).unwrap() as u64;
    let b_now = AnyState::KobBid(BidState { bought: 3 * SCALE, ..b0.clone() });
    let c0 = collected_cond_bid(1);
    let c_value = c0.escrow(3).unwrap() as u64;
    let c_now =
        AnyState::KobCondBid(kob_protocol::state::CondBidState { amount_left: 6 * SCALE, bought: 4 * SCALE, armed: 1, ..c0.clone() });
    let p0 = PairState { mode: 1, ..pair_order(1, true) };
    let p_now = AnyState::KobPair(PairState {
        amount_left: 6 * SCALE,
        custody: 6 * SCALE,
        bought: p0.t_out_min(4 * SCALE, p0.price).unwrap(),
        ..p0.clone()
    });
    let utxos = vec![
        node_utxo(&b_now.spk(), 0xe1, 0, b_value, Some(CB)),
        token_node_utxo(P, TOKEN, 0xe4, 3 * SCALE, CB),
        node_utxo(&c_now.spk(), 0xe2, 0, c_value, Some(CC)),
        token_node_utxo(P, TOKEN, 0xe5, 4 * SCALE, CC),
        node_utxo(&p_now.spk(), 0xe3, 0, 5 * KAS, Some(CP)),
        token_node_utxo(P, TOKEN, 0xe6, 6 * SCALE, CP),
        token_node_utxo(P, TOKEN_B, 0xe7, 4 * SCALE, CP),
        node_utxo(&p2pk_spk(&pk(1)), 0x91, 0, 50 * KAS, None),
    ];
    let (url, node) = mock::start(utxos);
    let dir = tmp("collected");
    let rec = |cov: [u8; 32], kind: TemplateId, s: AnyState| {
        let mut r = record(cov, kind.name(), template(kind).hash, &hex_state(&s), pk(1));
        r["ext"] = json!(to_hex(&EXT));
        r
    };
    let records = vec![
        rec(CB, TemplateId::KobBid, AnyState::KobBid(b0)),
        rec(CC, TemplateId::KobCondBid, AnyState::KobCondBid(c0)),
        rec(CP, TemplateId::KobPair, AnyState::KobPair(p0)),
    ];
    let backup = write(
        &dir,
        "backup.json",
        &json!({"format": "kob-backup", "version": 1, "network": NET, "exportedAt": "2026-10-02T00:00:00Z", "records": records, "txs": {}}),
    );
    let out = dir.join("out");
    let a = recover::parse_args(&v(&format!(
        "--from {} --node {url} --network {NET} --maker {} --amount-left {}=6000 --amount-left {}=6000 --cancel --dry-run --key-file {} --out-dir {}",
        backup.display(),
        to_hex(&pk(1)),
        to_hex(&CC),
        to_hex(&CP),
        keyf(1),
        out.display()
    )))
    .unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(ok, "{report}");
    for (cov, bought, token) in [(CB, 3 * SCALE, TOKEN), (CC, 4 * SCALE, TOKEN), (CP, 4 * SCALE, TOKEN_B)] {
        let o = by_cov(&report, cov);
        assert_eq!(o["status"], "live", "{o}");
        assert_eq!(o["bought"]["status"], "verified", "{o}");
        assert_eq!(o["cancel"]["status"], "signed", "{o}");
        let s = signed_from(o["cancel"]["file"].as_str().unwrap());
        let spk = spk_to_string(&TokenState::user(P, bought, pk(1), EXT).spk_with(token_template(P)));
        assert!(
            s.tx.outputs.iter().any(|x| x.script_public_key == spk && x.covenant.as_ref().map(|c| c.covenant_id) == Some(token)),
            "{}: the bought tokens back to the maker",
            to_hex(&cov)
        );
    }
    assert!(node.lock().unwrap().submitted.is_empty());
    // the bought-custody gone from the node: the cancel is refused, never built without it
    let (url2, _n2) =
        mock::start(vec![node_utxo(&b_now.spk(), 0xe1, 0, b_value, Some(CB)), node_utxo(&p2pk_spk(&pk(1)), 0x91, 0, 50 * KAS, None)]);
    let a = recover::parse_args(&v(&format!(
        "--from {} --node {url2} --network {NET} --maker {} --cancel --dry-run --key-file {} --out-dir {}",
        backup.display(),
        to_hex(&pk(1)),
        keyf(1),
        out.display()
    )))
    .unwrap();
    let (report, ok) = recover::execute(&a).unwrap();
    assert!(!ok);
    let o = by_cov(&report, CB);
    assert_eq!(o["cancel"]["status"], "failed", "{o}");
    assert!(o["cancel"]["reason"].as_str().unwrap().contains("bought-custody"), "{o}");
    // a Collected pair buy: amountLeft, the B escrow and bought all move with a fill
    let pb = PairState { mode: 1, ..pair_order(1, false) };
    let after = PairState {
        amount_left: 6 * SCALE,
        custody: pb.custody - pb.s_out(4 * SCALE, pb.price).unwrap(),
        bought: 4 * SCALE,
        ..pb.clone()
    };
    let c = recover::candidates(TemplateId::KobPair, &[AnyState::KobPair(pb)], &[6 * SCALE]);
    assert!(c.iter().any(|c| c.state == AnyState::KobPair(after.clone()) && c.via == VIA_HINT));
    let _ = std::fs::remove_dir_all(dir);
}

/// A token-launch curve placed in its token's genesis (unbound) writes its token into its state at its first
/// fill. `kob recover` tries that bound state with the token the backup record names, finds the curve after a fill and
/// cancels it.
#[test]
fn recover_finds_an_unbound_curve_after_its_first_fill() {
    const CV: [u8; 32] = [0xc6; 32];
    let (h, pl, sl) = tok_fields(P);
    let curve = kob_protocol::state::CurveAskState {
        maker: pk(1),
        token_cov_id: [0; 32],
        token_tpl_hash: h,
        tpl_prefix_len: pl,
        tpl_suffix_len: sl,
        scale: SCALE,
        min_fill: SCALE,
        tip: 0,
        active_from: 0,
        level_size: 5 * SCALE,
        total: 10 * SCALE,
        amount_left: 10 * SCALE,
        extension_commitment: EXT,
        table: vec![250_000_000, 260_000_000],
    };
    let placed = AnyState::KobCurveAsk(curve.clone());
    let now = AnyState::KobCurveAsk(kob_protocol::state::CurveAskState { token_cov_id: TOKEN, amount_left: 9 * SCALE, ..curve });
    let utxos = vec![
        node_utxo(&now.spk(), 0xd3, 0, CARRIER, Some(CV)),
        token_node_utxo(P, TOKEN, 0xd4, 9 * SCALE, CV),
        node_utxo(&p2pk_spk(&pk(1)), 0x91, 0, 50 * KAS, None),
    ];
    let (url, _node) = mock::start(utxos);
    let dir = tmp("unbound-filled");
    let mut r = record(CV, "KobCurveAsk", template(TemplateId::KobCurveAsk).hash, &hex_state(&placed), pk(1));
    r["ext"] = json!(to_hex(&EXT));
    let run = |r: &Value| {
        let backup = write(
            &dir,
            "backup.json",
            &json!({"format": "kob-backup", "version": 1, "network": NET, "exportedAt": "2026-10-02T00:00:00Z", "records": [r], "txs": {}}),
        );
        let a = recover::parse_args(&v(&format!(
            "--from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {} --out-dir {}",
            backup.display(),
            to_hex(&pk(1)),
            keyf(1),
            dir.join("out").display()
        )))
        .unwrap();
        recover::execute(&a).unwrap().0
    };
    assert_eq!(by_cov(&run(&r), CV)["status"], "not_found", "without the token the bound state is never tried");
    r["token"] = json!(to_hex(&TOKEN));
    let o = by_cov(&run(&r), CV);
    assert_eq!(o["status"], "live", "{o}");
    assert_eq!(o["custody"]["status"], "verified", "{o}");
    assert_eq!(o["cancel"]["status"], "signed", "{o}");
    let _ = std::fs::remove_dir_all(dir);
}

/// The class of a decoy (finding R8F3c-1).
const DECOY: [u8; 32] = [0x99; 32];

/// A decoy of A1's custody: the same amount owned by A1, of another extension commitment.
fn decoy_state() -> TokenState {
    TokenState::custody(Family::Kcc20, 10 * SCALE, A1, DECOY)
}

fn decoy_view(tag: u8) -> Value {
    let mut t = tview(P, TOKEN, tag, 10 * SCALE, A1, false, true);
    t["state"] = serde_json::to_value(decoy_state()).unwrap();
    t["role"] = json!("custody");
    t
}

/// The custody a cancel spends is what the order's state pins, found at its script on the node, never
/// what the view names (findings R8F3c-1, R8F3c-4). A view whose custody is a decoy of another class (and which leaves the real custody out) cancels
/// with the real custody when the decoy does not exist, and is refused with "sweep first" when it does, since the decoy
/// cannot leave in the same transaction and a cancel would lock it for ever. A recover file naming the decoy's class finds
/// the real custody.
#[test]
fn a_cancel_takes_the_custody_its_order_pins_never_the_views_decoy() {
    let f = fixture();
    let o_cancel = opts(order::Op::Cancel, "");
    let lying =
        |f: &Fixture| view(A1, template(TemplateId::KobAsk).hash, any_json(&f.a1), (0x11, 0), CARRIER, Some(decoy_view(0x19)), vec![]);
    // The decoy does not exist: the real custody (0x12) is found from the state and returned.
    let (url, _node) = mock::start(f.utxos.clone());
    let o = order::Opts { node: url.clone(), ..o_cancel.clone() };
    let c = prep(&o, &lying(&f), 1).ok().expect("built");
    let spent: Vec<[u8; 32]> = c.built.tx.inputs.iter().map(|i| i.transaction_id).collect();
    assert!(spent.contains(&[0x12; 32]) && !spent.contains(&[0x19; 32]), "{spent:?}");
    assert!(c.left.iter().any(|l| l["reason"] == "not on the node"), "{:?}", c.left);
    // The decoy exists on the node: the cancel is refused and says to sweep first; nothing is built.
    let mut utxos = f.utxos.clone();
    utxos.push(node_utxo(&decoy_state().spk_with(token_template(P)), 0x19, 0, CARRIER, Some(TOKEN)));
    let (url, node) = mock::start(utxos);
    let o = order::Opts { node: url.clone(), ..o_cancel.clone() };
    let (status, reason) = why(prep(&o, &lying(&f), 1));
    assert_eq!(status, "refused");
    assert!(reason.contains("kob sweep") && reason.contains("another extension commitment"), "{reason}");
    let dir = tmp("decoy");
    let file = write(&dir, "lying.json", &lying(&f));
    assert_eq!(run_op(order::Op::Cancel, &url, &file, "--yes"), 1);
    assert!(node.lock().unwrap().submitted.is_empty());
    // The sweep returns the decoy and leaves the custody where it is.
    let sw = prep(&order::Opts { op: order::Op::Sweep, ..o.clone() }, &lying(&f), 1).ok().expect("built");
    let spent: Vec<[u8; 32]> = sw.built.tx.inputs.iter().map(|i| i.transaction_id).collect();
    assert!(spent.contains(&[0x19; 32]) && !spent.contains(&[0x12; 32]), "{spent:?}");
    // A view that names no custody at all still cancels with the one at the state's script.
    let bare = view(A1, template(TemplateId::KobAsk).hash, any_json(&f.a1), (0x11, 0), CARRIER, None, vec![]);
    let (url, _n) = mock::start(f.utxos.clone());
    let c = prep(&order::Opts { node: url, ..o_cancel.clone() }, &bare, 1).ok().expect("built");
    assert!(c.built.tx.inputs.iter().any(|i| i.transaction_id == [0x12; 32]));
    // No UTXO of exactly the pinned state on the node: refused, never "the one with the right amount".
    let only_decoy: Vec<NodeUtxo> = f
        .utxos
        .iter()
        .filter(|u| u.txid != [0x12; 32])
        .cloned()
        .chain([node_utxo(&decoy_state().spk_with(token_template(P)), 0x19, 0, CARRIER, Some(TOKEN))])
        .collect();
    let (url, _n) = mock::start(only_decoy);
    let (status, reason) = why(prep(&order::Opts { node: url, ..o_cancel.clone() }, &lying(&f), 1));
    assert_eq!(status, "refused");
    assert!(reason.contains("no custody of exactly the state the order pins"), "{reason}");
    // `kob recover --cancel` from a file that names the decoy's class: the real custody is found and cancelled.
    let mut utxos = f.utxos.clone();
    utxos.push(node_utxo(&decoy_state().spk_with(token_template(P)), 0x19, 0, CARRIER, Some(TOKEN)));
    let (url, _n) = mock::start(utxos);
    let export = json!({"version": 2, "network": NET, "orders": [{"template_hash": to_hex(&template(TemplateId::KobAsk).hash),
        "state": hex_state(&f.a1), "covenant_id": to_hex(&A1), "extension_commitment": to_hex(&DECOY)}]});
    let ef = write(&dir, "export.json", &export);
    let out = dir.join("out");
    let a = recover::parse_args(&v(&format!(
        "--from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {} --out-dir {}",
        ef.display(),
        to_hex(&pk(1)),
        keyf(1),
        out.display()
    )))
    .unwrap();
    let report = recover::execute(&a).unwrap().0;
    assert_eq!(by_cov(&report, A1)["custody"]["outpoint"], outpoint_str_of([0x12; 32], 0), "{report}");
    assert_eq!(by_cov(&report, A1)["cancel"]["status"], "signed", "{report}");
    let _ = std::fs::remove_dir_all(dir);
}

fn outpoint_str_of(txid: [u8; 32], index: u32) -> String {
    crate::common::outpoint_str(&txid, index)
}

/// A covenant-spent input's KAS is the node's word, which no signature covers. A node that reports less on the
/// custody than the indexer's view would hide fee: the cancel is refused. The decoded transaction says how much KAS rests
/// on the node's word.
#[test]
fn a_node_that_underreports_an_unsigned_input_is_refused() {
    let f = fixture();
    let mut utxos: Vec<NodeUtxo> = f.utxos.iter().filter(|u| u.txid != [0x12; 32]).cloned().collect();
    let mut short = token_node_utxo(P, TOKEN, 0x12, 10 * SCALE, A1);
    short.amount = CARRIER - 1;
    utxos.push(short);
    let (url, _n) = mock::start(utxos);
    let o = opts(order::Op::Cancel, &url);
    let (status, reason) = why(prep(&o, &a1_view(&f, (0x11, 0)), 1));
    assert_eq!(status, "refused");
    assert!(reason.contains("no signature covers that amount"), "{reason}");
    // the honest node: built, and the screen names the unsigned inputs
    let (url, _n) = mock::start(f.utxos.clone());
    let c = prep(&opts(order::Op::Cancel, &url), &a1_view(&f, (0x11, 0)), 1).ok().expect("built");
    let units = crate::trade::show::Units::new();
    let d = crate::trade::show::decode(&c.built, &pk(1), &units);
    assert_eq!(d.unsigned_inputs, c.built.tx.inputs.len() - c.built.sign.len());
    assert!(crate::trade::show::lines(&d, &units, &c.built.tx.id).iter().any(|l| l.contains("no signature of yours covers")));
}

/// A cancel that would strand strays is refused by default; `--abandon-strays` builds it after naming each unit it
/// leaves behind for ever. `kob sweep` never moves a unit of exactly the custody's state, a twin included, and says
/// once that it stays with the order; the cancel takes it (finding R8FX2-2). A node that invents a twin cannot make the sweep take the custody.
#[test]
fn abandoning_strays_is_explicit_and_a_sweep_keeps_the_custody() {
    let f = fixture();
    let lying = view(A1, template(TemplateId::KobAsk).hash, any_json(&f.a1), (0x11, 0), CARRIER, Some(decoy_view(0x19)), vec![]);
    let mut utxos = f.utxos.clone();
    utxos.push(node_utxo(&decoy_state().spk_with(token_template(P)), 0x19, 0, CARRIER, Some(TOKEN)));
    let (url, _n) = mock::start(utxos);
    let o = opts(order::Op::Cancel, &url);
    assert_eq!(why(prep(&o, &lying, 1)).0, "refused");
    let c = prep(&order::Opts { abandon_strays: true, ..o.clone() }, &lying, 1).ok().expect("built");
    assert!(c.disclosure.contains("ABANDONED") && c.disclosure.contains(&outpoint_str_of([0x19; 32], 0)), "{}", c.disclosure);
    assert!(c.built.tx.inputs.iter().any(|i| i.transaction_id == [0x12; 32]), "the real custody returns");
    assert!(c.left.iter().any(|l| l["reason"].as_str().is_some_and(|r| r.contains("lost for ever"))), "{:?}", c.left);
    // a twin of the custody at the custody's own script: the sweep moves neither, and the cancel takes both
    let mut utxos = f.utxos.clone();
    utxos.push(token_node_utxo(P, TOKEN, 0x1a, 10 * SCALE, A1));
    let (url, _n) = mock::start(utxos);
    let bare = view(
        A1,
        template(TemplateId::KobAsk).hash,
        any_json(&f.a1),
        (0x11, 0),
        CARRIER,
        Some(tview(P, TOKEN, 0x12, 10 * SCALE, A1, false, true)),
        vec![],
    );
    let (status, reason) = why(prep(&opts(order::Op::Sweep, &url), &bare, 1));
    assert_eq!(status, "skipped");
    assert!(reason.contains("nothing to sweep") && reason.contains("stays with the order"), "{reason}");
    let c = prep(&opts(order::Op::Cancel, &url), &bare, 1).ok().expect("built");
    let spent: Vec<[u8; 32]> = c.built.tx.inputs.iter().map(|i| i.transaction_id).collect();
    assert!(spent.contains(&[0x1a; 32]) && spent.contains(&[0x12; 32]), "the cancel takes the custody and its twin: {spent:?}");
    // The hostile node (finding R8FX2-2): the view names no custody, and the node answers an invented unit first at the custody
    // script, then the real custody. The sweep still moves no unit of that state.
    let mut utxos = vec![token_node_utxo(P, TOKEN, 0x1b, 10 * SCALE, A1)];
    utxos.extend(f.utxos.iter().cloned());
    let (url, _n) = mock::start(utxos);
    let no_custody = view(A1, template(TemplateId::KobAsk).hash, any_json(&f.a1), (0x11, 0), CARRIER, None, vec![]);
    let (status, reason) = why(prep(&opts(order::Op::Sweep, &url), &no_custody, 1));
    assert_eq!(status, "skipped", "{reason}");
    assert!(reason.contains("stays with the order"), "{reason}");
}

/// An order whose custody the node shows nowhere is not cancelled by `kob recover --cancel`, and the refusal
/// suggests no override (there is none: a custody that exists but is hidden would be locked for ever) (finding R8FX2-3).
#[test]
fn recover_does_not_cancel_an_order_whose_custody_the_node_does_not_show() {
    let f = fixture();
    let utxos: Vec<NodeUtxo> = f.utxos.iter().filter(|u| u.txid != [0x12; 32]).cloned().collect();
    let (url, node) = mock::start(utxos);
    let dir = tmp("custodygone");
    let export = json!({"version": 2, "network": NET, "orders": [{"template_hash": to_hex(&template(TemplateId::KobAsk).hash),
        "state": hex_state(&f.a1), "covenant_id": to_hex(&A1), "extension_commitment": to_hex(&EXT)}]});
    let ef = write(&dir, "export.json", &export);
    let args = |extra: &str| {
        recover::parse_args(&v(&format!(
            "--from {} --node {url} --network {NET} --maker {} --cancel --key-file {} --out-dir {} {extra}",
            ef.display(),
            to_hex(&pk(1)),
            keyf(1),
            dir.join("out").display()
        )))
    };
    let report = recover::execute(&args("--dry-run").unwrap()).unwrap().0;
    assert_eq!(by_cov(&report, A1)["custody"]["status"], "missing", "{report}");
    let c = by_cov(&report, A1)["cancel"].to_string();
    assert!(c.contains("the node shows no custody of the state this order pins; nothing was built"), "{report}");
    assert!(!c.contains("--"), "no override is suggested: {c}");
    assert!(args("--custody-gone").is_err(), "the flag is gone");
    assert!(node.lock().unwrap().submitted.is_empty(), "a dry run sends nothing");
    let _ = std::fs::remove_dir_all(dir);
}

/// The CLI's own decode checks the custody rules, independent of the builder: a cancel that ends the order without
/// exactly its custody, and a sweep that keeps the order alive but spends a unit of exactly its custody's state, are caught
/// on the transaction itself; what the builders make passes.
#[test]
fn the_decode_checks_the_custody_rules_of_the_transaction() {
    use kob_protocol::tx::SigPlan;
    let f = fixture();
    let (url, _n) = mock::start(f.utxos.clone());
    let c = prep(&opts(order::Op::Cancel, &url), &a1_view(&f, (0x11, 0)), 1).ok().expect("built");
    assert!(crate::trade::show::custody_issues(&c.built).is_empty(), "{:?}", crate::trade::show::custody_issues(&c.built));
    // the custody input's state one unit short: the order ends without its custody
    let mut bad = c.built.clone();
    let at = bad.tx.inputs.iter().position(|i| i.transaction_id == [0x12; 32]).unwrap();
    if let SigPlan::TokenLeader { state, .. } | SigPlan::TokenDelegator { state, .. } = &mut bad.plans[at] {
        state.amount -= 1;
    }
    let issues = crate::trade::show::custody_issues(&bad);
    assert!(issues.iter().any(|m| m.contains("ends")), "{issues:?}");
    // a sweep whose stray is made exactly the custody's state: the order would live on without its custody
    let sw = prep(&opts(order::Op::Sweep, &url), &a1_view(&f, (0x11, 0)), 1).ok().expect("built");
    assert!(crate::trade::show::custody_issues(&sw.built).is_empty());
    let mut bad = sw.built.clone();
    let at = bad.plans.iter().position(|p| matches!(p, SigPlan::TokenLeader { .. })).unwrap();
    if let SigPlan::TokenLeader { state, .. } = &mut bad.plans[at] {
        state.amount = 10 * SCALE;
    }
    let issues = crate::trade::show::custody_issues(&bad);
    assert!(issues.iter().any(|m| m.contains("stays live")), "{issues:?}");
}

/// `kob recover --cancel` takes the custody twins within the token inputs of one transaction (8 for the 8/8
/// program, the custody included), as `kob cancel` does; with one twin more than that, the cancel still builds, passes
/// the engine and says how many are left (`twins_left`), instead of failing for every cancel of the order.
#[test]
fn recover_caps_custody_twins_at_the_programs_inputs() {
    let mut f = fixture();
    // 8 twins of A1's custody (exactly its state, owned by A1): with the custody that is 9 units, one over the 8 inputs
    for k in 0..8u8 {
        f.utxos.push(token_node_utxo(P, TOKEN, 0xd0 + k, 10 * SCALE, A1));
    }
    let (url, _node) = mock::start(f.utxos.clone());
    let dir = tmp("recovertwins");
    let (backup, export) = files(&f, &dir);
    let out = dir.join("signed");
    let a = recover::parse_args(&v(&format!(
        "--from {} --from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {} --out-dir {}",
        backup.display(),
        export.display(),
        to_hex(&pk(1)),
        keyf(1),
        out.display()
    )))
    .unwrap();
    let (report, _) = recover::execute(&a).unwrap();
    let c = &by_cov(&report, A1)["cancel"];
    assert_eq!(c["status"], "signed", "{c}");
    assert_eq!(c["twins_left"], 1, "{c}");
    let s = signed_from(c["file"].as_str().unwrap());
    let token_inputs = s.tx.inputs.iter().filter(|i| i.utxo.covenant_id == Some(TOKEN)).count();
    assert_eq!(token_inputs, 8, "the custody and 7 twins");
}

/// The `kob recover` documents the tools read, for the shapes fixture (`trade::tests_e2e::cli_json_shapes`): the
/// report, one order entry, and one cancel result (a dry run).
pub(crate) fn recover_shape_docs() -> Value {
    let f = fixture();
    let (url, _node) = mock::start(f.utxos.clone());
    let dir = tmp("recovershapes");
    let (backup, export) = files(&f, &dir);
    let out = dir.join("signed");
    let a = recover::parse_args(&v(&format!(
        "--from {} --from {} --node {url} --network {NET} --maker {} --cancel --dry-run --key-file {} --out-dir {}",
        backup.display(),
        export.display(),
        to_hex(&pk(1)),
        keyf(1),
        out.display()
    )))
    .unwrap();
    let (report, _) = recover::execute(&a).unwrap();
    json!({"recover_report": report, "recover_entry": by_cov(&report, A1), "recover_cancel": by_cov(&report, A1)["cancel"]})
}
