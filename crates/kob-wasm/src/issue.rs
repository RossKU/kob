//! Token issuance for the wasm surface, and the KCC-23 readers.
//!
//! The `kob token create` flow is two transactions under KCC-23, planned by
//! `kob_protocol::issue::build_creation`.
//!
//! - `prep` is the preparation. It spends the wallet's P2PK funding into output 0, which holds
//!   exactly the carriers and fee of the genesis, plus change. Its payload is `0x00` followed by
//!   the token metadata JSON.
//! - `built` is the genesis. It spends output 0 of `prep` alone, and input 0 authorises the
//!   KIP-20 genesis group, so the covenant id commits to the declaration. It creates one or more
//!   token outputs and no change.
//!
//! The token outputs belong to the `KCC20` actor of the published `KCC20PublicMint` app, in its
//! 3 / 3 slot configuration, and no minter is created. This is the default. With
//! `"program": "3x3"` the outputs belong to the standalone reference program `KCC20Ref` in its
//! 3 / 3 configuration. The 8 / 8 prototype is not offered here.
//!
//! The wallet's key signs both transactions. The genesis is built and signed before the
//! preparation is on chain, because a transaction id does not depend on signature scripts.
//!
//! `build_creation` plans, and `CreationPlan::verify` runs the consensus-level checks, the KCC-23
//! binding included. This module only maps JSON in and the plans out as [`BuiltTx`], so the
//! `finalize` and `validate` exports and the wallet signing pipeline work on them unchanged.
//!
//! # Readers
//!
//! - [`kcc23_verify`] checks a launch proof (`kob-kcc23-proof/1`) and returns the declaration
//!   bound to its covenant id.
//! - [`kcc23_decode`] reads a preparation payload.

use std::collections::BTreeSet;

use kob_protocol::artifacts::TemplateId;
use kob_protocol::issue::{
    self, build_creation, hex, p2pk_script, CreationPlan, FundingUtxo, GenesisCurve, Holder, IssueProgram, IssueSpec, Program,
    DEFAULT_CARRIER, DEFAULT_FEE_RATE, DEFAULT_MASS_MARGIN_PERCENT, EXTENSION_CLASS, EXTENSION_FIXED_SUPPLY, MAX_GENESIS_OUTPUTS,
    MAX_SUPPLY, OWNER_SCHEMES_ENABLED, REGISTRY_TEMPLATE_ID, REGISTRY_TEMPLATE_ID_PUBLIC_MINT, TX_MASS_LIMITS,
};
use kob_protocol::json;
use kob_protocol::kcc20::{ISSUE_MAX_TOKEN_INPUTS, ISSUE_MAX_TOKEN_OUTPUTS};
use kob_protocol::kcc23;
use kob_protocol::registry::MAX_DECIMALS;
use kob_protocol::script::{push_data, SIGHASH_ALL};
use kob_protocol::state::{AnyState, CurveAskState};
use kob_protocol::tx::{self, BuiltTx, FeeReport, KeyUtxo, NewCovenant, SigPlan, SignRequest, TxJson, MIN_FEE_RATE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

type R<T> = Result<T, String>;

/// Longest description, website or icon the registry accepts.
const MAX_DISPLAY_CHARS: usize = 512;
const MAX_NAME_CHARS: usize = 64;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HolderJson {
    #[serde(with = "json::field")]
    owner: [u8; 32],
    owner_scheme: u8,
    #[serde(with = "json::field")]
    amount: u64,
    #[serde(default)]
    borrow_scheme: u8,
    #[serde(with = "json::field", default)]
    borrow_guard: Option<[u8; 32]>,
}

/// Request of `issue`, in the JSON conventions of kob-protocol.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueRequest {
    name: String,
    ticker: String,
    decimals: u8,
    #[serde(with = "json::field")]
    supply: u64,
    holders: Vec<HolderJson>,
    #[serde(with = "json::field", default)]
    extension_commitment: Option<[u8; 32]>,
    #[serde(with = "json::field", default)]
    carrier: Option<u64>,
    #[serde(with = "json::field", default)]
    fee_rate: Option<u64>,
    funding: Vec<KeyUtxo>,
    /// x-only public key that receives the change. Default: the owner of `funding[0]`.
    #[serde(with = "json::field", default)]
    change_to: Option<[u8; 32]>,
    /// Permits non-zero borrow schemes on holders that do not use owner scheme 0x04.
    #[serde(default)]
    allow_borrow: bool,
    #[serde(default)]
    description: Option<String>,
    /// Address of the picture. Declared as `image`, and it is the registry's `display.icon`.
    #[serde(default)]
    icon: Option<String>,
    /// SHA-256 of the picture file, 64 hex characters. Declared in lowercase as `image_hash`. Needs
    /// `icon`.
    #[serde(default)]
    image_hash: Option<String>,
    #[serde(default)]
    website: Option<String>,
    /// X account, as a handle or its address. Declared as `https://x.com/<handle>`.
    #[serde(default)]
    x: Option<String>,
    /// Telegram account, as a handle or its address. Declared as `https://t.me/<handle>`.
    #[serde(default)]
    telegram: Option<String>,
    #[serde(default)]
    network: Option<String>,
    /// `public-mint` (default) or `3x3`, as `kob_protocol::issue::IssueProgram::parse` reads them.
    /// `8x8-prototype` is refused here and by the CLI.
    #[serde(default)]
    program: Option<String>,
    /// Share of each per-transaction mass limit the two transactions may fill, in percent (default 90).
    #[serde(default)]
    mass_margin_percent: Option<u8>,
    /// A `KobCurveAsk` created in this genesis (docs/design/curve-ask-spec.md §4): holder `custody` (owner scheme
    /// 0x04, owner zero) is its custody; the maker is the owner of `funding[0]`.
    #[serde(default)]
    curve: Option<CurveJson>,
    /// A creator lock (`kob_protocol::creator_lock`): holder `holder` becomes the lock's (owner
    /// scheme 0x03, its P2SH hash, borrow disabled), opening at `until` (unix ms) to the owner of
    /// `funding[0]`; the declaration carries it as `lock`. `kind` `auto` (`kob_protocol::lock_auto`)
    /// opens it by itself and adds the lock coin to the genesis; `manual` (the default) needs the
    /// key's signature.
    #[serde(default)]
    lock: Option<LockJson>,
}

