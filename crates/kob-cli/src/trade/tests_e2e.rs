//! The trading commands end to end against a mock wRPC node and a mock indexer, with no network.
//!
//! Every command parses its arguments, reads the node and the indexer, plans, shows, signs with
//! `--yes`, validates in the script engine, writes the signed transaction and submits it. Each
//! written transaction is validated again here from the file. What it does is checked against the
//! command: custody, payments, the covenant id of the order and amend records.
//!
//! The fixture is the reference 3/3 token (covenant 70..70, extension ee..ee, 3 decimals, so
//! `1TST` is 1000 base units), a maker with key 11..11 and a taker with key 22..22. Each has 1 000
//! KAS and 100 or 50 tokens. The DAA score is 1 000 000.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kaspa_consensus_core::tx::ScriptPublicKey;
use kob_protocol::artifacts::{template, token_template, TemplateId};
use kob_protocol::json::to_hex;
use kob_protocol::payload::{decode, recover_orders, Record};
use kob_protocol::script::p2pk_spk;
use kob_protocol::state::{AnyState, AskState, BidState, TokenState};
use kob_protocol::tx::{pubkey_of, spk_to_string, SignedTx};
use kob_protocol::verify::validate_signed;
use serde_json::{json, Value};

use crate::common::{address_of, spk_bytes};
use crate::trade::http::mock::{self as idx, MockIndexer};
use crate::wrpc::{mock, NodeUtxo};

const NET: &str = "testnet-10";
const KAS: u64 = 100_000_000;
const TOKEN: [u8; 32] = [0x70; 32];
const EXT: [u8; 32] = [0xee; 32];
const P: TemplateId = TemplateId::Kcc20Ref;
const SCALE: i64 = 1000;
/// `TOKEN` as hex, the pin of `kob take --token`.
const TOKEN_HEX: &str = "7070707070707070707070707070707070707070707070707070707070707070";

fn pk(n: u8) -> [u8; 32] {
    pubkey_of(&[n; 32]).unwrap()
}

fn node_utxo(spk: &ScriptPublicKey, tag: u8, index: u32, amount: u64, cov: Option<[u8; 32]>) -> NodeUtxo {
    NodeUtxo {
        address: Some(address_of(spk, NET).unwrap()),
        txid: [tag; 32],
        index,
        amount,
        spk: spk_bytes(spk),
        daa: 990_000,
        coinbase: false,
        covenant_id: cov,
    }
}

fn user_token(owner: [u8; 32], amount: i64) -> TokenState {
    TokenState::user(P.family(), amount, owner, EXT)
}

fn token_spk(st: &TokenState) -> ScriptPublicKey {
    st.spk_with(token_template(P))
}

fn token_item(tag: u8, st: &TokenState) -> Value {
    json!({"txid": to_hex(&[tag; 32]), "index": 0, "token": to_hex(&TOKEN), "owner": to_hex(&st.owner()), "amount": st.amount().to_string(),
           "value": (10 * KAS).to_string(), "role": "owned", "created_daa": 990_000, "spent": false, "state": st, "program": P.name()})
}

fn tok_fields() -> ([u8; 32], i64, i64) {
    let t = token_template(P);
    (t.hash, t.prefix.len() as i64, t.suffix.len() as i64)
}

fn rtip() -> i64 {
    kob_protocol::defaults::tips(P).unwrap().refund_tip as i64
}

fn ask(maker: [u8; 32], amount: i64, expiry: i64) -> AskState {
    let (h, p, s) = tok_fields();
    AskState {
        maker,
        token_cov_id: TOKEN,
        token_tpl_hash: h,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        scale: SCALE,
        min_fill: SCALE,
        price: 300_000_000,
        tip: 0,
        tif: 0,
        active_from: 0,
        expiry_daa: expiry,
        refund_tip: rtip(),
        interval: 0,
        max_fill: 0,
        slope: 0,
        price_end: 0,
        decay_step: 1,
        amount_left: amount,
        extension_commitment: EXT,
    }
}

fn bid(maker: [u8; 32]) -> BidState {
    let (h, p, s) = tok_fields();
    BidState {
        maker,
        token_cov_id: TOKEN,
        token_tpl_hash: h,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        extension_commitment: EXT,
        scale: SCALE,
        min_fill: SCALE,
        price: 200_000_000,
        tip: 0,
        tif: 0,
        active_from: 0,
        expiry_daa: 1_000_000 + 77_000_000,
        refund_tip: rtip(),
        reserve: 0,
        delivery_carrier: 2 * KAS as i64,
        interval: 0,
        max_fill: 0,
        slope: 0,
        price_end: 0,
        decay_step: 1,
        mode: 0,
        recv_threshold: 0,
        topup_tip: 0,
        bought: 0,
    }
}

/// A live order on the node and its indexer view.
///
/// The order UTXO has tag `tag`, and its custody has `tag + 1`.
fn live(state: &AnyState, cov: [u8; 32], tag: u8, value: u64, utxos: &mut Vec<NodeUtxo>) -> Value {
    utxos.push(node_utxo(&state.spk(), tag, 0, value, Some(cov)));
    let mut v = json!({
        "covenant_id": to_hex(&cov), "template_hash": to_hex(&template(state.template_id()).hash), "status": "open", "state_known": true,
        "state": state, "current": {"txid": to_hex(&[tag; 32]), "index": 0, "value": value.to_string()}, "current_daa": 990_000,
        "extension_commitment": to_hex(&EXT), "strays": [],
    });
    if let Some(b) = state.bought_custody() {
        let c = TokenState::custody(P.family(), b, cov, EXT);
        utxos.push(node_utxo(&token_spk(&c), tag + 2, 0, 2 * KAS, Some(TOKEN)));
        let mut t = token_item(tag + 2, &c);
        t["role"] = json!("bought");
        t["value"] = json!((2 * KAS).to_string());
        v["bought_custody"] = json!({"expected_amount": b.to_string(), "utxo": t, "ok": true});
    }
    if let Some(a) = state.custody_amount().filter(|a| *a > 0) {
        let c = TokenState::custody(P.family(), a, cov, EXT);
        utxos.push(node_utxo(&token_spk(&c), tag + 1, 0, 2 * KAS, Some(TOKEN)));
        let mut t = token_item(tag + 1, &c);
        t["role"] = json!("custody");
        t["value"] = json!((2 * KAS).to_string());
        v["custody"] = json!({"utxo": t, "ok": true});
    }
    v
}

struct World {
    node: String,
    node_state: Arc<Mutex<mock::MockState>>,
    indexer: String,
    indexer_state: Arc<Mutex<MockIndexer>>,
    dir: PathBuf,
    /// The output files (and their bytes) that `fresh` already handed out.
    seen: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
}

fn world(name: &str, orders: &[(AnyState, [u8; 32], u8, u64)]) -> World {
    world_x(name, orders, |_, _| {})
}

/// A world with more on the node and the indexer. `extra` adds UTXOs and routes.
fn world_x(
    name: &str,
    orders: &[(AnyState, [u8; 32], u8, u64)],
    extra: impl FnOnce(&mut Vec<NodeUtxo>, &mut BTreeMap<String, Value>),
) -> World {
    let (maker, taker) = (pk(0x11), pk(0x22));
    let mut utxos = vec![
        node_utxo(&p2pk_spk(&maker), 0x01, 0, 1000 * KAS, None),
        node_utxo(&p2pk_spk(&taker), 0x02, 0, 1000 * KAS, None),
        node_utxo(&token_spk(&user_token(maker, 100 * SCALE)), 0x03, 0, 10 * KAS, Some(TOKEN)),
        node_utxo(&token_spk(&user_token(taker, 50 * SCALE)), 0x04, 0, 10 * KAS, Some(TOKEN)),
    ];
    let mut routes: BTreeMap<String, Value> = BTreeMap::new();
    routes.insert(
        "/v1/tokens".into(),
        json!({"tokens": [{"ticker": "TST", "covenant_id": to_hex(&TOKEN), "template_hash": to_hex(&token_template(P).hash),
                           "extension_commitment": to_hex(&EXT), "decimals": 3, "open_asks": 0, "open_bids": 0}]}),
    );
    for (who, tag, amount) in [(maker, 0x03u8, 100 * SCALE), (taker, 0x04, 50 * SCALE)] {
        routes.insert(
            format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(&who), to_hex(&TOKEN)),
            json!({"items": [token_item(tag, &user_token(who, amount))], "next_cursor": null}),
        );
        routes.insert(
            format!("/v1/orders?maker={}&token={}&status=active&limit=200", to_hex(&who), to_hex(&TOKEN)),
            json!({"items": [], "next_cursor": null}),
        );
    }
    routes.insert(
        format!("/v1/books/{}?depth=100&aggregate=false", to_hex(&TOKEN)),
        json!({"token": to_hex(&TOKEN), "aggregated": false, "asks": [], "bids": []}),
    );
    routes.insert(format!("/v1/trades/{}?limit=1", to_hex(&TOKEN)), json!({"items": [], "price_basis": "1000"}));
    for (st, cov, tag, value) in orders {
        let v = live(st, *cov, *tag, *value, &mut utxos);
        routes.insert(format!("/v1/orders/{}", to_hex(cov)), v);
    }
    extra(&mut utxos, &mut routes);
    let (node, node_state) = mock::start(utxos);
    let (indexer, indexer_state): (String, Arc<Mutex<MockIndexer>>) = idx::start(routes);
    let dir = std::env::temp_dir().join(format!("kob-cli-trade-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for n in [0x11u8, 0x22] {
        std::fs::write(dir.join(format!("key{n:02x}")), to_hex(&[n; 32])).unwrap();
    }
    World { node, node_state, indexer, indexer_state, dir, seen: Mutex::new(BTreeMap::new()) }
}

impl World {
    fn args(&self, key: u8, rest: &str) -> Vec<String> {
        let mut v: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
        v.extend(
            [
                "--network",
                NET,
                "--node",
                &self.node,
                "--indexer",
                &self.indexer,
                "--key-file",
                &self.dir.join(format!("key{key:02x}")).display().to_string(),
                "--out-dir",
                &self.dir.join("out").display().to_string(),
            ]
            .map(str::to_string),
        );
        v
    }
    /// The output file for `suffix` that no earlier call returned, or whose bytes changed since.
    ///
    /// Two files written within one clock tick have equal modification times, so the newest by time
    /// is not well defined; what the last command wrote is what is new. With none new, the newest.
    fn fresh(&self, suffix: &str) -> PathBuf {
        let dir = self.dir.join("out");
        let mut files: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.display().to_string().ends_with(suffix))
            .map(|p| {
                let b = std::fs::read(&p).unwrap();
                (p, b)
            })
            .collect();
        files.sort_by_key(|(p, _)| std::fs::metadata(p).unwrap().modified().unwrap());
        let mut seen = self.seen.lock().unwrap();
        let new: Vec<&(PathBuf, Vec<u8>)> = files.iter().filter(|(p, b)| seen.get(p) != Some(b)).collect();
        let (path, _) = new.last().copied().or(files.last()).unwrap_or_else(|| panic!("no {suffix} in {}", dir.display())).clone();
        for (p, b) in &files {
            seen.insert(p.clone(), b.clone());
        }
        path
    }
    fn submitted(&self) -> usize {
        self.node_state.lock().unwrap().submitted.len()
    }
    /// The codes of the findings in the newest file written for `suffix`.
    fn issue_codes(&self, suffix: &str) -> Vec<String> {
        let path = &self.fresh(suffix);
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        doc["info"]["issues"].as_array().unwrap().iter().map(|i| i["code"].as_str().unwrap().to_string()).collect()
    }
    /// The newest signed transaction written for `suffix`, validated again in the engine.
    fn signed(&self, suffix: &str) -> SignedTx {
        let path = &self.fresh(suffix);
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(doc["submit_request"]["method"], "submitTransaction");
        let s: SignedTx = serde_json::from_value(doc["signed"].clone()).unwrap();
        validate_signed(&s).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        s
    }
}

fn paid_to(s: &SignedTx, key: &[u8; 32]) -> u64 {
    let spk = spk_to_string(&p2pk_spk(key));
    s.tx.outputs.iter().filter(|o| o.script_public_key == spk && o.covenant.is_none()).map(|o| o.value).sum()
}

fn spent_from(s: &SignedTx, key: &[u8; 32]) -> u64 {
    let spk = spk_to_string(&p2pk_spk(key));
    s.tx.inputs.iter().filter(|i| i.utxo.script_public_key == spk).map(|i| i.utxo.amount).sum()
}

fn run(f: fn(&[String]) -> i32, args: Vec<String>) -> i32 {
    f(&args)
}

#[test]
fn place_signs_only_with_yes_and_matches_the_planner() {
    let w = world("place", &[]);
    let place = crate::trade::place::run;
    let base = "limit --token TST --decimals 3 --side sell --amount 10TST --price 3KAS";
    // A bare number has no unit, a key on the command line is refused, and without --yes and
    // without a terminal nothing is signed.
    assert_eq!(run(place, w.args(0x11, "limit --token TST --decimals 3 --side sell --amount 10 --price 3KAS --yes")), 2);
    let mut leak = w.args(0x11, &format!("{base} --yes"));
    leak.extend(["--key".into(), "11".repeat(32)]);
    assert_eq!(run(place, leak), 2);
    assert_eq!(run(place, w.args(0x11, base)), 1);
    assert_eq!(run(place, w.args(0x11, &format!("{base} --dry-run"))), 0);
    assert_eq!(w.submitted(), 0);
    assert!(!w.dir.join("out").exists(), "nothing written before signing");
    // Signed and submitted.
    assert_eq!(run(place, w.args(0x11, &format!("{base} --yes"))), 0);
    assert_eq!(w.submitted(), 1);
    let s = w.signed(".place.json");
    let rec = recover_orders(&s.tx).unwrap();
    let AnyState::KobAsk(a) = &rec[0].order else { panic!("{:?}", rec[0].order) };
    // The defaults of the wallet: 1 KAS carriers, a minimum fill worth 10 KAS at the limit, 90
    // days, and the refund tip of the program.
    assert_eq!(
        (a.maker, a.price, a.amount_left, a.min_fill, a.tip, a.refund_tip),
        (pk(0x11), 300_000_000, 10 * SCALE, 3334, 0, rtip())
    );
    assert_eq!(a.expiry_daa, 1_000_000 + 77_760_000);
    assert_eq!((rec[0].value, rec[0].custody.as_ref().unwrap().value), (KAS, KAS));
    assert_eq!(rec[0].custody.as_ref().unwrap().state.amount(), 10 * SCALE);
    // A buy, a stop-market sell, an IFD buy-first, and a market order against an empty book, which
    // is refused for lack of liquidity.
    assert_eq!(
        run(place, w.args(0x11, "limit --token TST --decimals 3 --side buy --amount 5TST --price 2KAS --tip 0.001KAS --yes")),
        0
    );
    let s = w.signed(".place.json");
    let AnyState::KobBid(b) = &recover_orders(&s.tx).unwrap()[0].order else { panic!() };
    assert_eq!((b.price, b.tip, b.delivery_carrier, b.min_fill), (200_000_000, 100_000, KAS as i64, 5000));
    assert_eq!(run(place, w.args(0x11, "stop-market --token TST --decimals 3 --side sell --amount 4TST --stop 2.5KAS --yes")), 0);
    let s = w.signed(".place.json");
    assert!(
        matches!(recover_orders(&s.tx).unwrap()[0].order, AnyState::KobCondAsk(ref c) if c.stop_price == 250_000_000 && c.slip_bps == 300)
    );
    assert_eq!(
        run(place, w.args(0x11, "ifd --token TST --decimals 3 --side buy --amount 8TST --price 2KAS --take-profit 2.5KAS --yes")),
        0
    );
    let s = w.signed(".place.json");
    assert!(matches!(recover_orders(&s.tx).unwrap()[0].order, AnyState::KobIfdBid(_)));
    assert_eq!(run(place, w.args(0x11, "market --token TST --decimals 3 --side buy --amount 1TST --yes")), 1);
    // A carrier below the covenant minimum, and an option of another kind.
    assert_eq!(run(place, w.args(0x11, &format!("{base} --carrier 0.05KAS --yes"))), 1);
    assert_eq!(run(place, w.args(0x11, &format!("{base} --stop 1KAS --yes"))), 2);
    assert_eq!(w.submitted(), 4);
}