/// The creator lock of an `IssueRequest`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LockJson {
    holder: usize,
    #[serde(with = "json::field")]
    until: u64,
    #[serde(default)]
    kind: kob_protocol::creator_lock::LockKind,
}

/// The creator lock a creation declares, and the holder it owns.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LockOut {
    #[serde(flatten)]
    info: kob_protocol::creator_lock::CreatorLock,
    #[serde(with = "json::field")]
    script: Vec<u8>,
    #[serde(with = "json::field")]
    authority: [u8; 32],
    holder: u32,
    kind: kob_protocol::creator_lock::LockKind,
    /// An automatic lock's coin: the genesis output paying the lock's address.
    coin_output: Option<u32>,
}

/// The curve of an `IssueRequest`: its table and terms. Token fields, `total` and `amountLeft` come from the genesis.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurveJson {
    custody: usize,
    #[serde(with = "json::field")]
    level_size: i64,
    #[serde(with = "json::field_vec")]
    table: Vec<i64>,
    #[serde(with = "json::field")]
    min_fill: i64,
    #[serde(with = "json::field", default)]
    tip: Option<i64>,
    #[serde(with = "json::field", default)]
    active_from: Option<i64>,
    /// KAS on the curve's UTXO (default: the token carrier).
    #[serde(with = "json::field", default)]
    carrier: Option<u64>,
}

/// Where the genesis placed its curve.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CurveOut {
    #[serde(with = "json::field")]
    covenant_id: [u8; 32],
    output: u32,
    /// The token output that is its custody.
    custody: u32,
    #[serde(with = "json::field")]
    carrier: u64,
    /// `{kind: "KobCurveAsk", state}`, unbound.
    state: AnyState,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TokenOutput {
    index: u32,
    #[serde(with = "json::field")]
    amount: u64,
    #[serde(with = "json::field")]
    owner: [u8; 32],
    owner_scheme: u8,
    borrow_scheme: u8,
    #[serde(with = "json::field")]
    borrow_guard: [u8; 32],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TokenInfo {
    #[serde(with = "json::field")]
    covenant_id: [u8; 32],
    program: &'static str,
    #[serde(with = "json::field")]
    template_hash: [u8; 32],
    #[serde(with = "json::field")]
    extension_commitment: [u8; 32],
    name: String,
    ticker: String,
    decimals: u8,
    #[serde(with = "json::field")]
    supply: u64,
    /// KAS, in sompi, on every token output.
    #[serde(with = "json::field")]
    carrier: u64,
    outputs: Vec<TokenOutput>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Docs {
    supply: Value,
    metadata: Value,
    registry_entry: Value,
    /// The KCC-23 launch proof (`kob-kcc23-proof/1`), with both transactions in the fields their
    /// ids commit to.
    launch_proof: Value,
}

/// The declaration that the preparation carries.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Declaration {
    /// The JSON text, exactly as committed.
    json: String,
    /// The preparation payload, hex: `00` followed by the UTF-8 JSON.
    #[serde(with = "json::field")]
    payload: Vec<u8>,
    /// Sompi of output 0 of the preparation, which are the carriers and fee of the genesis. It is
    /// the wallet's own UTXO until the genesis spends it.
    #[serde(with = "json::field")]
    funding: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IssueResult {
    /// Step 1, the preparation that carries the KCC-23 declaration.
    prep: BuiltTx,
    /// Step 2, the genesis, which spends output 0 of `prep`.
    built: BuiltTx,
    declaration: Declaration,
    token: TokenInfo,
    docs: Docs,
    #[serde(skip_serializing_if = "Option::is_none")]
    curve: Option<CurveOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lock: Option<LockOut>,
    warnings: Vec<String>,
}

/// Whether `s` has a character the registry refuses in display text.
///
/// Those are the invisible and reordering ones ([`kob_protocol::display`]).
fn has_bad_char(s: &str) -> bool {
    kcc23::has_bad_char(s)
}

/// Applies the registry's display rules up front, so the emitted registry entry can be submitted.
fn check_display(r: &IssueRequest) -> R<()> {
    if r.name.trim().is_empty() || r.name.chars().count() > MAX_NAME_CHARS || has_bad_char(&r.name) {
        return Err(format!(
            "invalid parameter: name must be 1..={MAX_NAME_CHARS} printable characters (no control, zero-width or bidi characters)"
        ));
    }
    for (label, v) in
        [("description", &r.description), ("website", &r.website), ("icon", &r.icon), ("x", &r.x), ("telegram", &r.telegram)]
    {
        if let Some(v) = v {
            if v.chars().count() > MAX_DISPLAY_CHARS || has_bad_char(v) {
                return Err(format!(
                    "invalid parameter: {label} must be at most {MAX_DISPLAY_CHARS} characters without control characters"
                ));
            }
        }
    }
    if r.website.as_deref().is_some_and(|w| !w.starts_with("https://")) {
        return Err("invalid parameter: website must be an https:// URL".into());
    }
    if r.icon.as_deref().is_some_and(|i| !(i.starts_with("https://") || i.starts_with("ipfs://"))) {
        return Err("invalid parameter: icon must be an https:// or ipfs:// URL".into());
    }
    if let Some(h) = r.image_hash.as_deref() {
        if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid parameter: imageHash must be 64 hexadecimal characters (SHA-256 of the image file)".into());
        }
        if r.icon.is_none() {
            return Err("invalid parameter: imageHash needs an icon (the picture's address)".into());
        }
    }
    Ok(())
}

/// A social account of the request in its canonical address, or `None` when absent or blank.
fn social(v: &Option<String>, label: &str, canonical: fn(&str) -> Option<String>) -> R<Option<String>> {
    match v.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            canonical(s).map(Some).ok_or_else(|| format!("invalid parameter: {label} {s:?} is not a handle or the account's address"))
        }
        None => Ok(None),
    }
}