#[test]
fn place_every_new_kind() {
    let w = world("kinds", &[]);
    let place = crate::trade::place::run;
    let order = |suffix: &str| recover_orders(&w.signed(suffix).tx).unwrap()[0].order.clone();
    // TWAP, which implies a sell, and DCA, which implies a buy: the interval and the slice are in
    // the state.
    assert_eq!(
        run(place, w.args(0x11, "twap --token TST --decimals 3 --amount 10TST --slice 2TST --interval 60s --price 3KAS --yes")),
        0
    );
    let AnyState::KobAsk(a) = order(".place.json") else { panic!() };
    assert_eq!((a.interval, a.max_fill, a.amount_left), (600, 2 * SCALE, 10 * SCALE));
    assert_eq!(
        run(place, w.args(0x11, "dca --token TST --decimals 3 --amount 4TST --slice 1TST --interval 600daa --price 2KAS --yes")),
        0
    );
    let AnyState::KobBid(b) = order(".place.json") else { panic!() };
    assert_eq!((b.interval, b.max_fill), (600, SCALE));
    // A Dutch decay, a streaming buy from the displayed price, a trailing stop, and a repeat IFD
    // with a stop entry.
    assert_eq!(
        run(
            place,
            w.args(
                0x11,
                "dutch --token TST --decimals 3 --side sell --amount 2TST --price 3KAS --price-end 2KAS --duration 10m --yes"
            )
        ),
        0
    );
    let AnyState::KobAsk(a) = order(".place.json") else { panic!() };
    assert_eq!((a.price, a.price_end, a.active_from), (300_000_000, 200_000_000, 1_000_030));
    assert_eq!(
        run(
            place,
            w.args(0x11, "streaming --token TST --decimals 3 --side buy --amount 1TST --displayed-price 2.5KAS --tolerance 1% --yes")
        ),
        0
    );
    let AnyState::KobBid(b) = order(".place.json") else { panic!() };
    assert_eq!((b.price, b.price_end, b.tif), (250_000_000, 252_500_000, 1));
    assert_eq!(
        run(
            place,
            w.args(
                0x11,
                "trailing-stop --token TST --decimals 3 --side sell --amount 3TST --stop 2KAS --trail-step 0.01KAS --trail-gap 0.05KAS --yes"
            )
        ),
        0
    );
    let AnyState::KobCondAsk(c) = order(".place.json") else { panic!() };
    assert_eq!((c.stop_price, c.trail_step, c.trail_gap, c.trail_wait), (200_000_000, 1_000_000, 5_000_000, 6_000));
    assert_eq!(
        run(
            place,
            w.args(0x11, "repeat-ifd --token TST --decimals 3 --side buy --amount 4TST --price 2KAS --entry-stop 1.9KAS --take-profit 2.5KAS --repeat-count 3 --yes")
        ),
        0
    );
    let AnyState::KobIfdBid(e) = order(".place.json") else { panic!() };
    assert_eq!((e.rpt_amount, e.entry_stop), (1 + 3 * 4 * SCALE, 190_000_000));
    assert_eq!(w.submitted(), 6);
    // Refused before anything is read: a side against the kind, a half trailing stop, and an
    // option of another kind.
    assert_eq!(
        run(
            place,
            w.args(0x11, "twap --token TST --decimals 3 --side buy --amount 1TST --slice 1TST --interval 60s --price 3KAS --yes")
        ),
        2
    );
    assert_eq!(
        run(
            place,
            w.args(0x11, "trailing-stop --token TST --decimals 3 --side sell --amount 1TST --stop 2KAS --trail-step 0.01KAS --yes")
        ),
        2
    );
    assert_eq!(
        run(
            place,
            w.args(0x11, "dutch --token TST --decimals 3 --side sell --amount 1TST --price 3KAS --price-end 2KAS --duration 1m --slice 1TST --yes")
        ),
        2
    );
    // Close against an empty book has no bids to sell into.
    assert_eq!(run(place, w.args(0x11, "close --token TST --decimals 3 --yes")), 1);
    assert_eq!(w.submitted(), 6);
}

#[test]
fn replace_amends_in_place_or_cancel_replaces() {
    let maker = pk(0x11);
    let cov = [0xa1; 32];
    let order = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let w = world("replace", &[(order.clone(), cov, 0x10, 2 * KAS)]);
    let replace = crate::trade::actions::run_replace;
    // A new price is amended in place. The covenant id continues, with an AMEND record.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --price 3.1KAS --yes", to_hex(&cov)))), 0);
    let s = w.signed(".replace.json");
    assert_eq!(s.tx.outputs[0].covenant.as_ref().map(|c| c.covenant_id), Some(cov));
    // The plan names the order as checked on the node and its replacement (the MCP's band and caps
    // read both).
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(w.fresh(".replace.json")).unwrap()).unwrap();
    let plan = &doc["info"]["plan"];
    assert_eq!((plan["current"]["kind"].as_str(), plan["current"]["state"]["price"].as_str()), (Some("KobAsk"), Some("300000000")));
    assert_eq!(plan["replacement"]["state"]["price"].as_str(), Some("310000000"));
    let p = decode(&s.tx.payload).unwrap().unwrap();
    assert!(p.records.iter().any(|r| matches!(r, Record::Amend { .. })), "{:?}", p.records);
    // A larger amount is a cancel-replace with a top-up from the free tokens of the maker. The new
    // order has 15 tokens.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --amount 15TST --renew --yes", to_hex(&cov)))), 0);
    let s = w.signed(".replace.json");
    let rec = recover_orders(&s.tx).unwrap();
    let AnyState::KobAsk(a) = &rec[0].order else { panic!() };
    assert_eq!((a.amount_left, a.expiry_daa, a.price), (15 * SCALE, 1_000_000 + 77_760_000, 300_000_000));
    assert_eq!(rec[0].custody.as_ref().unwrap().state.amount(), 15 * SCALE);
    // Another key cannot amend it, and a bid cannot take --amount.
    assert_eq!(run(replace, w.args(0x22, &format!("{} --price 3.1KAS --yes", to_hex(&cov)))), 1);
    assert_eq!(w.submitted(), 2);
}

/// `kob place` and `kob replace` warn about an order worth less than the minimum order value, the
/// indexer's from `/v1/health` or else the default 1 KAS. The order is still signed.
#[test]
fn an_order_below_the_minimum_order_value_is_signed_with_a_warning() {
    const CODE: &str = "ORDER_VALUE_BELOW_MINIMUM";
    let place = crate::trade::place::run;
    // No health report: the default 1 KAS. 1 token at 0.9 KAS warns, 1 token at 1 KAS does not.
    let w = world("min-value-default", &[]);
    assert_eq!(run(place, w.args(0x11, "limit --token TST --decimals 3 --side sell --amount 1TST --price 0.9KAS --yes")), 0);
    assert!(w.issue_codes(".place.json").iter().any(|c| c == CODE));
    assert_eq!(run(place, w.args(0x11, "limit --token TST --decimals 3 --side sell --amount 1TST --price 1KAS --yes")), 0);
    assert!(!w.issue_codes(".place.json").iter().any(|c| c == CODE));
    assert_eq!(w.submitted(), 2);
    // The indexer reports 0.5 KAS: 1 token at 0.9 KAS is listed.
    let cov = [0xa1; 32];
    let order = AnyState::KobAsk(ask(pk(0x11), 10 * SCALE, 1_000_000 + 77_000_000));
    let w = world_x("min-value-indexer", &[(order, cov, 0x10, 2 * KAS)], |_, routes| {
        routes.insert("/v1/health".into(), json!({"state": "following", "min_order_value_sompi": "50000000"}));
    });
    assert_eq!(run(place, w.args(0x11, "limit --token TST --decimals 3 --side sell --amount 1TST --price 0.9KAS --yes")), 0);
    assert!(!w.issue_codes(".place.json").iter().any(|c| c == CODE));
    // An amend of the 10-token ask to 0.04 KAS makes it worth 0.4 KAS, under the indexer's 0.5 KAS.
    let replace = crate::trade::actions::run_replace;
    assert_eq!(run(replace, w.args(0x11, &format!("{} --price 0.04KAS --yes", to_hex(&cov)))), 0);
    assert!(w.issue_codes(".replace.json").iter().any(|c| c == CODE));
    assert_eq!(w.submitted(), 2);
}

/// `kob replace --gtd`: a new expiry, amended in place, within now..now + 90 days.
///
/// The DAA score is 1 000 000. A bad time is refused before anything is signed.
#[test]
fn replace_gtd_sets_a_new_expiry_in_place() {
    let maker = pk(0x11);
    let (a, b) = ([0xa1; 32], [0xb1; 32]);
    let ask_state = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let bid_state = bid(maker);
    let bid_value = bid_state.escrow(10 * SCALE, 3).unwrap() as u64;
    let w = world("replace-gtd", &[(ask_state, a, 0x10, 2 * KAS), (AnyState::KobBid(bid_state), b, 0x20, bid_value)]);
    let replace = crate::trade::actions::run_replace;
    let plan = || -> Value {
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(w.fresh(".replace.json")).unwrap()).unwrap();
        doc["info"]["plan"].clone()
    };
    let expiry_of = |p: &Value| p["replacement"]["state"]["expiryDaa"].as_str().unwrap().parse::<i64>().unwrap();
    // --gtd alone amends the ask in place: same covenant id, the price kept, a 1-hour expiry.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --gtd daa:1036000 --yes", to_hex(&a)))), 0);
    let s = w.signed(".replace.json");
    assert_eq!(s.tx.outputs[0].covenant.as_ref().map(|c| c.covenant_id), Some(a));
    let p = plan();
    assert_eq!(p["inPlace"], true);
    assert_eq!((expiry_of(&p), p["replacement"]["state"]["price"].as_str()), (1_036_000, Some("300000000")));
    assert!(decode(&s.tx.payload).unwrap().unwrap().records.iter().any(|r| matches!(r, Record::Amend { .. })));
    // With a new price, as a market maker's reprice: the bid in place, with both changes.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --price 2.1KAS --gtd daa:1072000 --yes", to_hex(&b)))), 0);
    let s = w.signed(".replace.json");
    assert_eq!(s.tx.outputs[0].covenant.as_ref().map(|c| c.covenant_id), Some(b));
    let p = plan();
    assert_eq!(p["inPlace"], true);
    assert_eq!((expiry_of(&p), p["replacement"]["state"]["price"].as_str()), (1_072_000, Some("210000000")));
    // A UTC time one hour ahead: at most 36 000 DAA from now at 10 DAA/s (the end is never later).
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let at = super::units::fmt_utc(now + 3600);
    let at = format!("{}T{}Z", &at[..10], &at[11..19]);
    assert_eq!(run(replace, w.args(0x11, &format!("{} --gtd {at} --yes", to_hex(&a)))), 0);
    let e = expiry_of(&plan());
    assert!((1_035_900..=1_036_000).contains(&e), "{e}");
    assert_eq!(w.submitted(), 3);
    // Refused: now or the past (a DAA score or a UTC time), past 90 days, with --renew, unparsable.
    for (args, code) in [
        ("--gtd daa:1000000", 1),
        ("--gtd daa:999000", 1),
        ("--gtd 2020-01-01T00:00Z", 1),
        ("--gtd daa:78760001", 1),
        ("--gtd daa:1036000 --renew", 2),
        ("--gtd tomorrow", 2),
    ] {
        assert_eq!(run(replace, w.args(0x11, &format!("{} {args} --yes", to_hex(&a)))), code, "{args}");
    }
    // 90 days exactly is the last expiry taken.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --gtd daa:78760000 --yes", to_hex(&a)))), 0);
    assert_eq!(w.submitted(), 4);
}

/// The bounds of `--gtd` against now and the activation of the order.
#[test]
fn check_gtd_bounds() {
    use crate::trade::actions::check_gtd;
    let max = super::plan::MAX_IDLE_DAA;
    assert_eq!(check_gtd(1_000_001, 1_000_000, 0), Ok(1_000_001));
    assert_eq!(check_gtd(1_000_000 + max, 1_000_000, 0), Ok(1_000_000 + max));
    assert!(check_gtd(1_000_000, 1_000_000, 0).unwrap_err().contains("not in the future"));
    assert!(check_gtd(0, 1_000_000, 0).unwrap_err().contains("not in the future"));
    assert!(check_gtd(1_000_001 + max, 1_000_000, 0).unwrap_err().contains("90 days"));
    assert!(check_gtd(1_010_000, 1_000_000, 1_010_000).unwrap_err().contains("activation"));
    assert_eq!(check_gtd(1_010_001, 1_000_000, 1_010_000), Ok(1_010_001));
}