fn to_spec(r: &IssueRequest, fee_rate: u64) -> R<IssueSpec> {
    if fee_rate < MIN_FEE_RATE {
        return Err(format!("invalid parameter: fee rate {fee_rate} is below the relay minimum {MIN_FEE_RATE}"));
    }
    let mut seen = BTreeSet::new();
    let mut total: u64 = 0;
    for f in &r.funding {
        if !seen.insert((f.utxo.transaction_id, f.utxo.index)) {
            return Err("invalid parameter: a funding UTXO is listed twice".into());
        }
        if f.utxo.covenant_id.is_some() {
            return Err("invalid parameter: funding UTXOs must be plain P2PK outputs (this one carries a covenant id)".into());
        }
        total = total.checked_add(f.utxo.amount).ok_or("invalid parameter: funding amounts overflow")?;
    }
    let holders = r
        .holders
        .iter()
        .map(|h| Holder {
            owner: h.owner,
            owner_scheme: h.owner_scheme,
            amount: h.amount,
            borrow_scheme: h.borrow_scheme,
            borrow_guard: h.borrow_guard.unwrap_or([0u8; 32]),
        })
        .collect();
    let funding =
        r.funding.iter().map(|f| FundingUtxo { outpoint: f.utxo.outpoint(), amount: f.utxo.amount, owner_pubkey: f.pubkey }).collect();
    let mut spec = IssueSpec::new(&r.name, &r.ticker, r.decimals, r.supply, holders, funding);
    spec.extension_commitment = r.extension_commitment.unwrap_or(EXTENSION_FIXED_SUPPLY);
    spec.carrier = r.carrier.unwrap_or(DEFAULT_CARRIER);
    spec.fee_rate = fee_rate;
    spec.allow_borrow = r.allow_borrow;
    spec.change_spk = r.change_to.map(|pk| p2pk_script(&pk));
    spec.description = r.description.clone();
    spec.icon = r.icon.clone();
    spec.image_hash = r.image_hash.as_ref().map(|h| h.to_ascii_lowercase());
    spec.website = r.website.clone();
    spec.x = social(&r.x, "x", kcc23::x_url)?;
    spec.telegram = social(&r.telegram, "telegram", kcc23::telegram_url)?;
    if let Some(n) = &r.network {
        spec.network = n.clone();
    }
    if let Some(m) = r.mass_margin_percent {
        spec.mass_margin_percent = m;
    }
    if let Some(p) = &r.program {
        spec.program = IssueProgram::parse(p).map_err(|e| e.to_string())?;
        if spec.program.is_testnet_third_party() {
            return Err("KaspaRocket's testnet-10 program is issued from the CLI only (`--program kasparocket-testnet`)".into());
        }
        if spec.program.is_prototype() {
            return Err("the 8 / 8 program is a prototype and is not issued from the app: use public-mint (the default) or 3x3".into());
        }
    }
    if let Some(c) = &r.curve {
        let h =
            spec.holders.get(c.custody).ok_or_else(|| format!("invalid parameter: curve custody {} is not a holder", c.custody))?;
        let program = Program::of(spec.program).map_err(|e| e.to_string())?;
        let amount = i64::try_from(h.amount).map_err(|_| "invalid parameter: curve amount overflows".to_string())?;
        let maker = spec.funding.first().ok_or("invalid parameter: no funding")?.owner_pubkey;
        let state = CurveAskState {
            maker,
            token_cov_id: [0; 32],
            token_tpl_hash: program.template_hash,
            tpl_prefix_len: program.prefix.len() as i64,
            tpl_suffix_len: program.suffix.len() as i64,
            scale: 10i64.checked_pow(u32::from(spec.decimals)).ok_or("invalid parameter: decimals")?,
            min_fill: c.min_fill,
            tip: c.tip.unwrap_or(0),
            active_from: c.active_from.unwrap_or(0),
            level_size: c.level_size,
            total: amount,
            amount_left: amount,
            extension_commitment: spec.extension_commitment,
            table: c.table.clone(),
        };
        spec.curve = Some(GenesisCurve { state, custody: c.custody, carrier: c.carrier.unwrap_or(spec.carrier) });
    }
    if let Some(l) = &r.lock {
        let key = spec.funding.first().ok_or("invalid parameter: no funding")?.owner_pubkey;
        let lock = kob_protocol::creator_lock::CreatorLock::new(l.until, key).map_err(|e| format!("invalid parameter: {e}"))?;
        if r.curve.as_ref().is_some_and(|c| c.custody == l.holder) {
            return Err("invalid parameter: the creator lock and the curve name the same holder".into());
        }
        let h =
            spec.holders.get_mut(l.holder).ok_or_else(|| format!("invalid parameter: lock holder {} is not a holder", l.holder))?;
        if h.owner_scheme != issue::SCHEME_P2PK_SCHNORR || h.owner != key {
            return Err("invalid parameter: the creator lock takes a holder of the funding key (owner scheme 0)".into());
        }
        spec.lock = Some(lock);
        spec.lock_kind = l.kind;
        let authority = spec.lock_authority().map_err(|e| format!("invalid parameter: {e}"))?.expect("a lock");
        let h = spec.holders.get_mut(l.holder).expect("checked above");
        h.owner = authority;
        h.owner_scheme = issue::SCHEME_P2SH;
        h.borrow_scheme = 0;
        h.borrow_guard = [0; 32];
    }
    Ok(spec)
}

/// Wraps a transaction of P2PK inputs as the shared `BuiltTx`.
///
/// `pubkeys` has one key per input. The result has P2PK plans, SIGHASH_ALL sign requests and the
/// fee report. `daa` holds the DAA scores of the inputs where known. The Schnorr sighash does not
/// commit to them, and `finalize` recomputes every digest from the JSON.
fn to_built(
    mut tx_json: TxJson,
    pubkeys: &[[u8; 32]],
    daa: &[u64],
    fee: u64,
    fee_rate: u64,
    change_output: Option<u32>,
    covenants: Vec<NewCovenant>,
) -> R<BuiltTx> {
    for (i, d) in daa.iter().enumerate() {
        tx_json.inputs[i].utxo.block_daa_score = *d;
    }
    let (unsigned, entries) = tx_json.to_tx().map_err(|e| e.to_string())?;

    // Mass of the transaction as it will be signed. Placeholder signatures have the final size.
    let dummy_sig = push_data(&[[0u8; 64].as_slice(), &[SIGHASH_ALL]].concat());
    let mut measured = unsigned.clone();
    for i in measured.inputs.iter_mut() {
        i.signature_script = dummy_sig.clone();
    }
    let mass = tx::masses(&measured, &entries);
    let min_fee = tx::min_fee(&mass, fee_rate);
    if fee < min_fee {
        return Err(format!("internal: fee {fee} is below the minimum {min_fee}"));
    }

    let mut plans = vec![];
    let mut roles = vec![];
    let mut sign = vec![];
    for (i, pubkey) in pubkeys.iter().enumerate() {
        plans.push(SigPlan::P2pk { pubkey: *pubkey });
        roles.push("p2pk".to_string());
        sign.push(SignRequest {
            input_index: i,
            pubkey: *pubkey,
            sighash_type: SIGHASH_ALL,
            sighash: tx::sighash(&unsigned, &entries, i),
            redeem_script: None,
        });
    }
    Ok(BuiltTx {
        tx: tx_json,
        plans,
        roles,
        sign,
        fee: FeeReport { fee, min_fee, fee_rate, fee_mode: tx::FeeMode::Relay, mass, change_output },
        covenants,
        taker_token_outputs: vec![],
    })
}