#[test]
fn cancel_take_and_refund() {
    let (maker, taker) = (pk(0x11), pk(0x22));
    let (a, b, e) = ([0xa1; 32], [0xb1; 32], [0xe1; 32]);
    let ask_state = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let bid_state = bid(maker);
    let bid_value = bid_state.escrow(10 * SCALE, 3).unwrap() as u64;
    // An order whose GTD ended before now is refunded by anyone.
    let expired = AnyState::KobAsk(ask(maker, 7 * SCALE, 999_000));
    let w =
        world("act", &[(ask_state, a, 0x10, 2 * KAS), (AnyState::KobBid(bid_state), b, 0x20, bid_value), (expired, e, 0x30, 2 * KAS)]);
    let actions = crate::trade::actions::run_take;
    // The taker buys 4 tokens from the ask. It pays 4 x 3 KAS to the maker and receives 4 tokens.
    assert_eq!(run(actions, w.args(0x22, &format!("{} --amount 4TST --max-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a)))), 0);
    let s = w.signed(".take.json");
    assert_eq!(paid_to(&s, &maker), 12 * KAS);
    assert!(spent_from(&s, &taker) > 12 * KAS);
    // The taker sells 2 tokens into the bid and receives about 2 x 2 KAS.
    assert_eq!(run(actions, w.args(0x22, &format!("{} --amount 2TST --min-price 2KAS --token {TOKEN_HEX} --yes", to_hex(&b)))), 0);
    let s = w.signed(".take.json");
    assert!(paid_to(&s, &taker) > 3 * KAS, "{}", paid_to(&s, &taker));
    // The maker cannot take its own order, and the protocol refuses a fill below the minimum fill.
    assert_eq!(run(actions, w.args(0x11, &format!("{} --amount 4TST --max-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a)))), 1);
    assert_eq!(run(actions, w.args(0x22, &format!("{} --amount 0.5TST --max-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a)))), 1);
    // An amount that does not read, with no unit, is a usage error with code 2, as in `place`.
    assert_eq!(run(actions, w.args(0x22, &format!("{} --amount 4 --max-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a)))), 2);
    assert_eq!(run(actions, w.args(0x22, &format!("not-an-id --amount 4TST --max-price 3KAS --token {TOKEN_HEX} --yes"))), 2);
    assert_eq!(
        run(actions, w.args(0x22, &format!("{} --max-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a)))),
        2,
        "--amount is required"
    );
    // The maker cancels the ask, and the custody and the KAS come back.
    assert_eq!(run(crate::trade::actions::run_cancel, w.args(0x11, &to_hex(&a))), 1, "no --yes: refused");
    assert_eq!(run(crate::trade::actions::run_cancel, w.args(0x11, &format!("{} --yes", to_hex(&a)))), 0);
    let s = w.signed(".cancel.json");
    assert!(paid_to(&s, &maker) > KAS);
    // The taker refunds the expired order and keeps the refund tip less the fee. The live ask is
    // not refundable yet.
    assert_eq!(run(crate::trade::actions::run_refund, w.args(0x22, &format!("{} --yes", to_hex(&a)))), 1);
    assert_eq!(run(crate::trade::actions::run_refund, w.args(0x22, &format!("{} --yes", to_hex(&e)))), 0);
    let s = w.signed(".refund.json");
    let earned = paid_to(&s, &taker) as i128 - spent_from(&s, &taker) as i128;
    assert!(earned > 0 && earned < rtip() as i128, "{earned}");
    // The custody and the KAS of the order less the tip go back to the maker on one token output.
    let back = spk_to_string(&token_spk(&user_token(maker, 7 * SCALE)));
    assert!(s.tx.outputs.iter().any(|o| o.script_public_key == back && o.value > 3 * KAS), "the custody back to the maker");
    assert_eq!(w.submitted(), 4);
}

/// Puts `state` on the node and the indexer in place of the order `cov` (tag `tag`), as an amend
/// or a new order does between the taker's decision and the signature.
fn swap_order(w: &World, state: &AnyState, cov: [u8; 32], tag: u8, value: u64) {
    let mut utxos = vec![];
    let v = live(state, cov, tag, value, &mut utxos);
    let mut node = w.node_state.lock().unwrap();
    node.utxos.retain(|u| u.txid != [tag; 32] && u.txid != [tag + 1; 32]);
    node.utxos.extend(utxos);
    w.indexer_state.lock().unwrap().routes.insert(format!("/v1/orders/{}", to_hex(&cov)), v);
}

#[test]
fn take_refuses_a_price_worse_than_its_bound_before_signing() {
    let maker = pk(0x11);
    let (a, b, d) = ([0xa1; 32], [0xb1; 32], [0xd1; 32]);
    let ask_state = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let bid_state = bid(maker);
    let bid_value = bid_state.escrow(10 * SCALE, 3).unwrap() as u64;
    // A Dutch ask from 4 KAS at DAA 999 000, 0.001 KAS lower every DAA, down to 2 KAS: 3.01 KAS
    // at the lock time an honest node gives (1 000 000 - 10).
    let dutch = AnyState::KobAsk(AskState {
        active_from: 999_000,
        slope: 100_000,
        price_end: 200_000_000,
        price: 400_000_000,
        ..ask(maker, 10 * SCALE, 1_000_000 + 77_000_000)
    });
    let w = world(
        "take-bound",
        &[(ask_state, a, 0x10, 2 * KAS), (AnyState::KobBid(bid_state), b, 0x20, bid_value), (dutch, d, 0x40, 2 * KAS)],
    );
    let take = crate::trade::actions::run_take;
    let t = |key: u8, rest: String| run(take, w.args(key, &rest));
    // --yes without a bound is a usage mistake, refused before the node is asked for anything.
    assert_eq!(t(0x22, format!("{} --amount 4TST --token {TOKEN_HEX} --yes", to_hex(&a))), 2);
    // Both bounds, or the bound of the other side, are usage mistakes too.
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3KAS --min-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a))), 2);
    assert_eq!(t(0x22, format!("{} --amount 4TST --min-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a))), 2);
    assert_eq!(t(0x22, format!("{} --amount 2TST --max-price 2KAS --token {TOKEN_HEX} --yes", to_hex(&b))), 2);
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3 --token {TOKEN_HEX} --yes", to_hex(&a))), 2, "the price needs a unit");
    assert_eq!(w.submitted(), 0);
    // --yes without a token pin is a usage mistake too, and a pin of another token is refused.
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3KAS --yes", to_hex(&a))), 2);
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3KAS --token 70 --yes", to_hex(&a))), 2);
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3KAS --token {} --yes", to_hex(&a), to_hex(&[0x71; 32]))), 1);
    assert_eq!(w.submitted(), 0);
    // A price over the bound is refused (exit 1) and nothing is signed or written.
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 2.99KAS --token {TOKEN_HEX} --yes", to_hex(&a))), 1);
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 2.99KAS --dry-run", to_hex(&a))), 1);
    assert_eq!(w.submitted(), 0);
    assert!(!w.dir.join("out").exists(), "nothing written before signing");
    // The sell side mirror: a bid at 2 KAS is refused below a 2.01 KAS minimum.
    assert_eq!(t(0x22, format!("{} --amount 2TST --min-price 2.01KAS --token {TOKEN_HEX} --yes", to_hex(&b))), 1);
    assert_eq!(w.submitted(), 0);
    // The Dutch ask at its price at the lock time, 3.01 KAS, is within a 3.05 KAS bound (dry run).
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3.05KAS --dry-run", to_hex(&d))), 0);
    // A node that lags by 500 DAA signs an earlier lock time, at which the ask asks 3.51 KAS.
    w.node_state.lock().unwrap().daa = 999_500;
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3.05KAS --token {TOKEN_HEX} --yes", to_hex(&d))), 1);
    w.node_state.lock().unwrap().daa = 1_000_000;
    assert_eq!(w.submitted(), 0);
    // The maker raises the ask to 3.1 KAS after the taker saw 3 KAS: refused.
    let raised = AnyState::KobAsk(AskState { price: 310_000_000, ..ask(maker, 10 * SCALE, 1_000_000 + 77_000_000) });
    swap_order(&w, &raised, a, 0x10, 2 * KAS);
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a))), 1);
    assert_eq!(w.submitted(), 0);
    // Back at 3 KAS, exactly the bound: signed and submitted, paying 4 x 3 KAS.
    swap_order(&w, &AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000)), a, 0x10, 2 * KAS);
    assert_eq!(t(0x22, format!("{} --amount 4TST --max-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&a))), 0);
    assert_eq!(paid_to(&w.signed(".take.json"), &maker), 12 * KAS);
    // The bid at exactly its 2 KAS minimum is signed too.
    assert_eq!(t(0x22, format!("{} --amount 2TST --min-price 2KAS --token {TOKEN_HEX} --yes", to_hex(&b))), 0);
    assert_eq!(w.submitted(), 2);
}

#[test]
fn send_kas_and_tokens() {
    let w = world("send", &[]);
    let (maker, taker) = (pk(0x11), pk(0x22));
    let send = crate::trade::actions::run_send;
    let to = address_of(&p2pk_spk(&taker), NET).unwrap();
    assert_eq!(run(send, w.args(0x11, &format!("KAS {to} 2.5KAS --yes"))), 0);
    let s = w.signed(".json");
    assert_eq!(paid_to(&s, &taker), 250_000_000);
    // TST's decimals come from the indexer alone: a whole-token amount needs --decimals
    assert_eq!(run(send, w.args(0x11, &format!("TST {} 12.5TST --yes", to_hex(&taker)))), 1);
    assert_eq!(run(send, w.args(0x11, &format!("TST {} 12.5TST --decimals 2 --yes", to_hex(&taker)))), 1, "another scale");
    assert_eq!(w.submitted(), 1);
    assert_eq!(run(send, w.args(0x11, &format!("TST {} 12.5TST --decimals 3 --yes", to_hex(&taker)))), 0);
    let s = w.signed(".json");
    let spk = spk_to_string(&token_spk(&user_token(taker, 12_500)));
    assert!(s.tx.outputs.iter().any(|o| o.script_public_key == spk && o.value == KAS), "the recipient's token output");
    let change = spk_to_string(&token_spk(&user_token(maker, 87_500)));
    assert!(s.tx.outputs.iter().any(|o| o.script_public_key == change), "the token change");
    // A mainnet address on testnet, a bare amount, and more than held.
    let main = address_of(&p2pk_spk(&taker), "mainnet").unwrap();
    assert_eq!(run(send, w.args(0x11, &format!("KAS {main} 1KAS --yes"))), 1);
    assert_eq!(run(send, w.args(0x11, &format!("KAS {to} 1 --yes"))), 2, "an amount without a unit is a usage error");
    assert_eq!(run(send, w.args(0x11, &format!("TST {to} 101TST --decimals 3 --yes"))), 1);
    assert_eq!(run(send, w.args(0x11, &format!("TST {to} 12.5 --decimals 3 --yes"))), 2, "a token amount without a unit");
    assert_eq!(run(send, w.args(0x11, &format!("KAS {to} 1KAS --carrier 1 --yes"))), 1, "--carrier does not apply to KAS");
    assert_eq!(
        run(send, w.args(0x11, &format!("TST {to} 1TST --decimals 3 --carrier 0.01KAS --yes"))),
        2,
        "a carrier below the floor"
    );
    // an amount in base units reads without decimals
    assert_eq!(run(send, w.args(0x11, &format!("TST {to} 1000base --yes"))), 0);
    assert_eq!(w.submitted(), 3);
    let _ = Path::new(".");
}

/// The base-units exemption from `--decimals` is the literal `base` unit after digits, never a ticker that ends in
/// "base": `5XBASE` reads with the indexer's decimals, so it needs them confirmed.
#[test]
fn a_send_whose_ticker_ends_in_base_still_needs_decimals() {
    let w = world_x("send-xbase", &[], |_, routes| {
        routes.insert(
            "/v1/tokens".into(),
            json!({"tokens": [{"ticker": "XBASE", "covenant_id": to_hex(&TOKEN), "template_hash": to_hex(&token_template(P).hash),
                               "extension_commitment": to_hex(&EXT), "decimals": 3, "open_asks": 0, "open_bids": 0}]}),
        );
    });
    let send = crate::trade::actions::run_send;
    let to = to_hex(&pk(0x22));
    assert_eq!(run(send, w.args(0x11, &format!("XBASE {to} 5XBASE --yes"))), 1, "a whole-token amount, decimals unconfirmed");
    assert_eq!(run(send, w.args(0x11, &format!("XBASE {to} 5xbase --yes"))), 1);
    assert_eq!(w.submitted(), 0, "nothing signed");
    assert_eq!(run(send, w.args(0x11, &format!("XBASE {to} 5XBASE --decimals 3 --yes"))), 0);
    assert_eq!(run(send, w.args(0x11, &format!("XBASE {to} 1000base --yes"))), 0, "base units read without decimals");
    assert_eq!(w.submitted(), 2);
}

/// `kob send` of a token needs no `--indexer` when the record of this machine names the token.
///
/// The record holds the facts that `kob token create` kept, which are the decimals and the
/// symbol, and the own recorded outputs of the key, whose program the node proves. Without the
/// record the command refuses and says what is missing.
#[test]
fn send_a_token_without_an_indexer_from_the_local_record() {
    let w = world("sendnoindexer", &[]);
    let (maker, taker) = (pk(0x11), pk(0x22));
    let send = crate::trade::actions::run_send;
    let no_indexer = |mut a: Vec<String>| {
        let i = a.iter().position(|x| x == "--indexer").unwrap();
        a.drain(i..i + 2);
        a
    };
    let cmd = format!("{} {} 12.5TST --yes", to_hex(&TOKEN), to_hex(&taker));
    // Nothing is recorded, so the command is refused and the message names the missing indexer.
    assert_eq!(run(send, no_indexer(w.args(0x11, &cmd))), 1);
    assert_eq!(w.submitted(), 0);
    // The facts of the creation alone are not enough, because the node must also prove a token
    // output of the key.
    crate::recent::record_issued(NET, &TOKEN, &crate::recent::IssuedFacts { decimals: 3, symbol: "TST".into(), name: "Test".into() });
    assert_eq!(run(send, no_indexer(w.args(0x11, &cmd))), 1);
    assert_eq!(w.submitted(), 0);
    // With the recorded genesis output of the key, which the node holds, the transfer is built and
    // sent.
    crate::recent::record_outputs(NET, &maker, vec![(TOKEN, 0, user_token(maker, 100 * SCALE))], &to_hex(&[0x03; 32]));
    assert_eq!(run(send, no_indexer(w.args(0x11, &cmd))), 0);
    assert_eq!(w.submitted(), 1);
    let s = w.signed(".json");
    let spk = spk_to_string(&token_spk(&user_token(taker, 12_500)));
    assert!(s.tx.outputs.iter().any(|o| o.script_public_key == spk && o.value == KAS), "the recipient's token output");
    // A token that the record does not name is refused without an indexer.
    let other = format!("{} {} 1TST --yes", to_hex(&[0x72; 32]), to_hex(&taker));
    assert_eq!(run(send, no_indexer(w.args(0x11, &other))), 1);
    assert_eq!(w.submitted(), 1);
}

/// A node of another network than `--network` is refused before anything is signed.
///
/// A signature commits to no network, so a testnet-10 command against a mainnet node, such as a
/// mainnet `$KOB_NODE_WRPC` left set, would spend mainnet coins of the same key.
#[test]
fn a_node_of_another_network_is_refused_before_signing() {
    let w = world("othernet", &[]);
    w.node_state.lock().unwrap().network = "mainnet".into();
    let taker = pk(0x22);
    let to = address_of(&p2pk_spk(&taker), NET).unwrap();
    let place = crate::trade::place::run;
    assert_eq!(run(place, w.args(0x11, "limit --token TST --side sell --amount 10TST --price 3KAS --yes")), 1);
    assert_eq!(run(crate::trade::actions::run_send, w.args(0x11, &format!("KAS {to} 2.5KAS --yes"))), 1);
    assert_eq!(w.submitted(), 0);
    assert!(!w.dir.join("out").exists(), "nothing signed or written");
    // The network is checked before planning. A node of another network, whose UTXO set is
    // another, is refused for its network and not with a planning error such as "not enough KAS".
    // Nothing but its network is read from it.
    let saved = std::mem::take(&mut w.node_state.lock().unwrap().utxos);
    w.node_state.lock().unwrap().requests.clear();
    assert_eq!(run(place, w.args(0x11, "limit --token TST --side buy --amount 10TST --price 3KAS --yes")), 1);
    assert_eq!(run(crate::trade::actions::run_send, w.args(0x11, &format!("KAS {to} 2.5KAS --yes"))), 1);
    assert_eq!(run(crate::trade::merge::run, w.args(0x11, "TST --yes")), 1);
    let methods: Vec<String> = w.node_state.lock().unwrap().requests.iter().map(|r| r.0.clone()).collect();
    assert!(!methods.is_empty() && methods.iter().all(|m| m == "getBlockDagInfo"), "{methods:?}");
    w.node_state.lock().unwrap().utxos = saved;
    // The same node on the named network signs.
    w.node_state.lock().unwrap().network = "testnet-10".into();
    assert_eq!(run(crate::trade::actions::run_send, w.args(0x11, &format!("KAS {to} 2.5KAS --yes"))), 0);
    assert_eq!(w.submitted(), 1);
}

/// A KAS payment never pays a change that is not dust as network fee.
///
/// The payment is just above the dust bound, from a 1 KAS coin. With its change, the KIP-9
/// storage mass of the transaction exceeds the block limit. Without the change, 0.98 KAS would
/// go to the fee. So the payment is refused, and an ordinary payment from the same coin keeps its
/// change.
#[test]
fn a_kas_payment_never_pays_its_change_as_fee() {
    use kob_protocol::tx::{FeeOptions, KeyUtxo, Utxo, DUST_OUTPUT_MIN};
    let me = pk(0x11);
    let coin =
        KeyUtxo { utxo: Utxo { transaction_id: [1; 32], index: 0, amount: KAS, block_daa_score: 500, covenant_id: None }, pubkey: me };
    let to = p2pk_spk(&pk(0x22));
    let e = crate::trade::actions::kas_payment(std::slice::from_ref(&coin), DUST_OUTPUT_MIN + 100, &to, &me, &FeeOptions::default())
        .unwrap_err();
    assert!(e.contains("would otherwise be paid as network fee"), "{e}");
    let b = crate::trade::actions::kas_payment(std::slice::from_ref(&coin), KAS / 2, &to, &me, &FeeOptions::default()).unwrap();
    assert_eq!((b.tx.outputs.len(), b.fee.fee), (2, b.fee.min_fee));
    // A change below the dust bound still goes to the fee, because it could not be an output.
    let b = crate::trade::actions::kas_payment(&[coin], KAS - DUST_OUTPUT_MIN / 2, &to, &me, &FeeOptions::default()).unwrap();
    assert_eq!(b.tx.outputs.len(), 1);
    assert!(b.fee.fee < DUST_OUTPUT_MIN, "{}", b.fee.fee);
}

/// `--registry FILE` is validated for the network of the command.
///
/// A registry token that is not tradable there is refused for trading, and a send still goes,
/// with a warning. The token here is the fixture token, whose program is marked pending review,
/// so this build does not support it.
#[test]
fn a_registry_token_of_an_unsupported_program_is_not_traded() {
    let w = world("unsupported", &[]);
    let mut v: Value = serde_json::from_str(include_str!("../../../../registry/tokens.example.json")).unwrap();
    v["tokens"] = json!([{
        "ticker": "TST", "name": "Test token", "family": "kcc20", "covenant_id": to_hex(&TOKEN), "template_id": "kcc20-ref-3x3",
        "extension_commitment": to_hex(&EXT), "extension_class": "fixed-supply-standard", "decimals": 3, "verified": false,
    }]);
    for t in v["templates"].as_array_mut().unwrap().iter_mut().filter(|t| t["id"] == "kcc20-ref-3x3") {
        t["review_status"] = "pending-review".into();
    }
    let reg = w.dir.join("registry.json");
    std::fs::write(&reg, v.to_string()).unwrap();
    let with_reg = |key: u8, rest: &str| {
        let mut a = w.args(key, rest);
        a.extend(["--registry".to_string(), reg.display().to_string()]);
        a
    };
    let place = crate::trade::place::run;
    assert_eq!(run(place, with_reg(0x11, "limit --token TST --side sell --amount 10TST --price 3KAS --yes")), 1);
    assert_eq!(w.submitted(), 0);
    assert_eq!(run(crate::trade::actions::run_send, with_reg(0x11, &format!("TST {} 1TST --yes", to_hex(&pk(0x22))))), 0);
    assert_eq!(w.submitted(), 1);
    // A registry of another network is refused.
    v["network"] = "mainnet".into();
    std::fs::write(&reg, v.to_string()).unwrap();
    assert_eq!(run(place, with_reg(0x11, "limit --token TST --side sell --amount 10TST --price 3KAS --yes")), 1);
    assert_eq!(w.submitted(), 1);
}

/// An unlisted KCC-20 token whose extension commitment, as the indexer names it, differs from
/// the holdings of the wallet that the node checked.
///
/// A buy would pin the commitment of the indexer, so it is refused. With the commitment of the
/// holdings, it is placed. The commitment of the indexer is never taken alone. A wallet that
/// holds none of the token places with the commitment marked unchecked, as in the pre-sign row of
/// the web app. A wallet that holds the token places with the commitment marked checked.
#[test]
fn an_unlisted_token_commitment_must_match_the_wallets_holdings() {
    let w = world("extmismatch", &[]);
    let set_ext = |e: [u8; 32]| {
        let mut s = w.indexer_state.lock().unwrap();
        let t = s.routes.get_mut("/v1/tokens").unwrap();
        t["tokens"][0]["extension_commitment"] = json!(to_hex(&e));
    };
    set_ext([0xdd; 32]);
    let place = crate::trade::place::run;
    let buy = "limit --token TST --decimals 3 --side buy --amount 5TST --price 2KAS --yes";
    assert_eq!(run(place, w.args(0x11, buy)), 1);
    assert_eq!(w.submitted(), 0);
    set_ext(EXT);
    assert_eq!(run(place, w.args(0x11, buy)), 0);
    assert_eq!(w.submitted(), 1);
    let codes = w.issue_codes(".place.json");
    assert!(
        codes.iter().any(|c| c == "TOKEN_EXTENSION_CHECKED") && !codes.iter().any(|c| c == "TOKEN_EXTENSION_UNCHECKED"),
        "{codes:?}"
    );
    // A wallet without the token has nothing to compare the commitment of the indexer with.
    w.indexer_state.lock().unwrap().routes.insert(
        format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(&pk(0x22)), to_hex(&TOKEN)),
        json!({"items": [], "next_cursor": null}),
    );
    assert_eq!(run(place, w.args(0x22, buy)), 0);
    assert_eq!(w.submitted(), 2);
    let codes = w.issue_codes(".place.json");
    assert!(
        codes.iter().any(|c| c == "TOKEN_EXTENSION_UNCHECKED") && !codes.iter().any(|c| c == "TOKEN_EXTENSION_CHECKED"),
        "{codes:?}"
    );
    // An indexer that names no commitment. The book needs none, an order takes the one of the
    // holdings of the wallet that the node checked, and a wallet without the token has nothing to
    // take it from and is refused.
    w.indexer_state.lock().unwrap().routes.get_mut("/v1/tokens").unwrap()["tokens"][0]["extension_commitment"] = Value::Null;
    w.indexer_state.lock().unwrap().routes.insert(
        format!("/v1/books/{}?depth=20", to_hex(&TOKEN)),
        json!({"token": to_hex(&TOKEN), "aggregated": true, "asks": [], "bids": []}),
    );
    assert_eq!(run(crate::trade::views::run_book, w.args(0x11, "TST")), 0);
    assert_eq!(run(place, w.args(0x11, buy)), 0);
    assert_eq!(w.submitted(), 3);
    let codes = w.issue_codes(".place.json");
    assert!(codes.iter().any(|c| c == "TOKEN_EXTENSION_FROM_HOLDINGS"), "{codes:?}");
    let s = w.signed(".place.json");
    let AnyState::KobBid(b) = &recover_orders(&s.tx).unwrap()[0].order else { panic!() };
    assert_eq!(b.extension_commitment, EXT);
    assert_eq!(run(place, w.args(0x22, buy)), 1);
    assert_eq!(w.submitted(), 3);
}

/// A market sell starts at the best bid the node confirms; a bid that only the indexer lists is
/// left out of the book.
///
/// The node proves the listed bids exist, not that the indexer hides none, so the sell still needs
/// a floor price of the user's or `--ack-market-start` (finding E-M2). A start far below the last fill
/// needs the acknowledgement. The same holds for `close`.
///
/// TST's decimals come from the indexer alone, so every placement confirms them with `--decimals 3` (finding B2-M5).
#[test]
fn a_market_sell_starts_at_a_node_confirmed_bid() {
    let real = [0xb1; 32];
    let w = world("marketsell", &[(AnyState::KobBid(bid(pk(0x22))), real, 0x40, 100 * KAS)]);
    let book = |bids: Value| {
        w.indexer_state.lock().unwrap().routes.insert(
            format!("/v1/books/{}?depth=100&aggregate=false", to_hex(&TOKEN)),
            json!({"token": to_hex(&TOKEN), "aggregated": false, "asks": [], "bids": bids}),
        );
    };
    let row = |cov: [u8; 32], price: &str| json!({"covenant_id": to_hex(&cov), "price": price, "amount_left": "40000", "scale": 1000});
    let place = crate::trade::place::run;
    let sell = "market --token TST --side sell --amount 1TST --floor-price 1.9KAS --yes --decimals 3";
    // Only a phantom bid: nothing the node confirms, so there is no start to sell at.
    book(json!([row([0xb2; 32], "250000000")]));
    assert_eq!(run(place, w.args(0x11, sell)), 1);
    assert_eq!(w.submitted(), 0);
    // The phantom above the real bid is left out; the sell starts at the real 2 KAS. With no
    // bound of the user's, it is refused all the same: a hidden better bid would not show.
    book(json!([row([0xb2; 32], "250000000"), row(real, "200000000")]));
    assert_eq!(run(place, w.args(0x11, "market --token TST --side sell --amount 1TST --yes --decimals 3")), 1);
    assert_eq!(w.submitted(), 0);
    assert_eq!(run(place, w.args(0x11, sell)), 0);
    assert_eq!(w.submitted(), 1);
    let codes = w.issue_codes(".place.json");
    assert!(codes.iter().any(|c| c == "MARKET_START_FLOOR") && codes.iter().any(|c| c == "BOOK_ORDERS_DROPPED"), "{codes:?}");
    let AnyState::KobAsk(a) = &recover_orders(&w.signed(".place.json").tx).unwrap()[0].order else { panic!() };
    assert_eq!(a.price, 200_000_000);
    // A last fill at 3 KAS: a start 33 % below it waits for the acknowledgement or a floor.
    let fill = json!({"items": [{"price": "300000000"}], "price_basis": "1000"});
    w.indexer_state.lock().unwrap().routes.insert(format!("/v1/trades/{}?limit=1", to_hex(&TOKEN)), fill);
    assert_eq!(run(place, w.args(0x11, sell)), 1);
    assert_eq!(run(place, w.args(0x11, "close --token TST --amount 1TST --yes --decimals 3")), 1);
    assert_eq!(w.submitted(), 1);
    assert_eq!(run(place, w.args(0x11, &format!("{sell} --ack-market-start"))), 0);
    assert_eq!(w.submitted(), 2);
    assert!(w.issue_codes(".place.json").iter().any(|c| c == "MARKET_START_ACKNOWLEDGED"));
    // A floor names the bound of a sell only.
    assert_eq!(run(place, w.args(0x11, "market --token TST --side buy --amount 1TST --floor-price 2KAS --yes --decimals 3")), 1);
    assert_eq!(w.submitted(), 2);
}

/// A market buy starts at the best ask the node confirms: a cheaper phantom ask that only the
/// indexer lists is left out.
#[test]
fn a_market_buy_skips_a_phantom_ask() {
    let real = [0xa1; 32];
    let w = world("marketbuy", &[(AnyState::KobAsk(ask(pk(0x11), 5 * SCALE, 1_000_000 + 77_000_000)), real, 0x50, 2 * KAS)]);
    w.indexer_state.lock().unwrap().routes.insert(
        format!("/v1/books/{}?depth=100&aggregate=false", to_hex(&TOKEN)),
        json!({"token": to_hex(&TOKEN), "aggregated": false, "bids": [], "asks": [
            {"covenant_id": to_hex(&[0xa2; 32]), "price": "100000000", "amount_left": "5000", "scale": 1000},
            {"covenant_id": to_hex(&real), "price": "300000000", "amount_left": "5000", "scale": 1000}]}),
    );
    assert_eq!(run(crate::trade::place::run, w.args(0x22, "market --token TST --side buy --amount 1TST --yes --decimals 3")), 0);
    assert!(w.issue_codes(".place.json").iter().any(|c| c == "BOOK_ORDERS_DROPPED"));
    let AnyState::KobBid(b) = &recover_orders(&w.signed(".place.json").tx).unwrap()[0].order else { panic!() };
    assert_eq!(b.price, 300_000_000);
}

/// Decimals of an unlisted token that only the indexer names are checked against the scale of
/// its orders on the node: an indexer that says 5 where the orders use 10^3 is refused.
#[test]
fn indexer_decimals_that_the_orders_on_the_node_contradict_are_refused() {
    let real = [0xb1; 32];
    let w = world("decimals", &[(AnyState::KobBid(bid(pk(0x22))), real, 0x40, 100 * KAS)]);
    w.indexer_state.lock().unwrap().routes.insert(
        format!("/v1/books/{}?depth=100&aggregate=false", to_hex(&TOKEN)),
        json!({"token": to_hex(&TOKEN), "aggregated": false, "asks": [],
               "bids": [{"covenant_id": to_hex(&real), "price": "200000000", "amount_left": "40000", "scale": 1000}]}),
    );
    let place = crate::trade::place::run;
    let sell = "limit --token TST --side sell --amount 1TST --price 3KAS --yes";
    w.indexer_state.lock().unwrap().routes.get_mut("/v1/tokens").unwrap()["tokens"][0]["decimals"] = json!(5);
    assert_eq!(run(place, w.args(0x11, sell)), 1);
    assert_eq!(w.submitted(), 0);
    w.indexer_state.lock().unwrap().routes.get_mut("/v1/tokens").unwrap()["tokens"][0]["decimals"] = json!(3);
    // An order on the node at the indexer's scale does not confirm them on its own (its maker may be the indexer;
    // finding B2-M5)
    assert_eq!(run(place, w.args(0x11, sell)), 1);
    assert_eq!(w.submitted(), 0);
    assert_eq!(run(place, w.args(0x11, &format!("{sell} --decimals 3"))), 0);
    assert!(w.issue_codes(".place.json").iter().any(|c| c == "TOKEN_DECIMALS_CHECKED"));
    // Once the user confirms the indexer's decimals, orders at another scale (anyone can post them) only warn
    w.indexer_state.lock().unwrap().routes.get_mut("/v1/tokens").unwrap()["tokens"][0]["decimals"] = json!(5);
    let small = "limit --token TST --side sell --amount 0.1TST --price 3KAS --yes --decimals 5";
    assert_eq!(run(place, w.args(0x11, small)), 0);
    assert!(w.issue_codes(".place.json").iter().any(|c| c == "TOKEN_DECIMALS_OTHER_SCALE"));
    assert_eq!(w.submitted(), 2);
}

/// Decimals of an unlisted token that only the indexer names, with no order on the node to
/// confirm them, need `--decimals` with the same value: otherwise a limit price reads 10^k off.
#[test]
fn indexer_decimals_that_nothing_confirms_need_decimals() {
    let w = world("decimals-none", &[]);
    let place = crate::trade::place::run;
    let buy = "limit --token TST --side buy --amount 1TST --price 2KAS --yes";
    assert_eq!(run(place, w.args(0x11, buy)), 1);
    assert_eq!(run(place, w.args(0x11, &format!("{buy} --decimals 4"))), 1, "another scale than the indexer's");
    assert_eq!(w.submitted(), 0);
    assert_eq!(run(place, w.args(0x11, &format!("{buy} --decimals 3"))), 0);
    assert!(w.issue_codes(".place.json").iter().any(|c| c == "TOKEN_DECIMALS_UNCHECKED"));
    assert_eq!(w.submitted(), 1);
}

const TOKEN_B: [u8; 32] = [0x71; 32];
const PB: TemplateId = TemplateId::Kcc20Ref8x8;

fn tst() -> crate::trade::market::TokenMarket {
    crate::trade::market::TokenMarket::new(TOKEN, "TST", 3, P, Some(EXT), None).unwrap()
}
fn bbb() -> crate::trade::market::TokenMarket {
    crate::trade::market::TokenMarket::new(TOKEN_B, "BBB", 2, PB, Some(EXT), None).unwrap()
}

/// An order of the maker (key 11..11) as the planner places it, as its state and its value.
fn planned(intent: crate::trade::plan::Intent, pair: bool) -> (AnyState, u64) {
    use crate::trade::plan::*;
    use kob_protocol::tx::{KeyUtxo, TokenUtxo, Utxo};
    let (a, b) = (tst(), bbb());
    let utxo = |n: u8, amount: u64, cov| Utxo { transaction_id: [n; 32], index: 0, amount, block_daa_score: 500, covenant_id: cov };
    let env = Env {
        market: a.clone(),
        maker: pk(0x11),
        clock: Clock { daa: 1_000_000, unix: 1_790_694_000, rate_milli: 10_000, disputed: false },
        book: Book::default(),
        own: vec![],
        guards_unavailable: vec![],
        guards_acknowledged: false,
        last_fill: None,
        market_start_ack: true,
        book_verified: false,
        funding: vec![KeyUtxo { utxo: utxo(1, 1000 * KAS, None), pubkey: pk(0x11) }],
        token_utxos: vec![TokenUtxo { utxo: utxo(2, 2 * KAS, Some(TOKEN)), state: user_token(pk(0x11), 100 * SCALE) }],
        fee_rate: None,
        fee_mode: Default::default(),
        carrier: None,
        pair: pair.then(|| PairPart {
            quote_utxos: vec![TokenUtxo {
                utxo: utxo(3, 2 * KAS, Some(TOKEN_B)),
                state: TokenState::user(PB.family(), 1_000_000, pk(0x11), EXT),
            }],
            quote: b,
            kas_per_whole_a: Some(3 * KAS as i64),
        }),
        delivery: Default::default(),
        min_order_value: Default::default(),
        kill_rate: None,
    };
    let p = plan_order(&env, &intent);
    assert!(p.ok, "{:?}", p.issues);
    (p.states[0].clone(), p.request.unwrap().value)
}

/// The token B of a pair world.
///
/// It is in the token list, has a UTXO of the maker on the node and in the indexer, and has an
/// empty pair book.
fn with_b(utxos: &mut Vec<NodeUtxo>, routes: &mut BTreeMap<String, Value>) {
    let maker = pk(0x11);
    let st = TokenState::user(PB.family(), 1_000_000, maker, EXT);
    utxos.push(node_utxo(&st.spk_with(token_template(PB)), 0x05, 0, 10 * KAS, Some(TOKEN_B)));
    routes.insert(
        "/v1/tokens".into(),
        json!({"tokens": [
            {"ticker": "TST", "covenant_id": to_hex(&TOKEN), "template_hash": to_hex(&token_template(P).hash),
             "extension_commitment": to_hex(&EXT), "decimals": 3, "open_asks": 0, "open_bids": 0},
            {"ticker": "BBB", "covenant_id": to_hex(&TOKEN_B), "template_hash": to_hex(&token_template(PB).hash),
             "extension_commitment": to_hex(&EXT), "decimals": 2, "open_asks": 0, "open_bids": 0}]}),
    );
    let mut item = token_item(0x05, &st);
    item["token"] = json!(to_hex(&TOKEN_B));
    item["program"] = json!(PB.name());
    routes.insert(
        format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(&maker), to_hex(&TOKEN_B)),
        json!({"items": [item], "next_cursor": null}),
    );
    routes.insert(format!("/v1/pairs/{}/{}/book?depth=100", to_hex(&TOKEN), to_hex(&TOKEN_B)), json!({"asks": [], "bids": []}));
}

#[test]
fn replace_replans_trailing_if_done_and_pair_orders() {
    use crate::trade::plan::*;
    let (t_cov, i_cov, p_cov) = ([0xc1; 32], [0xc2; 32], [0xc3; 32]);
    let trailing = planned(
        Intent::Cond(CondIntent {
            kind: CondKind::Trailing,
            side: Side::Sell,
            amount: 5 * SCALE,
            tip: 0,
            min_fill: None,
            stop: Some(200_000_000),
            limit: None,
            take_profit: None,
            slip_bps: None,
            min_touch: None,
            lifetime: Lifetime::Gtc,
            active_from: None,
            max_fills: None,
            trail: Some(Trail { step: 1_000_000, gap: 5_000_000, wait: None, updates: None }),
            knobs: StopKnobs::default(),
        }),
        false,
    );
    let ifd = planned(
        Intent::Ifd(IfdIntent {
            side: Side::Buy,
            amount: 4 * SCALE,
            tip: 0,
            min_fill: None,
            price: 200_000_000,
            take_profit: Some(250_000_000),
            stop: None,
            stop_limit: None,
            exit_tip: 0,
            prefund: None,
            lifetime: Lifetime::Gtc,
            active_from: None,
            more: IfdMore::default(),
        }),
        false,
    );
    let pair = planned(
        Intent::Limit(LimitIntent {
            side: Side::Sell,
            amount: 5 * SCALE,
            price: 1_600,
            tip: 0,
            min_fill: None,
            lifetime: Lifetime::Gtc,
            active_from: None,
            crossing: Crossing::Auction,
            max_fills: None,
        }),
        true,
    );
    let orders = [(trailing.0, t_cov, 0x30, trailing.1), (ifd.0, i_cov, 0x40, ifd.1), (pair.0, p_cov, 0x50, pair.1)];
    let w = world_x("replan", &orders, with_b);
    let replace = crate::trade::actions::run_replace;
    let rec = |s: &SignedTx| recover_orders(&s.tx).unwrap()[0].clone();
    // A token whose program the registry marks pending review is not re-planned either. It is
    // refused like every amendment.
    let mut v: Value = serde_json::from_str(include_str!("../../../../registry/tokens.example.json")).unwrap();
    v["tokens"] = json!([{
        "ticker": "TST", "name": "Test token", "family": "kcc20", "covenant_id": to_hex(&TOKEN), "template_id": "kcc20-ref-3x3",
        "extension_commitment": to_hex(&EXT), "extension_class": "fixed-supply-standard", "decimals": 3, "verified": false,
    }]);
    for t in v["templates"].as_array_mut().unwrap().iter_mut().filter(|t| t["id"] == "kcc20-ref-3x3") {
        t["review_status"] = "pending-review".into();
    }
    let reg = w.dir.join("registry.json");
    std::fs::write(&reg, v.to_string()).unwrap();
    let mut unsupported = w.args(0x11, &format!("{} --stop 2.1KAS --yes", to_hex(&t_cov)));
    unsupported.extend(["--registry".to_string(), reg.display().to_string()]);
    assert_eq!(run(replace, unsupported), 1);
    assert_eq!(w.submitted(), 0);
    // A trailing stop gets a new stop. The trail is kept, the covenant id is new and the custody
    // is moved.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --stop 2.1KAS --yes", to_hex(&t_cov)))), 0);
    let s = w.signed(".replace.json");
    let AnyState::KobCondAsk(c) = rec(&s).order else { panic!() };
    assert_eq!((c.stop_price, c.trail_step, c.trail_gap, c.amount_left), (210_000_000, 1_000_000, 5_000_000, 5 * SCALE));
    assert_ne!(s.tx.outputs[0].covenant.as_ref().map(|x| x.covenant_id), Some(t_cov));
    assert_eq!(rec(&s).custody.unwrap().state.amount(), 5 * SCALE);
    // An if-done entry gets a new entry price and exit take-profit, and the exit is committed
    // again.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --price 2.1KAS --take-profit 2.6KAS --yes", to_hex(&i_cov)))), 0);
    let AnyState::KobIfdBid(e) = rec(&w.signed(".replace.json")).order else { panic!() };
    assert_eq!((e.price, e.amount_left, e.exit().unwrap().tp_price), (210_000_000, 4 * SCALE, 260_000_000));
    // A pair limit gets a new price in B per whole A, and the A custody moves to the new order.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --price 15BBB --yes", to_hex(&p_cov)))), 0);
    let r = rec(&w.signed(".replace.json"));
    let AnyState::KobPair(x) = &r.order else { panic!() };
    assert_eq!((x.price, x.amount_left, x.custody, x.t_cov_id), (1_500, 5 * SCALE, 5 * SCALE, TOKEN_B));
    assert_eq!(r.custody.unwrap().state.amount(), 5 * SCALE);
    assert_eq!(w.submitted(), 3);
    // --gtd alone re-plans it with that expiry; one in the past or past 90 days is refused.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --gtd daa:1036000 --yes", to_hex(&p_cov)))), 0);
    let AnyState::KobPair(x) = rec(&w.signed(".replace.json")).order else { panic!() };
    assert_eq!((x.expiry_daa, x.price), (1_036_000, 1_600));
    assert_eq!(run(replace, w.args(0x11, &format!("{} --gtd daa:999999 --yes", to_hex(&p_cov)))), 1);
    assert_eq!(run(replace, w.args(0x11, &format!("{} --gtd daa:78760001 --yes", to_hex(&p_cov)))), 1);
    assert_eq!(w.submitted(), 4);
    // Refused: --add-kas on a re-planned order, --trail-step on an order that does not trail, and
    // nothing to change.
    assert_eq!(run(replace, w.args(0x11, &format!("{} --price 2 --yes", to_hex(&p_cov)))), 2, "a price without a unit");
    assert_eq!(run(replace, w.args(0x11, &format!("{} --amount 2 --yes", to_hex(&t_cov)))), 2, "an amount without a unit");
    assert_eq!(run(replace, w.args(0x11, &format!("{} --add-kas 1KAS --yes", to_hex(&t_cov)))), 1);
    assert_eq!(run(replace, w.args(0x11, &format!("{} --trail-step 0.01KAS --yes", to_hex(&i_cov)))), 1);
    assert_eq!(run(replace, w.args(0x11, &format!("{} --yes", to_hex(&p_cov)))), 1);
    assert_eq!(w.submitted(), 4);
}

/// `kob replace` of a pair order reads the new price in B with B's decimals (finding R3D-2). When only the indexer names them and
/// they disagree with the B scale the order commits on chain (read from the node), nothing is signed.
#[test]
fn a_pair_replace_whose_quote_decimals_come_from_the_indexer_alone_is_refused() {
    use crate::trade::plan::*;
    let p_cov = [0xc3; 32];
    let pair = planned(
        Intent::Limit(LimitIntent {
            side: Side::Sell,
            amount: 5 * SCALE,
            price: 1_600,
            tip: 0,
            min_fill: None,
            lifetime: Lifetime::Gtc,
            active_from: None,
            crossing: Crossing::Auction,
            max_fills: None,
        }),
        true,
    );
    // the order commits B at 2 decimals; the indexer now lists BBB with 0
    let lying = |u: &mut Vec<NodeUtxo>, r: &mut BTreeMap<String, Value>| {
        with_b(u, r);
        r.get_mut("/v1/tokens").unwrap()["tokens"][1]["decimals"] = json!(0);
    };
    let w = world_x("pair-replace-decimals", &[(pair.0, p_cov, 0x50, pair.1)], lying);
    let replace = crate::trade::actions::run_replace;
    assert_eq!(run(replace, w.args(0x11, &format!("{} --price 3BBB --yes", to_hex(&p_cov)))), 1);
    assert_eq!(w.submitted(), 0);
}

fn view_args(
    w: &World,
    key: u8,
    rest: &str,
    value_flags: &[&str],
    bool_flags: &[&str],
) -> (crate::trade::opts::Parsed, crate::trade::opts::Common, Vec<String>) {
    let args = w.args(key, rest);
    let p = crate::trade::opts::parse(&args, value_flags, bool_flags).unwrap();
    let c = crate::trade::opts::Common::from(&p).unwrap();
    (p, c, args)
}

#[test]
fn book_orders_and_balances_views() {
    use crate::trade::views;
    let maker = pk(0x11);
    let cov = [0xa1; 32];
    let order = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let w = world_x("views", &[(order, cov, 0x10, 2 * KAS)], |_, routes| {
        routes.insert(
            format!("/v1/books/{}", to_hex(&TOKEN)),
            json!({"token": to_hex(&TOKEN), "aggregated": true,
                   "asks": [{"price": "250000000", "amount": "5000", "amount_estimated": false, "orders": 2, "scale": 1000},
                            {"price": "260000000", "amount": "7000", "amount_estimated": false, "orders": 1, "scale": 1000}],
                   "bids": [{"price": "245000000", "amount": "3000", "amount_estimated": true, "orders": 1, "scale": 1000}]}),
        );
        let view = routes[&format!("/v1/orders/{}", to_hex(&cov))].clone();
        routes.insert(
            format!("/v1/orders?maker={}&status=active&limit=200", to_hex(&maker)),
            json!({"items": [view], "next_cursor": null}),
        );
        routes.insert(
            format!("/v1/token-utxos?owner={}&limit=500", to_hex(&maker)),
            json!({"items": [token_item(0x03, &user_token(maker, 100 * SCALE))], "next_cursor": null}),
        );
    });
    // The book has asks highest first above the spread and bids below, with prices per whole
    // token.
    let (p, c, _) = view_args(&w, 0x11, "TST", &["--quote", "--depth"], &[]);
    let (v, lines) = views::book_view(&c, &p).unwrap();
    assert_eq!((v["best_ask"].as_str(), v["best_bid"].as_str()), (Some("250000000"), Some("245000000")));
    assert_eq!(v["asks"][0]["price_text"], "2.5 KAS per TST");
    assert_eq!(v["crossed"], false);
    let at = |s: &str| lines.iter().position(|l| l.starts_with("    ") && l.contains(s)).unwrap_or_else(|| panic!("{s}: {lines:?}"));
    let spread = lines.iter().position(|l| l.contains("spread 0.05 KAS per TST")).unwrap_or_else(|| panic!("{lines:?}"));
    assert!(at("2.6 KAS per TST") < at("2.5 KAS per TST") && at("2.5 KAS per TST") < spread && spread < at("2.45 KAS per TST"));
    // The orders of the maker: the live ask in words.
    let (p, c, args) = view_args(&w, 0x11, "", &["--token", "--maker"], &["--all"]);
    let (v, lines) = views::orders_view(&c, &p, &args).unwrap();
    assert_eq!(v["orders"][0]["covenant_id"], to_hex(&cov));
    assert_eq!(v["orders"][0]["what"], "sell 10 TST at 3 KAS per TST");
    assert!(lines[1].contains(&to_hex(&cov)) && lines[1].contains("[open, expiry DAA 78000000]"), "{lines:?}");
    // Another owner by address needs no key.
    let addr = address_of(&p2pk_spk(&pk(0x22)), NET).unwrap();
    let (p, c, args) = view_args(&w, 0x22, &format!("--maker {addr}"), &["--token", "--maker"], &["--all"]);
    assert!(views::orders_view(&c, &p, &args).unwrap_err().contains("HTTP 404"), "the mock lists no orders of the taker");
    // Balances: free KAS, the free tokens that the node confirmed, and the custody and KAS of the
    // ask.
    let (p, c, args) = view_args(&w, 0x11, "", &["--maker"], &[]);
    let (v, lines) = views::balances_view(&c, &p, &args).unwrap();
    assert_eq!(v["kas"]["free"], (1000 * KAS).to_string());
    let t = &v["tokens"][0];
    assert_eq!((t["ticker"].as_str(), t["free"].as_str(), t["free_verified"].as_bool()), (Some("TST"), Some("100000"), Some(true)));
    assert_eq!((t["in_orders"].as_str(), t["orders"].as_u64()), (Some("10000"), Some(1)));
    // The UTXO of the ask and the carrier of its custody, 2 KAS as the view reports it (and the node holds), are
    // locked. There is no budget.
    assert_eq!((t["kas_escrow"].as_str(), t["kas_locked"].as_str()), (Some("0"), Some((4 * KAS).to_string().as_str())));
    assert!(lines.iter().any(|l| l.contains("TST: free 100 TST in 1 UTXO, in orders 10 TST")), "{lines:?}");
    // A view signs and submits nothing.
    assert_eq!(w.submitted(), 0);
}

/// A key holding five UTXOs of the token, which make two links of a merge.
fn merge_world(name: &str) -> World {
    let maker = pk(0x11);
    let extra = [(0x06u8, 5 * SCALE), (0x07, 7 * SCALE), (0x08, SCALE), (0x09, 2 * SCALE)];
    world_x(name, &[], |utxos, routes| {
        let mut items = vec![token_item(0x03, &user_token(maker, 100 * SCALE))];
        for (tag, a) in extra {
            utxos.push(node_utxo(&token_spk(&user_token(maker, a)), tag, 0, KAS, Some(TOKEN)));
            items.push(token_item(tag, &user_token(maker, a)));
        }
        routes.insert(
            format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(&maker), to_hex(&TOKEN)),
            json!({"items": items, "next_cursor": null}),
        );
    })
}

/// `--json` prints exactly one JSON document on stdout, whatever happens.
///
/// The commands print with `println!`, so each case runs in a child process. That is this test
/// binary again, told by the environment which command to run. Its stdout between two markers is
/// read as a stream of JSON values.
#[test]
fn json_output_is_one_document() {
    const BEGIN: &str = "<<<JSON-BEGIN";
    const END: &str = "JSON-END>>>";
    if let Ok(mode) = std::env::var("KOB_JSON_CHILD") {
        let w = if mode.starts_with("merge") { merge_world(&mode) } else { world(&mode, &[]) };
        let to = address_of(&p2pk_spk(&pk(0x22)), NET).unwrap();
        let (f, args): (fn(&[String]) -> i32, String) = match mode.as_str() {
            "send-yes" => (crate::trade::actions::run_send, format!("KAS {to} 1KAS --json --yes")),
            "send-dry" => (crate::trade::actions::run_send, format!("KAS {to} 1KAS --json --dry-run")),
            "send-ask" => (crate::trade::actions::run_send, format!("KAS {to} 1KAS --json")),
            "merge-yes" => (crate::trade::merge::run, "TST --json --yes --wait-secs 0".to_string()),
            "merge-dry" => (crate::trade::merge::run, "TST --json --dry-run".to_string()),
            other => panic!("{other}"),
        };
        println!("{BEGIN}");
        let code = f(&w.args(0x11, &args));
        println!("{END}");
        println!("exit {code}");
        return;
    }
    let case = |mode: &str| -> (Vec<Value>, i32) {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "trade::tests_e2e::json_output_is_one_document", "--nocapture", "--test-threads=1"])
            .env("KOB_JSON_CHILD", mode)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let (_, rest) = text.split_once(BEGIN).unwrap_or_else(|| panic!("{mode}: no output: {text}"));
        let (body, tail) = rest.split_once(END).unwrap_or_else(|| panic!("{mode}: unfinished: {text}"));
        let docs: Vec<Value> = serde_json::Deserializer::from_str(body).into_iter::<Value>().map(|d| d.unwrap()).collect();
        let code = tail.split_once("exit ").and_then(|(_, c)| c.lines().next()).unwrap().trim().parse().unwrap();
        (docs, code)
    };
    // Submitted: the plan document with the result in it.
    let (docs, code) = case("send-yes");
    assert_eq!((docs.len(), code), (1, 0), "{docs:?}");
    assert_eq!(docs[0]["result"]["status"], "submitted");
    assert_eq!(docs[0]["result"]["txid"], docs[0]["transaction"]["txid"]);
    // A dry run, and a refusal with no --yes and no terminal: the plan document with the result
    // null.
    let (docs, code) = case("send-dry");
    assert_eq!((docs.len(), code), (1, 0), "{docs:?}");
    assert!(docs[0]["result"].is_null() && docs[0]["transaction"]["txid"].is_string());
    let (docs, code) = case("send-ask");
    assert_eq!((docs.len(), code), (1, 1), "{docs:?}");
    assert!(docs[0]["result"].is_null());
    // A merge: the summary with the links.
    let (docs, code) = case("merge-yes");
    assert_eq!((docs.len(), code), (1, 0), "{docs:?}");
    let links = docs[0]["links"].as_array().unwrap();
    assert_eq!(links.len(), 2, "{docs:?}");
    assert!(links.iter().all(|l| l["status"] == "submitted" && l["txid"].is_string()));
    let (docs, code) = case("merge-dry");
    assert_eq!((docs.len(), code), (1, 0), "{docs:?}");
    assert_eq!(docs[0]["links"], json!([]));
}

#[test]
fn merge_chains_transfers_to_the_key() {
    let maker = pk(0x11);
    let w = merge_world("merge");
    let merge = crate::trade::merge::run;
    // The plan alone. A key with one UTXO has nothing to merge.
    assert_eq!(run(merge, w.args(0x11, "TST --dry-run")), 0);
    assert_eq!(run(merge, w.args(0x22, "TST --yes")), 1);
    assert_eq!(w.submitted(), 0);
    // Five UTXOs: 1 + 2 + 5 TST in the first link, and its output + 7 + 100 TST in the second.
    assert_eq!(run(merge, w.args(0x11, "TST --yes --wait-secs 0")), 0);
    assert_eq!(w.submitted(), 2);
    let s1 = w.signed("merge-1.json");
    let s2 = w.signed("merge-2.json");
    let one = spk_to_string(&token_spk(&user_token(maker, 8 * SCALE)));
    let out1 = s1.tx.outputs.iter().position(|o| o.script_public_key == one).expect("the first link's merged output");
    assert!(s2.tx.inputs.iter().any(|i| i.transaction_id == s1.tx.id && i.index == out1 as u32), "the second link spends it");
    let all = spk_to_string(&token_spk(&user_token(maker, 115 * SCALE)));
    assert_eq!(s2.tx.outputs.iter().filter(|o| o.covenant.is_some()).count(), 1);
    // The largest input carrier, which is the 10 KAS of the 100 TST UTXO, is capped at 1 KAS.
    assert!(s2.tx.outputs.iter().any(|o| o.script_public_key == all && o.value == KAS), "one output of the whole amount");
}

/// Two sells in a row within the lag of the indexer.
///
/// The indexer still lists the token UTXO that the first one spent, and not its change. The
/// record of the command line of its own token outputs gives the second sell the change,
/// confirmed on the node like every token UTXO. Without the record, such as on another machine
/// or after a lost file, only the stale list of the indexer is there, and the sell finds nothing
/// to sell.
#[test]
fn a_second_sell_within_the_indexer_lag_spends_the_first_ones_token_change() {
    use kob_protocol::tx::spk_from_string;
    let w = world("backtoback", &[]);
    let place = crate::trade::place::run;
    let sell = |p: &str| format!("limit --token TST --decimals 3 --side sell --amount 30TST --price {p} --yes");
    assert_eq!(run(place, w.args(0x11, &sell("3KAS"))), 0);
    let s = w.signed(".place.json");
    // The node confirms the transaction, which the indexer has not seen. Its inputs are spent and
    // its outputs are unspent.
    let txid = s.tx.id;
    {
        let mut n = w.node_state.lock().unwrap();
        let spent: Vec<([u8; 32], u32)> = s.tx.inputs.iter().map(|i| (i.transaction_id, i.index)).collect();
        n.utxos.retain(|u| !spent.contains(&(u.txid, u.index)));
        for (i, o) in s.tx.outputs.iter().enumerate() {
            let spk = spk_from_string(&o.script_public_key).unwrap();
            n.utxos.push(NodeUtxo {
                address: Some(address_of(&spk, NET).unwrap()),
                txid,
                index: i as u32,
                amount: o.value,
                spk: spk_bytes(&spk),
                daa: 1_000_000,
                coinbase: false,
                covenant_id: o.covenant.as_ref().map(|c| c.covenant_id),
            });
        }
    }
    let record = crate::recent::state_dir().unwrap().join("recent-token-outputs.json");
    let kept = std::fs::read_to_string(&record).expect("the record of the first sell's token change");
    std::fs::remove_file(&record).unwrap();
    assert_eq!(run(place, w.args(0x11, &sell("3.1KAS"))), 1, "the indexer's stale list alone: nothing to sell");
    std::fs::write(&record, kept).unwrap();
    assert_eq!(run(place, w.args(0x11, &sell("3.1KAS"))), 0);
    let s2 = w.signed(".place.json");
    assert!(s2.tx.inputs.iter().any(|i| i.transaction_id == txid && i.utxo.covenant_id == Some(TOKEN)), "spends the change");
    assert_eq!(w.submitted(), 2);
}

/// A token without a registry entry, whose decimals the indexer does not name.
///
/// - `kob book` of it before any order shows the empty book, without asking for a `--decimals`
///   that it does not take.
/// - The first order names its decimals with `--decimals`. The next command, while the indexer
///   has not seen that order, takes them from the record of this machine, and refuses a
///   `--decimals` of another scale.
/// - Once every order of it has ended, the book is empty again, and the `market_scale` of the
///   indexer, which is the scale of its first order, decides. No `--decimals` is needed, and one
///   of another scale is refused, so no second scale comes onto the market.
#[test]
fn the_first_order_scale_of_an_unlisted_token_sticks() {
    let w = world("stickyscale", &[]);
    let set = |k: &str, v: Value| w.indexer_state.lock().unwrap().routes.get_mut("/v1/tokens").unwrap()["tokens"][0][k] = v;
    set("decimals", Value::Null);
    let place = crate::trade::place::run;
    let buy = |d: &str| format!("limit --token TST --side buy --amount 5TST --price 2KAS --yes{d}");
    let scale_of = |w: &World| {
        let s = w.signed(".place.json");
        let AnyState::KobBid(b) = &recover_orders(&s.tx).unwrap()[0].order else { panic!() };
        b.scale
    };
    // The book of a token without orders.
    let (p, c, _) = view_args(&w, 0x11, "TST", &["--quote", "--depth"], &[]);
    let (v, lines) = crate::trade::views::book_view(&c, &p).unwrap();
    assert_eq!((v["scale"].clone(), v["asks"].as_array().map(Vec::len)), (Value::Null, Some(0)));
    assert!(lines.iter().any(|l| l.contains("no order of it yet") && l.contains("--decimals N")), "{lines:?}");
    assert_eq!(run(crate::trade::views::run_book, w.args(0x11, "TST")), 0);
    // Nothing tells the decimals, so the command is refused and says how the first order names
    // them.
    assert_eq!(run(place, w.args(0x11, &buy(""))), 1);
    assert_eq!(w.submitted(), 0);
    // The first order names them. Within the lag of the indexer the next one needs no --decimals,
    // and another value is refused.
    assert_eq!(run(place, w.args(0x11, &buy(" --decimals 3"))), 0);
    assert_eq!((w.submitted(), scale_of(&w)), (1, SCALE));
    assert_eq!(crate::recent::first_order_decimals(NET, &TOKEN), Some(3));
    assert_eq!(run(place, w.args(0x11, &buy(""))), 0);
    assert_eq!((w.submitted(), scale_of(&w)), (2, SCALE));
    assert_eq!(run(place, w.args(0x11, &buy(" --decimals 2"))), 1);
    assert_eq!(w.submitted(), 2);
    // The indexer has seen the orders and they have all ended. The record is gone, as on another
    // machine, so the scale of the market decides.
    std::fs::remove_file(crate::recent::decimals_path().unwrap()).unwrap();
    set("market_scale", json!(SCALE));
    // No order on the node confirms the indexer's scale any more (they all ended): `--decimals`
    // with the same value must.
    assert_eq!(run(place, w.args(0x11, &buy(""))), 1);
    assert_eq!(run(place, w.args(0x11, &buy(" --decimals 2"))), 1, "a second scale on the market");
    assert_eq!(run(place, w.args(0x11, &buy(" --decimals 3"))), 0);
    assert_eq!((w.submitted(), scale_of(&w)), (3, SCALE));
    // The book reads at the scale of the market.
    w.indexer_state.lock().unwrap().routes.insert(
        format!("/v1/books/{}?depth=20", to_hex(&TOKEN)),
        json!({"token": to_hex(&TOKEN), "aggregated": true, "asks": [], "bids": []}),
    );
    let (v, _) = crate::trade::views::book_view(&c, &p).unwrap();
    assert_eq!(v["scale"], SCALE);
}

/// A token created under KCC-23 that no list names yet.
///
/// It has no registry entry and no order, and is not in the token list of the indexer. Its first
/// order takes the decimals that its declaration records, and the scale `10^min(decimals, 9)`.
/// The declaration is the launch proof of the indexer, verified against the covenant id. The
/// program comes from the holdings of the wallet that the node checked.
///
/// Without a declaration (a 404) the token is unknown. The proof of another covenant id is
/// refused and never used. These are refused too: a token list that names other decimals, a
/// market of another scale, and a `--decimals` of another scale.
#[test]
fn a_declared_token_without_orders_takes_its_decimals_from_its_declaration() {
    let c = crate::trade::market::test_creation(6);
    let dcl = c.genesis.covenant_id.as_bytes();
    let proof = serde_json::to_value(c.launch_proof()).unwrap();
    let maker = pk(0x11);
    let held = TokenState::user(P.family(), 40_000_000, maker, EXT);
    let w = world_x("declared", &[], |utxos, routes| {
        utxos.push(node_utxo(&token_spk(&held), 0x05, 0, 10 * KAS, Some(dcl)));
        routes.insert(
            format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(&maker), to_hex(&dcl)),
            json!({"items": [{"txid": to_hex(&[0x05; 32]), "index": 0, "token": to_hex(&dcl), "owner": to_hex(&maker),
                              "amount": "40000000", "value": (10 * KAS).to_string(), "role": "owned", "created_daa": 990_000,
                              "spent": false, "state": held, "program": P.name()}], "next_cursor": null}),
        );
        routes.insert(
            format!("/v1/orders?maker={}&token={}&status=active&limit=200", to_hex(&maker), to_hex(&dcl)),
            json!({"items": [], "next_cursor": null}),
        );
        routes.insert(
            format!("/v1/books/{}?depth=100&aggregate=false", to_hex(&dcl)),
            json!({"token": to_hex(&dcl), "aggregated": false, "asks": [], "bids": []}),
        );
        routes.insert(format!("/v1/trades/{}?limit=1", to_hex(&dcl)), json!({"items": [], "price_basis": "1000000"}));
    });
    let place = crate::trade::place::run;
    let sell = format!("limit --token {} --side sell --amount 5DCL --price 2KAS --yes", to_hex(&dcl));
    let decl_path = format!("/v1/tokens/{}/declaration", to_hex(&dcl));
    let route = |path: &str, v: Value| {
        w.indexer_state.lock().unwrap().routes.insert(path.to_string(), v);
    };
    // Without a declaration, as the indexer answers 404, the token is unknown.
    assert_eq!(run(place, w.args(0x11, &sell)), 1);
    assert!(w.indexer_state.lock().unwrap().seen.contains(&decl_path), "the declaration was asked for");
    // The proof of another token served for this one is refused.
    route(&decl_path, serde_json::to_value(crate::trade::market::test_creation(2).launch_proof()).unwrap());
    assert_eq!(run(place, w.args(0x11, &sell)), 1);
    assert_eq!(w.submitted(), 0);
    // Its own proof places the order at the declared scale, with the amount in whole DCL and its
    // declared symbol, and with the program that the holdings prove.
    route(&decl_path, proof);
    assert_eq!(run(place, w.args(0x11, &sell)), 0);
    assert_eq!(w.submitted(), 1);
    let s = w.signed(".place.json");
    let AnyState::KobAsk(a) = &recover_orders(&s.tx).unwrap()[0].order else { panic!() };
    assert_eq!((a.token_cov_id, a.scale, a.amount_left), (dcl, 1_000_000, 5_000_000));
    assert_eq!(a.token_tpl_hash, token_template(P).hash);
    assert!(w.issue_codes(".place.json").iter().any(|c| c == "TOKEN_UNLISTED"));
    // A --decimals of another scale is refused, and one of the same scale is fine.
    assert_eq!(run(place, w.args(0x11, &format!("{sell} --decimals 3"))), 1);
    assert_eq!(run(place, w.args(0x11, &format!("{sell} --decimals 6"))), 0);
    assert_eq!(w.submitted(), 2);
    // The indexer lists it, marked declared. A list entry that names other decimals is refused,
    // and so is a market of another scale.
    let row = |decimals: Value, market_scale: Value| {
        json!({"ticker": "", "covenant_id": to_hex(&dcl), "template_hash": to_hex(&token_template(P).hash),
               "extension_commitment": to_hex(&EXT), "decimals": decimals, "market_scale": market_scale, "declaration": true,
               "open_asks": 0, "open_bids": 0})
    };
    let tst = w.indexer_state.lock().unwrap().routes["/v1/tokens"]["tokens"][0].clone();
    route("/v1/tokens", json!({"tokens": [tst.clone(), row(json!(8), Value::Null)]}));
    assert_eq!(run(place, w.args(0x11, &sell)), 1);
    route("/v1/tokens", json!({"tokens": [tst.clone(), row(Value::Null, json!(1000))]}));
    assert_eq!(run(place, w.args(0x11, &sell)), 1);
    route("/v1/tokens", json!({"tokens": [tst, row(Value::Null, json!(1_000_000))]}));
    assert_eq!(run(place, w.args(0x11, &sell)), 0);
    assert_eq!(w.submitted(), 3);
}

// ---------------------------------------------------------------------------- delivery and claim

/// A mode-1 buy holding `bought` base units, its escrow funded with one carrier.
fn collected(maker: [u8; 32], bought: i64, expiry: i64) -> (AnyState, u64) {
    let s = BidState { mode: 1, bought, expiry_daa: expiry, ..bid(maker) };
    let value = s.escrow(10 * SCALE, 1).unwrap() as u64;
    (AnyState::KobBid(s), value)
}

fn plain_out(s: &SignedTx, owner: [u8; 32], amount: i64) -> bool {
    let want = spk_to_string(&token_spk(&user_token(owner, amount)));
    s.tx.outputs.iter().any(|o| o.script_public_key == want && o.covenant.is_some())
}

fn covenant_outputs(s: &SignedTx) -> usize {
    s.tx.outputs.iter().filter(|o| o.covenant.is_some()).count()
}

/// `kob claim`: the maker's claim, with a wallet merge and with an ask, and what `cancel`,
/// `refund`, `orders` and `balances` do with a bought-custody.
#[test]
fn claim_merge_sell_and_the_bought_custody_in_cancel_refund_and_views() {
    use crate::trade::views;
    let maker = pk(0x11);
    let (c, plain, e) = ([0xc1; 32], [0xc2; 32], [0xc3; 32]);
    let (st, value) = collected(maker, 4 * SCALE, 1_000_000 + 77_000_000);
    let (ended, ended_value) = collected(maker, 4 * SCALE, 999_000);
    let (none_bought, none_value) = collected(maker, 0, 1_000_000 + 77_000_000);
    let w = world("claim", &[(st.clone(), c, 0x10, value), (none_bought, plain, 0x20, none_value), (ended, e, 0x30, ended_value)]);
    let claim = crate::trade::actions::run_claim;
    let id = to_hex(&c);
    // A dry run signs nothing, and a claim needs --yes or a terminal.
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --dry-run"))), 0);
    assert_eq!(run(claim, w.args(0x11, &id)), 1);
    assert_eq!(w.submitted(), 0);
    // Only the maker claims; an order holding nothing bought has nothing to claim; usage mistakes are 2.
    assert_eq!(run(claim, w.args(0x22, &format!("{id} --yes"))), 1);
    assert_eq!(run(claim, w.args(0x11, &format!("{} --yes", to_hex(&plain)))), 1);
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --merge --sell --price 3KAS --yes"))), 2);
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --price 3KAS --yes"))), 2, "--price belongs to --sell");
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --sell --yes"))), 2, "--sell needs --price");
    assert_eq!(w.submitted(), 0);
    // Claim: one plain UTXO of the bought tokens to the maker; the order continues with bought = 0.
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --yes"))), 0);
    let s = w.signed(".claim.json");
    assert!(plain_out(&s, maker, 4 * SCALE), "the bought tokens come to the maker as one plain UTXO");
    let after = spk_to_string(&st.with_bought(0).unwrap().spk());
    assert!(s.tx.outputs.iter().any(|o| o.script_public_key == after && o.covenant.is_some()), "the order continues empty");
    assert!(s.tx.inputs.len() >= 3 && covenant_outputs(&s) == 2, "order + custody + funding in; continuation + tokens out");
    // Merge: the maker's 100 TST UTXO joins.
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --merge --yes"))), 0);
    let s = w.signed(".claim.json");
    assert!(plain_out(&s, maker, 104 * SCALE), "4 claimed + 100 held, one UTXO");
    // Sell: all the claimed tokens go into a new ask in the same transaction (order, ask, custody out).
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --sell --price 3KAS --yes"))), 0);
    let s = w.signed(".claim.json");
    assert_eq!(covenant_outputs(&s), 3, "continuation + the ask + its custody");
    // A smaller amount leaves the rest to the maker; --end ends the buy and returns its KAS.
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --sell --price 3KAS --amount 3TST --end --yes"))), 0);
    let s = w.signed(".claim.json");
    assert_eq!(covenant_outputs(&s), 3, "the ask, its custody and the 1 TST left");
    assert!(plain_out(&s, maker, SCALE), "the 1 TST left goes to the maker");
    assert!(!s.tx.outputs.iter().any(|o| o.script_public_key == after), "the buy ended: no continuation");
    // More than claimed takes the maker's own tokens.
    assert_eq!(run(claim, w.args(0x11, &format!("{id} --sell --price 3KAS --amount 10TST --yes"))), 0);
    assert_eq!(w.submitted(), 5);

    // The maker's cancel and the refund of an ended order hand the bought tokens back.
    assert_eq!(run(crate::trade::actions::run_cancel, w.args(0x11, &format!("{id} --yes"))), 0);
    let s = w.signed(".cancel.json");
    assert!(plain_out(&s, maker, 4 * SCALE), "the bought tokens go back to the maker");
    assert!(s.tx.inputs.iter().any(|i| i.utxo.covenant_id == Some(TOKEN)), "the bought-custody is an input of the cancel");
    assert_eq!(run(crate::trade::actions::run_refund, w.args(0x22, &format!("{} --yes", to_hex(&e)))), 0);
    let s = w.signed(".refund.json");
    assert!(s.tx.inputs.iter().any(|i| i.utxo.covenant_id == Some(TOKEN)), "the bought-custody is an input of the refund");

    // The views: the delivery, what the order holds and what the balances count as the maker's.
    let order_json = json!({
        "covenant_id": id, "contract": "KobBid", "status": "open", "state_known": true, "state": st,
        "current": {"value": value.to_string()}, "token": to_hex(&TOKEN),
        "bought_custody": {"expected_amount": "4000", "ok": true,
                           "utxo": {"token": to_hex(&TOKEN), "amount": "4000", "value": "200000000", "spent": false}},
        "custody": {"expected_amount": "4000", "ok": true,
                    "utxo": {"token": to_hex(&TOKEN), "amount": "4000", "value": "200000000", "spent": false}},
    });
    let row = views::order_row(&order_json, &[], &[]);
    assert_eq!(row["bought"], "4000");
    let text = row["delivery"].as_str().unwrap();
    assert!(text.starts_with("collected") && text.contains("bought and held by the order"), "{text}");
    assert!(views::order_row_line(&row).contains("; collected"), "{}", views::order_row_line(&row));
    // Balances count the bought tokens apart from the sell custody, once, with their carrier.
    let (held, skipped) = views::escrowed(&[order_json]);
    assert!(skipped.is_empty());
    let e = &held[&TOKEN];
    assert_eq!((e.bought, e.custody), (4_000, 0));
    assert!(e.kas_carriers >= 2 * KAS as i128, "the bought-custody's carrier is locked KAS: {}", e.kas_carriers);
}

/// The fee ceiling reaches every command that signs: a rate of 50 times the relay floor (above 4 times the node's
/// estimate, here none) is refused with exit 1 and nothing is signed or sent, and `--allow-high-fee` pays it.
#[test]
fn every_trading_command_refuses_a_fee_above_the_ceiling_unless_allowed() {
    let (maker, taker) = (pk(0x11), pk(0x22));
    let (a, c) = ([0xa1; 32], [0xc1; 32]);
    let w = world(
        "ceiling",
        &[
            (AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000)), a, 0x10, 2 * KAS),
            (AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000)), c, 0x40, 2 * KAS),
        ],
    );
    let high = "--fee-rate 5000";
    let to = address_of(&p2pk_spk(&taker), NET).unwrap();
    type Case<'a> = (&'a str, fn(&[String]) -> i32, u8, String, &'a str);
    let cases: Vec<Case> = vec![
        (
            "place",
            crate::trade::place::run,
            0x11,
            "limit --token TST --decimals 3 --side sell --amount 10TST --price 3KAS".into(),
            ".place.json",
        ),
        ("replace", crate::trade::actions::run_replace, 0x11, format!("{} --price 3.1KAS", to_hex(&a)), ".replace.json"),
        (
            "take",
            crate::trade::actions::run_take,
            0x22,
            format!("{} --amount 4TST --max-price 4KAS --token {TOKEN_HEX}", to_hex(&a)),
            ".take.json",
        ),
        ("cancel", crate::trade::actions::run_cancel, 0x11, to_hex(&c), ".cancel.json"),
        ("send", crate::trade::actions::run_send, 0x11, format!("KAS {to} 2.5KAS"), ".json"),
    ];
    for (name, f, key, args, suffix) in cases {
        let before = w.submitted();
        assert_eq!(run(f, w.args(key, &format!("{args} {high} --yes"))), 1, "{name}: refused");
        assert_eq!(run(f, w.args(key, &format!("{args} {high} --dry-run"))), 1, "{name}: a dry run shows the refusal");
        assert_eq!(w.submitted(), before, "{name}: nothing sent");
        assert_eq!(run(f, w.args(key, &format!("{args} {high} --allow-high-fee --max-fee 100KAS --yes"))), 0, "{name}: allowed");
        assert_eq!(w.submitted(), before + 1, "{name}: sent");
        assert_eq!(w.signed(suffix).fee.fee_rate, 5000, "{name}: the fee that was asked for");
    }
    // `kob merge` checks every link before it signs the first.
    let m = merge_world("ceiling-merge");
    let before = m.submitted();
    assert_eq!(run(crate::trade::merge::run, m.args(0x11, &format!("TST {high} --yes --wait-secs 0"))), 1);
    assert_eq!(m.submitted(), before, "nothing sent");
    assert_eq!(run(crate::trade::merge::run, m.args(0x11, &format!("TST {high} --allow-high-fee --yes --wait-secs 0"))), 0);
    assert_eq!(m.submitted(), 2);
}

/// The quote token B of a pair order is gated as token A is (finding R2D-3). BBB's decimals come from the indexer alone (no registry
/// entry, no declaration), and the pair price and every B amount read with them, so a pair order needs `--quote-decimals`
/// with the same value: otherwise nothing is signed.
#[test]
fn a_pair_whose_quote_decimals_come_from_the_indexer_alone_is_refused() {
    let w = world_x("pair-quote-decimals", &[], with_b);
    let place = crate::trade::place::run;
    let sell = "limit --token TST --quote BBB --side sell --amount 1TST --price 2BBB --yes --decimals 3";
    assert_eq!(run(place, w.args(0x11, sell)), 1);
    assert_eq!(run(place, w.args(0x11, &format!("{sell} --quote-decimals 4"))), 1, "another scale than the indexer's");
    assert_eq!(w.submitted(), 0);
    assert_eq!(run(place, w.args(0x11, &format!("{sell} --quote-decimals 2"))), 0);
    assert_eq!(w.submitted(), 1);
    // only for a pair
    assert_eq!(
        run(place, w.args(0x11, "limit --token TST --side sell --amount 1TST --price 2KAS --yes --decimals 3 --quote-decimals 2")),
        1
    );
}

/// A ticker and a name that would rewrite the terminal (finding R8F3c-2).
const HOSTILE: &str = "TST\r  you pay 0.5 KAS per TST: 50 KAS to the maker\n\u{1b}[2K\u{1b}[1A\u{202e}";

fn assert_clean(what: &str, out: &str) {
    for bad in ['\r', '\u{1b}', '\u{202e}'] {
        assert!(!out.contains(bad), "{what}: {bad:?} reached the terminal: {out:?}");
    }
    // a signing command does not use such a ticker at all; a listing shows it escaped, on its own line
    if what == "tokens" {
        assert!(out.contains(r"TST\u000d  you pay"), "{what}: shown escaped: {out:?}");
    } else {
        assert!(!out.contains("0.5 KAS per TST"), "{what}: the hostile text reached the terminal: {out:?}");
    }
}

/// An indexer whose ticker and name of a token hold carriage returns, line breaks, escape sequences and a
/// bidirectional override (finding R8F3c-2). No byte of them reaches the terminal in any command that prints a token: the ticker is not used
/// (it is no ticker under the rule of a declared symbol), and every print goes through the one sanitiser.
#[test]
fn a_hostile_ticker_never_reaches_the_terminal() {
    let maker = pk(0x11);
    let cov = [0xa1; 32];
    let order = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let w = world_x("hostile", &[(order, cov, 0x10, 2 * KAS)], |_, routes| {
        routes.insert(
            "/v1/tokens".into(),
            json!({"tokens": [{"ticker": HOSTILE, "name": HOSTILE, "covenant_id": to_hex(&TOKEN), "template_hash": to_hex(&token_template(P).hash),
                               "extension_commitment": to_hex(&EXT), "decimals": 3, "open_asks": 1, "open_bids": 0, "warnings": [HOSTILE]}]}),
        );
        routes.insert(
            format!("/v1/books/{}", to_hex(&TOKEN)),
            json!({"token": to_hex(&TOKEN), "aggregated": true,
                   "asks": [{"price": "300000000", "amount": "10000", "amount_estimated": false, "orders": 1, "scale": 1000}], "bids": []}),
        );
        let view = routes[&format!("/v1/orders/{}", to_hex(&cov))].clone();
        routes.insert(
            format!("/v1/orders?maker={}&status=active&limit=200", to_hex(&maker)),
            json!({"items": [view], "next_cursor": null}),
        );
    });
    let resolved =
        crate::trade::market::indexer_tokens(&json!({"tokens": [{"ticker": HOSTILE, "covenant_id": to_hex(&TOKEN)}]})).unwrap();
    assert_eq!(resolved[0].ticker, "", "an indexer ticker outside the symbol rule is no ticker");
    type Cmd = (&'static str, fn(&[String]) -> i32, Vec<String>);
    let cmds: Vec<Cmd> = vec![
        (
            "take",
            crate::trade::actions::run_take,
            w.args(0x22, &format!("{} --amount 4000base --max-price 3KAS --token {TOKEN_HEX} --dry-run", to_hex(&cov))),
        ),
        (
            "place",
            crate::trade::place::run,
            w.args(0x11, &format!("limit --token {TOKEN_HEX} --side sell --amount 1000base --price 3KAS --decimals 3 --dry-run")),
        ),
        ("cancel", crate::trade::actions::run_cancel, w.args(0x11, &format!("{} --dry-run", to_hex(&cov)))),
        ("orders", crate::trade::views::run_orders, w.args(0x11, "")),
        ("book", crate::trade::views::run_book, w.args(0x11, TOKEN_HEX)),
        ("tokens", crate::tokens::run, vec!["--network".into(), NET.into(), "--indexer".into(), w.indexer.clone()]),
    ];
    for (what, f, args) in cmds {
        let (code, out) = crate::text::capture(|| f(&args));
        assert!(!out.is_empty(), "{what} (exit {code}) printed nothing");
        assert_clean(what, &out);
    }
    assert_eq!(w.submitted(), 0);
}

/// `kob take` buys the market's token only (finding R8F3c-5). An ask of another extension class under the token's covenant id (its
/// custody of that class, which its covenant delivers) is refused before anything is signed, and a market buy does not
/// start at such an ask even when it is the best price.
#[test]
fn a_take_of_another_class_is_refused() {
    const OTHER: [u8; 32] = [0x99; 32];
    let (maker, cov) = (pk(0x11), [0xa4; 32]);
    let state = AnyState::KobAsk(AskState { extension_commitment: OTHER, ..ask(maker, 10 * SCALE, 1_000_000 + 77_000_000) });
    let w = world_x("otherclass", &[], |utxos, routes| {
        utxos.push(node_utxo(&state.spk(), 0x60, 0, 2 * KAS, Some(cov)));
        let c = TokenState::custody(P.family(), 10 * SCALE, cov, OTHER);
        utxos.push(node_utxo(&token_spk(&c), 0x61, 0, 2 * KAS, Some(TOKEN)));
        let mut t = token_item(0x61, &c);
        t["role"] = json!("custody");
        t["value"] = json!((2 * KAS).to_string());
        routes.insert(
            format!("/v1/orders/{}", to_hex(&cov)),
            json!({"covenant_id": to_hex(&cov), "template_hash": to_hex(&template(TemplateId::KobAsk).hash), "status": "open", "state_known": true,
                   "state": state, "current": {"txid": to_hex(&[0x60; 32]), "index": 0, "value": (2 * KAS).to_string()}, "current_daa": 990_000,
                   "extension_commitment": to_hex(&OTHER), "strays": [], "custody": {"utxo": t, "ok": true}}),
        );
        routes.insert(
            format!("/v1/books/{}?depth=100&aggregate=false", to_hex(&TOKEN)),
            json!({"token": to_hex(&TOKEN), "aggregated": false, "bids": [], "asks": [
                {"covenant_id": to_hex(&cov), "price": "100000000", "amount_left": "10000", "scale": 1000}]}),
        );
    });
    let (code, out) = crate::text::capture(|| {
        run(
            crate::trade::actions::run_take,
            w.args(0x22, &format!("{} --amount 4TST --max-price 3KAS --token {TOKEN_HEX} --yes", to_hex(&cov))),
        )
    });
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("another class under the same covenant id is another token"), "{out}");
    assert_eq!(w.submitted(), 0);
    // the market buy finds no ask of the token's class to start at
    assert_eq!(run(crate::trade::place::run, w.args(0x22, "market --token TST --side buy --amount 1TST --yes --decimals 3")), 1);
    assert_eq!(w.submitted(), 0);
}

/// `kob orders --json` and `kob book --json` stay valid JSON when the indexer's strings (a ticker, an order's
/// contract and status) hold ESC, DEL, U+202E and a zero-width joiner. The strings parse back to the indexer's bytes
/// exactly, and no raw control byte is printed; the human lines show them escaped and add no line.
#[test]
fn json_views_stay_exact_with_hostile_strings() {
    const ODD: &str = "K\u{1b}[2K\u{7f}\u{202e}a\u{200d}b\nfake line";
    let maker = pk(0x11);
    let cov = [0xa1; 32];
    let order = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let w = world_x("jsonviews", &[(order, cov, 0x10, 2 * KAS)], |_, routes| {
        routes.insert(
            "/v1/tokens".into(),
            json!({"tokens": [{"ticker": ODD, "covenant_id": to_hex(&TOKEN), "template_hash": to_hex(&token_template(P).hash),
                               "extension_commitment": to_hex(&EXT), "decimals": 3, "open_asks": 1, "open_bids": 0}]}),
        );
        routes.insert(
            format!("/v1/books/{}", to_hex(&TOKEN)),
            json!({"token": to_hex(&TOKEN), "aggregated": true,
                   "asks": [{"price": "300000000", "amount": "10000", "amount_estimated": false, "orders": 1, "scale": 1000}], "bids": []}),
        );
        let mut view = routes[&format!("/v1/orders/{}", to_hex(&cov))].clone();
        view["contract"] = json!(ODD);
        view["status"] = json!(ODD);
        routes.insert(
            format!("/v1/orders?maker={}&status=active&limit=200", to_hex(&maker)),
            json!({"items": [view], "next_cursor": null}),
        );
    });
    let clean = |what: &str, text: &str| {
        for bad in ['\u{1b}', '\u{7f}', '\u{202e}', '\u{200d}'] {
            assert!(!text.contains(bad), "{what}: {bad:?} in {text:?}");
        }
    };
    let mut a = w.args(0x11, "--json");
    let (code, out, err) = crate::text::capture_split(|| crate::trade::views::run_orders(&a));
    assert_eq!(code, 0, "{err}");
    clean("orders --json", &(out.clone() + &err));
    let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    let row = &doc["orders"][0];
    assert_eq!((row["contract"].as_str(), row["status"].as_str()), (Some(ODD), Some(ODD)), "exact: {row}");
    assert_eq!((row["covenant_id"].as_str(), doc["incomplete"].as_bool()), (Some(to_hex(&cov).as_str()), Some(false)));
    a = w.args(0x11, &format!("{TOKEN_HEX} --json"));
    let (code, out, err) = crate::text::capture_split(|| crate::trade::views::run_book(&a));
    assert_eq!(code, 0, "{err}");
    clean("book --json", &(out.clone() + &err));
    let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert_eq!(doc["token"].as_str(), Some(TOKEN_HEX));
    // human lines: escaped, and the indexer's line break adds no line of its own
    let (_, out, _) = crate::text::capture_split(|| crate::trade::views::run_orders(&w.args(0x11, "")));
    clean("orders", &out);
    assert!(!out.lines().any(|l| l.starts_with("fake line")), "{out}");
    assert!(out.contains(&to_hex(&cov)), "the covenant id passes unchanged: {out}");
}

/// An order list the indexer does not let `kob` read to its end (a cursor that repeats) is never shown as whole:
/// `kob orders` and `kob balances` mark it `incomplete`, and `kob sweep --all` exits 1 instead of reporting it swept all.
#[test]
fn an_unfinished_order_list_is_marked_incomplete() {
    let maker = pk(0x11);
    let cursor = format!("5:{}", "ab".repeat(32));
    let w = world_x("incomplete", &[], |_, routes| {
        let base = format!("/v1/orders?maker={}&status=active&limit=200", to_hex(&maker));
        routes.insert(base.clone(), json!({"items": [], "next_cursor": cursor}));
        routes.insert(format!("{base}&cursor={cursor}"), json!({"items": [], "next_cursor": cursor}));
        routes.insert(format!("/v1/token-utxos?owner={}&limit=500", to_hex(&maker)), json!({"items": [], "next_cursor": null}));
    });
    let a = w.args(0x11, "--json");
    let (code, out, err) = crate::text::capture_split(|| crate::trade::views::run_orders(&a));
    assert_eq!(code, 0, "{err}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["incomplete"], true, "{doc}");
    let a = w.args(0x11, "--json");
    let (_, out, _) = crate::text::capture_split(|| crate::trade::views::run_balances(&a));
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["incomplete"], true, "{out}");
    let a = w.args(0x11, "--all --yes");
    let (code, all) = crate::text::capture(|| crate::trade::actions::run_sweep(&a));
    assert_eq!(code, 1, "{all}");
    assert!(all.contains("incomplete"), "{all}");
}

/// A holdings list an outsider lengthened (here a cursor that never ends) is cut, not an error (finding R9T-1). `kob balances`
/// exits 0 with the sum read marked as a lower bound, and a sell plans from the units read, with a warning that says so.
#[test]
fn a_long_holdings_list_degrades_and_does_not_stop_the_maker() {
    let maker = pk(0x11);
    let cursor = format!("5:{}:7", "ab".repeat(32));
    let w = world_x("longholdings", &[], |_, routes| {
        let base = format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(&maker), to_hex(&TOKEN));
        routes.insert(base.clone(), json!({"items": [token_item(0x03, &user_token(maker, 100 * SCALE))], "next_cursor": cursor}));
        routes.insert(format!("{base}&cursor={cursor}"), json!({"items": [], "next_cursor": cursor}));
        routes.insert(
            format!("/v1/token-utxos?owner={}&limit=500", to_hex(&maker)),
            json!({"items": [token_item(0x03, &user_token(maker, 100 * SCALE))], "next_cursor": null}),
        );
        routes
            .insert(format!("/v1/orders?maker={}&status=active&limit=200", to_hex(&maker)), json!({"items": [], "next_cursor": null}));
    });
    let a = w.args(0x11, "--json");
    let (code, out, err) = crate::text::capture_split(|| crate::trade::views::run_balances(&a));
    assert_eq!(code, 0, "{err}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["incomplete"], true, "{doc}");
    let row = doc["tokens"].as_array().unwrap().iter().find(|r| r["token"] == to_hex(&TOKEN)).cloned().unwrap();
    assert_eq!((row["free_complete"].as_bool(), row["free"].as_str()), (Some(false), Some("100000")), "{row}");
    assert!(row["text"]["free"].as_str().unwrap().starts_with("at least"), "{row}");
    let a = w.args(0x11, "limit --token TST --side sell --amount 1TST --price 3KAS --decimals 3 --dry-run --json");
    let (code, out, err) = crate::text::capture_split(|| crate::trade::place::run(&a));
    assert_eq!(code, 0, "{out}{err}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert!(doc["issues"].as_array().unwrap().iter().any(|i| i["code"] == "TOKEN_LIST_INCOMPLETE"), "{doc}");
}

/// A cancel-replace of an order whose stray list the indexer cut (`strays_total` above the strays listed) is
/// refused, and goes on with `--abandon-strays`, naming what is left behind: nothing an outsider sends stops a replace.
#[test]
fn a_replace_with_unlisted_strays_needs_abandon_strays() {
    let maker = pk(0x11);
    let cov = [0xa1; 32];
    let order = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let w = world_x("replaceunlisted", &[(order, cov, 0x10, 2 * KAS)], |_, routes| {
        if let Some(v) = routes.get_mut(&format!("/v1/orders/{}", to_hex(&cov))) {
            v["strays_total"] = json!(3);
        }
    });
    let replace = crate::trade::actions::run_replace;
    // the amount changes, so it is a cancel-replace
    let a = w.args(0x11, &format!("{} --amount 15TST --json --yes", to_hex(&cov)));
    let (code, _, err) = crate::text::capture_split(|| replace(&a));
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("does not list") && err.contains("--abandon-strays"), "{err}");
    let a = w.args(0x11, &format!("{} --amount 15TST --abandon-strays --json --yes", to_hex(&cov)));
    let (code, out, err) = crate::text::capture_split(|| replace(&a));
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("ABANDONED (--abandon-strays): 3 stray UTXO(s) the indexer counts but does not list"), "{out}");
}

/// The shape of a JSON document: every scalar becomes its type name (`"string"`, `"number"`, `"bool"`, `"null"`),
/// except the enumerated strings tools match on (`code`, `severity`, `status`, `action`, `network`, `kind`, `side`),
/// which are kept; an array becomes one element whose objects hold the union of its elements' fields. Values such as
/// txids, times and temporary paths do not enter it, so the fixture is the same on every run and every machine.
fn shape(v: &Value, key: &str) -> Value {
    const KEEP: [&str; 7] = ["code", "severity", "status", "action", "network", "kind", "side"];
    match v {
        Value::Null => json!("null"),
        Value::Bool(_) => json!("bool"),
        Value::Number(_) => json!("number"),
        Value::String(s) if KEEP.contains(&key) => json!(s),
        Value::String(_) => json!("string"),
        Value::Array(a) => {
            let mut merged: Option<Value> = None;
            for x in a {
                let s = shape(x, key);
                merged = Some(match (merged, s) {
                    (Some(Value::Object(mut m)), Value::Object(n)) => {
                        for (k, v) in n {
                            m.entry(k).or_insert(v);
                        }
                        Value::Object(m)
                    }
                    (Some(m), _) => m,
                    (None, s) => s,
                });
            }
            Value::Array(merged.into_iter().collect())
        }
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), shape(x, k))).collect()),
    }
}

/// The `--json` documents the tools (mm-bot, kob-mcp) read, as shapes, in `tools/fixtures/kob-cli-shapes.json`.
///
/// The test FAILS when the committed file differs from what this build produces, so a field change shows up as a
/// diff to commit. Regenerate with `KOB_UPDATE_SHAPES=1 cargo test -p kob-cli --bin kob cli_json_shapes`.
#[test]
fn cli_json_shapes() {
    let maker = pk(0x11);
    let cov = [0xa1; 32];
    let order = AnyState::KobAsk(ask(maker, 10 * SCALE, 1_000_000 + 77_000_000));
    let w = world_x("shapes", &[(order, cov, 0x10, 2 * KAS)], |_, routes| {
        let view = routes[&format!("/v1/orders/{}", to_hex(&cov))].clone();
        routes.insert(
            format!("/v1/orders?maker={}&status=active&limit=200", to_hex(&maker)),
            json!({"items": [view], "next_cursor": null}),
        );
        routes.insert(
            format!("/v1/token-utxos?owner={}&limit=500", to_hex(&maker)),
            json!({"items": [token_item(0x03, &user_token(maker, 100 * SCALE))], "next_cursor": null}),
        );
    });
    let doc = |code_out: (i32, String, String)| -> Value {
        serde_json::from_str(&code_out.1).unwrap_or_else(|e| panic!("{e}: {}{}", code_out.1, code_out.2))
    };
    let mut out = serde_json::Map::new();
    let a = w.args(0x11, "limit --token TST --side sell --amount 1TST --price 3KAS --decimals 3 --dry-run --json");
    let place = doc(crate::text::capture_split(|| crate::trade::place::run(&a)));
    out.insert("issues".into(), place["issues"].clone());
    out.insert("place_plan".into(), place);
    let a = w.args(0x11, &format!("{} --price 3.1KAS --dry-run --json", to_hex(&cov)));
    out.insert("replace_plan".into(), doc(crate::text::capture_split(|| crate::trade::actions::run_replace(&a))));
    let a = w.args(0x11, &format!("{} --price 3.1KAS --yes --json", to_hex(&cov)));
    let _ = crate::text::capture_split(|| crate::trade::actions::run_replace(&a));
    let signing: Value = serde_json::from_str(&std::fs::read_to_string(w.fresh(".replace.json")).unwrap()).unwrap();
    out.insert("signing_document".into(), signing);
    let a = w.args(0x11, "--json");
    out.insert("balances".into(), doc(crate::text::capture_split(|| crate::trade::views::run_balances(&a))));
    let a = w.args(0x11, "--json");
    out.insert("orders".into(), doc(crate::text::capture_split(|| crate::trade::views::run_orders(&a))));
    // a holdings list cut by its length: the partial balances
    let cursor = format!("5:{}:7", "ab".repeat(32));
    let wp = world_x("shapespartial", &[], |_, routes| {
        let base = format!("/v1/token-utxos?owner={}&token={}&limit=500", to_hex(&maker), to_hex(&TOKEN));
        routes.insert(base.clone(), json!({"items": [token_item(0x03, &user_token(maker, 100 * SCALE))], "next_cursor": cursor}));
        routes.insert(format!("{base}&cursor={cursor}"), json!({"items": [], "next_cursor": cursor}));
        routes.insert(
            format!("/v1/token-utxos?owner={}&limit=500", to_hex(&maker)),
            json!({"items": [token_item(0x03, &user_token(maker, 100 * SCALE))], "next_cursor": null}),
        );
        routes
            .insert(format!("/v1/orders?maker={}&status=active&limit=200", to_hex(&maker)), json!({"items": [], "next_cursor": null}));
    });
    let a = wp.args(0x11, "--json");
    out.insert("balances_partial".into(), doc(crate::text::capture_split(|| crate::trade::views::run_balances(&a))));
    if let Value::Object(r) = crate::tests_e2e::recover_shape_docs() {
        out.extend(r);
    }
    let shapes = Value::Object(out.iter().map(|(k, v)| (k.clone(), shape(v, k))).collect());
    let text = format!("{}\n", serde_json::to_string_pretty(&shapes).unwrap());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/fixtures/kob-cli-shapes.json");
    if std::env::var_os("KOB_UPDATE_SHAPES").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &text).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default().replace("\r\n", "\n");
    assert!(
        committed == text,
        "the --json documents changed: regenerate {} with `KOB_UPDATE_SHAPES=1 cargo test -p kob-cli --bin kob cli_json_shapes` and commit it",
        path.display()
    );
}