/// The preparation and the genesis of `plan` as `BuiltTx`, with the DAA scores of the funding.
fn to_builts(plan: &CreationPlan, funding: &[KeyUtxo]) -> R<(BuiltTx, BuiltTx)> {
    let rate = plan.genesis.spec.fee_rate;
    let p = &plan.prep;
    let keys: Vec<[u8; 32]> = funding.iter().map(|f| f.pubkey).collect();
    let daa: Vec<u64> = funding.iter().map(|f| f.utxo.block_daa_score).collect();
    let prep = to_built(TxJson::from_tx(&p.tx, &p.entries), &keys, &daa, p.fee, rate, p.change.map(|(i, _)| i as u32), vec![])?;
    let g = &plan.genesis;
    let maker = g.spec.funding[0].owner_pubkey;
    let mut covenants = vec![NewCovenant {
        outputs: (0..g.states.len() as u32).collect(),
        authorizing_input: 0,
        covenant_id: g.covenant_id.as_bytes(),
        template: Some(g.spec.program.template_id()),
    }];
    if let Some(c) = &g.curve {
        covenants.push(NewCovenant {
            outputs: vec![c.output as u32],
            authorizing_input: 0,
            covenant_id: c.covenant_id.as_bytes(),
            template: Some(TemplateId::KobCurveAsk),
        });
    }
    let genesis = to_built(TxJson::from_tx(&g.tx, &g.entries), &[maker], &[], g.fee, rate, None, covenants)?;
    Ok((prep, genesis))
}

/// Plans, verifies and describes a fixed-supply KCC-20 creation, see the module docs.
pub fn issue(spec_json: &str) -> R<String> {
    let req: IssueRequest = serde_json::from_str(spec_json).map_err(|e| format!("spec: {e}"))?;
    check_display(&req)?;
    let spec = to_spec(&req, req.fee_rate.unwrap_or(DEFAULT_FEE_RATE))?;
    let plan = build_creation(&spec).map_err(|e| e.to_string())?;
    // Verifies both transactions, the KCC-23 binding, the covenant context of the genesis group,
    // the covenant id, the exact scripts, the supply, the storage-mass commitments, the mass bounds
    // and the owner-scheme-0x04 self-test. Script execution follows in `validate` once signed.
    plan.verify().map_err(|e| e.to_string())?;
    let (prep, built) = to_builts(&plan, &req.funding)?;
    let g = &plan.genesis;

    let token = TokenInfo {
        covenant_id: g.covenant_id.as_bytes(),
        program: g.program.name,
        template_hash: g.program.template_hash,
        extension_commitment: spec.extension_commitment,
        name: spec.name.clone(),
        ticker: spec.ticker.clone(),
        decimals: spec.decimals,
        supply: spec.supply,
        carrier: spec.carrier,
        outputs: g
            .states
            .iter()
            .enumerate()
            .map(|(i, s)| TokenOutput {
                index: i as u32,
                amount: s.amount,
                owner: s.owner,
                owner_scheme: s.owner_scheme,
                borrow_scheme: s.borrow_scheme,
                borrow_guard: s.borrow_guard,
            })
            .collect(),
    };
    let docs = Docs {
        supply: plan.supply_json(),
        metadata: g.metadata_json(),
        registry_entry: g.registry_entry(),
        launch_proof: serde_json::to_value(plan.launch_proof()).map_err(|e| e.to_string())?,
    };
    let declaration = Declaration { json: plan.prep.metadata.json(), payload: plan.prep.tx.payload.clone(), funding: plan.prep.value };
    let curve = g.curve.as_ref().map(|c| CurveOut {
        covenant_id: c.covenant_id.as_bytes(),
        output: c.output as u32,
        custody: c.custody as u32,
        carrier: g.tx.outputs[c.output].value,
        state: AnyState::KobCurveAsk(c.state.clone()),
    });
    let auto = spec.lock.and_then(|l| kob_protocol::lock_auto::AutoLock::new(l, spec.program.template_id()).ok());
    let lock = spec.lock.map(|l| {
        let auto = auto.filter(|_| spec.lock_kind == kob_protocol::creator_lock::LockKind::Auto);
        LockOut {
            info: l,
            script: auto.map_or_else(|| l.script(), |a| a.script()),
            authority: auto.map_or_else(|| l.authority(), |a| a.authority()),
            holder: req.lock.as_ref().map(|x| x.holder as u32).unwrap_or(0),
            kind: spec.lock_kind,
            coin_output: auto.and_then(|a| {
                let spk = a.spk();
                g.tx.outputs.iter().position(|o| o.covenant.is_none() && o.script_public_key == spk).map(|k| k as u32)
            }),
        }
    });
    let result = IssueResult { prep, built, declaration, token, docs, curve, lock, warnings: plan.warnings().to_vec() };
    serde_json::to_string(&result).map_err(|e| e.to_string())
}

/// Constants and rules of the issuance flow, so the UI does not hard-code them.
pub fn issue_limits() -> R<String> {
    let limits = json!({
        "maxSupply": MAX_SUPPLY.to_string(),
        "maxGenesisOutputs": MAX_GENESIS_OUTPUTS,
        "defaultCarrier": DEFAULT_CARRIER.to_string(),
        "defaultFeeRate": DEFAULT_FEE_RATE.to_string(),
        "minFeeRate": MIN_FEE_RATE.to_string(),
        // per-transaction limits (rusty-kaspa v2.1.0 relay = block limits) and the default share filled
        "txMassLimits": {
            "compute": TX_MASS_LIMITS.compute.to_string(),
            "transient": TX_MASS_LIMITS.transient.to_string(),
            "storage": TX_MASS_LIMITS.storage.to_string(),
        },
        "massMarginPercent": DEFAULT_MASS_MARGIN_PERCENT,
        "maxTokenInputs": ISSUE_MAX_TOKEN_INPUTS,
        "maxTokenOutputs": ISSUE_MAX_TOKEN_OUTPUTS,
        "maxDecimals": MAX_DECIMALS,
        "ticker": { "minLength": 2, "maxLength": 12, "pattern": "^[A-Z0-9]{2,12}$" },
        "name": { "minLength": 1, "maxLength": MAX_NAME_CHARS },
        "maxDisplayChars": MAX_DISPLAY_CHARS,
        // Limit of the declaration payload, codec byte included. It covers the name, symbol,
        // decimals and the optional fields.
        "maxMetadataBytes": kcc23::MAX_TOKEN_PAYLOAD,
        "ownerSchemes": OWNER_SCHEMES_ENABLED,
        "covenantOwnerScheme": issue::SCHEME_COVENANT_ID,
        // The standalone 3 / 3 reference program. It is issued only when the request names
        // `"program": "3x3"`.
        "program": "KCC20Ref",
        "registryTemplateId": REGISTRY_TEMPLATE_ID,
        // The published public-mint build of the reference, which is the default issuance.
        "publicMint": { "program": "KCC20PublicMint", "registryTemplateId": REGISTRY_TEMPLATE_ID_PUBLIC_MINT, "maxTokenInputs": 3, "maxTokenOutputs": 3 },
        "extensionClass": EXTENSION_CLASS,
        "extensionCommitment": hex(&EXTENSION_FIXED_SUPPLY),
    });
    serde_json::to_string(&limits).map_err(|e| e.to_string())
}

/// Verifies a KCC-23 launch proof and returns the declaration bound to its covenant id.
///
/// The proof is `kob-kcc23-proof/1` JSON. The result is `{covenantId, preparationTxid,
/// genesisTxid, json, token: {name, symbol, decimals, description, image, image_hash, website, x,
/// telegram, issues}}`. The ids are recomputed here whoever supplied the proof, and an error means
/// the proof does not bind a declaration to that id.
pub fn kcc23_verify(proof_json: &str) -> R<String> {
    let proof: kcc23::LaunchProof = serde_json::from_str(proof_json).map_err(|e| format!("proof: {e}"))?;
    let v = proof.verify()?;
    serde_json::to_string(&v).map_err(|e| e.to_string())
}

/// Decodes a preparation payload (hex) under KCC-23 and the KOB token convention.
///
/// The result is `{json, token}`, and an error names why the payload is not a declaration.
/// Decoding binds nothing. Only [`kcc23_verify`] ties a declaration to a covenant id.
pub fn kcc23_decode(payload_hex: &str) -> R<String> {
    let payload = json::from_hex(payload_hex)?;
    let (text, obj) = kcc23::decode_limited(&payload, kcc23::MAX_READ_PAYLOAD).map_err(|e| e.to_string())?;
    serde_json::to_string(&json!({ "json": text, "token": kcc23::TokenDeclaration::from_object(&obj) })).map_err(|e| e.to_string())
}
