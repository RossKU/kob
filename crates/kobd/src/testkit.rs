//! Test support: an in-memory node, fixtures, a chain world and a database snapshot.
//!
//! It contains:
//!
//! - an in-memory node that speaks the `ChainSource` contract, including reorgs, pruning errors
//!   and IBD,
//! - fixtures and a chain world built on the `kob-protocol` builders (real protocol v3 artifacts,
//!   real KCC-20 programs, real covenant ids, transactions validated by the rusty-kaspa script
//!   engine),
//! - a deterministic database snapshot for equality checks (incremental vs rebuild).
//!
//! The fixtures count in base units like the protocol's own (`kob-protocol/tests/common`). The
//! fixture token has [`SCALE`] = 1 000 base units per whole token ([`WHOLE`]). Prices and tips are
//! sompi per whole token, amounts are whole tokens times [`WHOLE`], and every order's minimum fill
//! is one whole token.
//!
//! The module is compiled into the library, because it is small and has no extra dependencies. So
//! both unit tests and the integration tests under `tests/` can use it. It is not part of the
//! supported API.

use crate::hex::{Hash32, HexBytes};
use crate::rpc::types::*;
use crate::rpc::{ChainSource, RpcError};
use kob_protocol::artifacts::{template, token_template, TemplateId};
use kob_protocol::build::*;
use kob_protocol::defaults::tips;
use kob_protocol::family::Family;
use kob_protocol::payload::Record;
use kob_protocol::state::*;
use kob_protocol::tx::*;
use rusqlite::Connection;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

/// Deterministic pseudo-random 32-byte value.
pub fn h(tag: &str, n: u64) -> Hash32 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(tag.as_bytes());
    hasher.update(&n.to_le_bytes());
    Hash32(*hasher.finalize().as_bytes())
}

// ---------------------------------------------------------------------------------------------
// fixtures (the shapes of the protocol's own test fixtures)

/// Sompi per KAS.
pub const KAS: u64 = 100_000_000;
/// The KAS carrier of a fixture token UTXO, sompi.
pub const CARRIER: u64 = 10 * KAS;
/// The delivery carrier of the fixture orders, sompi.
pub const DC: i64 = 10 * KAS as i64;
/// The exit carrier of the fixture if-done entries, sompi.
pub const EC: i64 = 10 * KAS as i64;
/// Base units per whole fixture token (the fixtures' `scale`).
pub const SCALE: i64 = 1_000;
/// One whole fixture token in base units: the fixtures count amounts in whole tokens (`n * WHOLE`).
pub const WHOLE: i64 = SCALE;
/// Priority tip, sompi per whole token.
pub const TIP: i64 = 100_000;
/// A far expiry, DAA.
pub const EXPIRY: i64 = 400_000_000;
/// An expiry no test chain reaches, DAA.
pub const NO_EXPIRY: i64 = 499_999_999_999;
/// The covenant id of the fixture token.
pub const TOKEN_COV: [u8; 32] = [0x70; 32];
/// The extension commitment of the fixture token.
pub const EXT: [u8; 32] = [0xee; 32];
/// A fixture price of 2.50 KAS per whole token, sompi.
pub const P250: i64 = 250_000_000;
/// A fixture price of 2.60 KAS per whole token, sompi.
pub const P260: i64 = 260_000_000;
/// A fixture price of 2.45 KAS per whole token, sompi.
pub const P245: i64 = 245_000_000;

/// Key number of the first maker.
pub const MAKER_A: u8 = 1;
/// Key number of the second maker.
pub const MAKER_B: u8 = 2;
/// Key number of the taker.
pub const TAKER: u8 = 4;
/// Key number of the matcher.
pub const MATCHER: u8 = 5;
/// Key number of the keeper.
pub const KEEPER: u8 = 6;
/// A spare key number, kept in step with `kob-protocol/tests/common`.
pub const SPARE: u8 = 7;

/// The secret key of test key `n`.
pub fn sk(n: u8) -> [u8; 32] {
    [n; 32]
}

/// The public key of test key `n`.
pub fn pk(n: u8) -> [u8; 32] {
    pubkey_of(&sk(n)).unwrap()
}

/// Every test key, public key to secret key.
pub fn keys() -> BTreeMap<[u8; 32], [u8; 32]> {
    (1..=40u8).map(|n| (pk(n), sk(n))).collect()
}

/// The template hash and the prefix and suffix lengths of a token program.
pub fn tok_fields(tpl: TemplateId) -> ([u8; 32], i64, i64) {
    if tpl.is_artifact() {
        let t = template(tpl);
        (t.hash, t.prefix.len() as i64, t.suffix.len() as i64)
    } else {
        let t = token_template(tpl);
        (t.hash, t.prefix.len() as i64, t.suffix.len() as i64)
    }
}

/// The refund tip of the order kind `tpl`.
pub fn rtip(tpl: TemplateId) -> i64 {
    tips(tpl).unwrap().refund_tip as i64
}

/// The keeper tip of the order kind `tpl`.
pub fn ktip(tpl: TemplateId) -> i64 {
    tips(tpl).unwrap().keeper_tip as i64
}

/// The token program the fixtures use.
pub const T3: TemplateId = TemplateId::Kcc20Ref;
/// The KRON token program of the KRON fixtures, and their token covenant id.
pub const K3: TemplateId = TemplateId::KronToken2433;
/// The covenant id of the KRON fixture token.
pub const TOKEN_COV_KRON: [u8; 32] = [0x71; 32];

/// Limit ask of 10 whole tokens at `price` (sompi per whole token), minimum fill one whole token.
pub fn ask(maker: u8, price: i64) -> AskState {
    let (hh, p, s) = tok_fields(T3);
    AskState {
        maker: pk(maker),
        token_cov_id: TOKEN_COV,
        token_tpl_hash: hh,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        scale: SCALE,
        min_fill: WHOLE,
        price,
        tip: TIP,
        tif: 0,
        active_from: 0,
        expiry_daa: EXPIRY,
        refund_tip: rtip(T3),
        interval: 0,
        max_fill: 0,
        slope: 0,
        price_end: 0,
        decay_step: 1_000,
        amount_left: 10 * WHOLE,
        extension_commitment: EXT,
    }
}

/// Limit bid at `price` (sompi per whole token), minimum fill one whole token.
///
/// Its quantity is the escrow it is placed with.
pub fn bid(maker: u8, price: i64) -> BidState {
    let (hh, p, s) = tok_fields(T3);
    BidState {
        maker: pk(maker),
        token_cov_id: TOKEN_COV,
        token_tpl_hash: hh,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        extension_commitment: EXT,
        scale: SCALE,
        min_fill: WHOLE,
        price,
        tip: TIP,
        tif: 0,
        active_from: 0,
        expiry_daa: EXPIRY,
        refund_tip: rtip(T3),
        reserve: 0,
        delivery_carrier: DC,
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

/// OCO sell: take-profit 3.00, stop 2.00 (KAS per whole token) with the default 3% band opening
/// over 300 DAA, 10 whole tokens. It is triggered by evidence of at least one base unit.
pub fn cond_ask(maker: u8) -> CondAskState {
    let (hh, p, s) = tok_fields(T3);
    CondAskState {
        maker: pk(maker),
        token_cov_id: TOKEN_COV,
        token_tpl_hash: hh,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        scale: SCALE,
        min_fill: WHOLE,
        tip: TIP,
        active_from: 0,
        expiry_daa: EXPIRY,
        refund_tip: rtip(T3),
        tp_price: 300_000_000,
        stop_price: 200_000_000,
        slip_bps: 300,
        trail_step: 0,
        trail_gap: 0,
        trail_wait: 0,
        min_touch: 1,
        min_rest_daa: 600,
        armed: 0,
        band_daa: 300,
        keeper_tip: ktip(T3),
        amount_left: 10 * WHOLE,
        parent: [0; 32],
        rpt_price: 0,
        rpt_until: 0,
        extension_commitment: EXT,
    }
}

/// Buy OCO: limit leg 2.00, buy-stop 3.00 (KAS per whole token) with the default 3% band over 300
/// DAA, 10 whole tokens.
pub fn cond_bid(maker: u8) -> CondBidState {
    let (hh, p, s) = tok_fields(T3);
    CondBidState {
        maker: pk(maker),
        token_cov_id: TOKEN_COV,
        token_tpl_hash: hh,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        extension_commitment: EXT,
        scale: SCALE,
        min_fill: WHOLE,
        tip: TIP,
        active_from: 0,
        expiry_daa: EXPIRY,
        refund_tip: rtip(T3),
        delivery_carrier: DC,
        tp_price: 200_000_000,
        stop_price: 300_000_000,
        slip_bps: 300,
        trail_step: 0,
        trail_gap: 0,
        trail_wait: 0,
        min_touch: 1,
        min_rest_daa: 600,
        amount_left: 10 * WHOLE,
        armed: 0,
        band_daa: 300,
        keeper_tip: ktip(T3),
        parent: [0; 32],
        rpt_price: 0,
        rpt_pre: 0,
        rpt_until: 0,
        mode: 0,
        recv_threshold: 0,
        topup_tip: 0,
        bought: 0,
    }
}

/// The exit every buy-first fixture commits to: OCO take-profit 3.00 / stop 2.20, GTC.
pub fn ifd_exit(maker: u8) -> CondAskState {
    CondAskState { stop_price: 220_000_000, expiry_daa: NO_EXPIRY, ..cond_ask(maker) }
}

/// Buy-first IFO entry at 2.60 (KAS per whole token) for `n` whole tokens (`n * WHOLE` base
/// units), minimum fill one whole token.
pub fn ifd_bid(maker: u8, n: i64) -> IfdBidState {
    let (hh, p, s) = tok_fields(T3);
    IfdBidState {
        maker: pk(maker),
        token_cov_id: TOKEN_COV,
        token_tpl_hash: hh,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        extension_commitment: EXT,
        scale: SCALE,
        amount_left: n * WHOLE,
        price: P260,
        tip: TIP,
        active_from: 0,
        expiry_daa: EXPIRY,
        refund_tip: rtip(T3),
        delivery_carrier: DC,
        exit_carrier: EC,
        min_fill: WHOLE,
        entry_stop: 0,
        band_daa: 300,
        min_touch: 1,
        min_rest_daa: 600,
        keeper_tip: ktip(T3),
        armed: 0,
        rpt_amount: 0,
        exit_state: IfdBidState::commit_exit(&ifd_exit(maker)),
    }
}

/// The exit every sell-first fixture commits to: buy-back limit 2.40 / buy-stop 2.80, GTC.
pub fn ifda_exit(maker: u8) -> CondBidState {
    CondBidState { tp_price: 240_000_000, stop_price: 280_000_000, expiry_daa: NO_EXPIRY, ..cond_bid(maker) }
}

/// Sell-first IFO entry at 2.50 (KAS per whole token), 10 whole tokens, prefund 0.5 KAS per whole
/// token, minimum fill one whole token.
pub fn ifd_ask(maker: u8) -> IfdAskState {
    let (hh, p, s) = tok_fields(T3);
    IfdAskState {
        maker: pk(maker),
        token_cov_id: TOKEN_COV,
        token_tpl_hash: hh,
        tpl_prefix_len: p,
        tpl_suffix_len: s,
        scale: SCALE,
        price: P250,
        tip: TIP,
        active_from: 0,
        expiry_daa: EXPIRY,
        refund_tip: rtip(T3),
        prefund: KAS as i64 / 2,
        exit_carrier: EC,
        min_fill: WHOLE,
        entry_stop: 0,
        band_daa: 300,
        min_touch: 1,
        min_rest_daa: 600,
        keeper_tip: ktip(T3),
        armed: 0,
        amount_left: 10 * WHOLE,
        rpt_amount: 0,
        exit_state: IfdAskState::commit_exit(&ifda_exit(maker)),
        exit_mode: 0,
        exit_recv_threshold: 0,
        exit_topup_tip: 0,
    }
}

/// A KCC-20 fixture as the same order of the KRON family: the KRON token and program, no extension
/// commitment, the KRON keeper tips, and (if-done entries) the exit re-committed as a KRON exit.
pub fn kron(s: AnyState) -> AnyState {
    let (hh, p, x) = tok_fields(K3);
    let kt = |tip: i64| if tip == ktip(T3) { ktip(K3) } else { tip };
    macro_rules! retoken {
        ($s:expr) => {{
            let mut s = $s;
            s.token_cov_id = TOKEN_COV_KRON;
            s.token_tpl_hash = hh;
            s.tpl_prefix_len = p;
            s.tpl_suffix_len = x;
            // The KCC-20 default tip becomes the KRON default. A deliberate tip (0, huge) is kept.
            if s.refund_tip == rtip(T3) {
                s.refund_tip = rtip(K3);
            }
            s
        }};
    }
    match s.into_family(Family::Kcc20) {
        AnyState::KobAsk(a) => AnyState::KobAskKron(AskState { extension_commitment: [0; 32], ..retoken!(a) }),
        AnyState::KobBid(b) => AnyState::KobBidKron(BidState { extension_commitment: [0; 32], ..retoken!(b) }),
        AnyState::KobCondAsk(c) => {
            AnyState::KobCondAskKron(CondAskState { extension_commitment: [0; 32], keeper_tip: kt(c.keeper_tip), ..retoken!(c) })
        }
        AnyState::KobCondBid(c) => {
            AnyState::KobCondBidKron(CondBidState { extension_commitment: [0; 32], keeper_tip: kt(c.keeper_tip), ..retoken!(c) })
        }
        AnyState::KobIfdBid(i) => {
            let exit = match kron(AnyState::KobCondAsk(i.exit().expect("fixture exit"))) {
                AnyState::KobCondAskKron(e) => e,
                _ => unreachable!(),
            };
            AnyState::KobIfdBidKron(IfdBidState {
                extension_commitment: [0; 32],
                keeper_tip: kt(i.keeper_tip),
                exit_state: IfdBidState::commit_exit(&exit),
                ..retoken!(i)
            })
        }
        AnyState::KobIfdAsk(i) => {
            let exit = match kron(AnyState::KobCondBid(i.exit().expect("fixture exit"))) {
                AnyState::KobCondBidKron(e) => e,
                _ => unreachable!(),
            };
            AnyState::KobIfdAskKron(IfdAskState {
                keeper_tip: kt(i.keeper_tip),
                exit_state: IfdAskState::commit_exit_for(Family::Kron, &exit),
                ..retoken!(i)
            })
        }
        r => r.into_family(Family::Kron),
    }
}

// ---------------------------------------------------------------------------------------------
// wire conversion

fn unhex(s: &str) -> Vec<u8> {
    crate::hex::decode(s).expect("hex")
}

/// A transaction as the node's VSPC v2 reports an accepted one (`High` verbosity).
pub fn wire_tx(t: &TxJson) -> Tx {
    Tx {
        inputs: t
            .inputs
            .iter()
            .map(|i| TxInput {
                previous_outpoint: Outpoint { transaction_id: Hash32(i.transaction_id), index: i.index },
                signature_script: HexBytes(i.signature_script.clone()),
                sequence: Some(i.sequence),
                verbose_data: Some(InputVerbose {
                    utxo_entry: Some(SpentUtxo {
                        amount: Some(i.utxo.amount),
                        script_public_key: HexBytes(unhex(&i.utxo.script_public_key)),
                        block_daa_score: None, // the real node reports null here
                        covenant_id: i.utxo.covenant_id.map(Hash32),
                    }),
                }),
            })
            .collect(),
        outputs: t
            .outputs
            .iter()
            .map(|o| TxOutput {
                value: o.value,
                script_public_key: HexBytes(unhex(&o.script_public_key)),
                covenant: o
                    .covenant
                    .as_ref()
                    .map(|c| CovenantBinding { authorizing_input: c.authorizing_input as u32, covenant_id: Hash32(c.covenant_id) }),
            })
            .collect(),
        payload: HexBytes(t.payload.clone()),
        verbose_data: TxVerbose { transaction_id: Hash32(t.id), block_time: 0, block_hash: None },
        version: Some(t.version),
        lock_time: Some(t.lock_time),
        subnetwork_id: Some(HexBytes(t.subnetwork_id.clone())),
        gas: Some(t.gas),
    }
}

/// A non-KOB transaction (plain P2PK payment, unrelated covenant, ...) for noise in blocks.
pub fn noise_tx(salt: u64, covenant: bool) -> Tx {
    let mut out = TxOutput { value: 1_000, script_public_key: HexBytes(vec![0, 0, 0x20, 2, 0xac]), covenant: None };
    if covenant {
        out.covenant = Some(CovenantBinding { authorizing_input: 0, covenant_id: h("other-covenant", salt) });
    }
    let mut t = Tx {
        inputs: vec![TxInput {
            previous_outpoint: Outpoint { transaction_id: h("noise", salt), index: 0 },
            signature_script: HexBytes(vec![0x41; 65]),
            sequence: Some(0),
            verbose_data: Some(InputVerbose {
                utxo_entry: Some(SpentUtxo {
                    amount: Some(2_000),
                    script_public_key: HexBytes(vec![0, 0, 0x20, 1, 0xac]),
                    block_daa_score: None,
                    covenant_id: None,
                }),
            }),
        }],
        outputs: vec![out],
        payload: HexBytes(vec![]),
        verbose_data: TxVerbose::default(),
        // A covenant output needs a v1 transaction.
        version: Some(covenant as u16),
        lock_time: Some(0),
        subnetwork_id: Some(HexBytes(vec![0; 20])),
        gas: Some(0),
    };
    // Its real id (a node other than the primary is checked against it).
    t.verbose_data.transaction_id = crate::rpc::verify::tx_id(&t).expect("every field");
    t
}

// ---------------------------------------------------------------------------------------------
// the chain world: builds, signs, validates and tracks real transactions

/// Builds and signs real transactions with the protocol builders and tracks the DAA score of
/// every output, so follow-up requests carry the UTXO daa the chain reports.
pub struct World {
    keys: BTreeMap<[u8; 32], [u8; 32]>,
    counter: std::cell::Cell<u64>,
    daa: std::cell::RefCell<HashMap<[u8; 32], u64>>,
    /// Validate every built transaction with the script engine (default on).
    pub validate: bool,
}

impl Default for World {
    fn default() -> Self {
        World::new()
    }
}

impl World {
    /// A world with the test keys and no transactions.
    pub fn new() -> World {
        World { keys: keys(), counter: std::cell::Cell::new(0), daa: std::cell::RefCell::new(HashMap::new()), validate: true }
    }

    fn next(&self) -> u64 {
        self.counter.set(self.counter.get() + 1);
        self.counter.get()
    }

    /// A synthetic funding coin of `key`.
    pub fn coin(&self, key: u8, kas: u64) -> KeyUtxo {
        let n = self.next();
        KeyUtxo {
            utxo: Utxo { transaction_id: h("coin", n).0, index: 0, amount: kas * KAS, block_daa_score: 10, covenant_id: None },
            pubkey: pk(key),
        }
    }

    /// A synthetic P2PK-owned KCC-20 token UTXO.
    pub fn token(&self, key: u8, amount: i64) -> TokenUtxo {
        self.token_for(Family::Kcc20, key, amount)
    }

    /// A synthetic key-owned token UTXO of a family (KRON: address presence, `id_type` 3).
    pub fn token_for(&self, fam: Family, key: u8, amount: i64) -> TokenUtxo {
        let n = self.next();
        let cov = if fam == Family::Kron { TOKEN_COV_KRON } else { TOKEN_COV };
        TokenUtxo {
            utxo: Utxo { transaction_id: h("tok", n).0, index: 0, amount: CARRIER, block_daa_score: 10, covenant_id: Some(cov) },
            state: TokenState::user(fam, amount, pk(key), EXT),
        }
    }

    /// Build, sign, (validate) and return a signed transaction.
    pub fn sign(&self, action: &Action) -> SignedTx {
        let built = build(action).unwrap_or_else(|e| panic!("build: {e}"));
        self.finish(&built)
    }

    /// Like [`World::sign`], `None` when the builder refuses the request (random traffic
    /// generators).
    pub fn try_sign(&self, action: &Action) -> Option<SignedTx> {
        build(action).ok().map(|b| self.finish(&b))
    }

    /// Signs and finalizes a built transaction, and validates it when [`World::validate`] is on.
    pub fn finish(&self, built: &BuiltTx) -> SignedTx {
        let sigs = sign_locally(built, &self.keys).unwrap();
        let signed = finalize(built, &sigs, FinalizeOptions::default()).unwrap_or_else(|e| panic!("finalize: {e}"));
        if self.validate {
            kob_protocol::verify::validate_signed(&signed).unwrap_or_else(|e| panic!("engine rejected the transaction: {e}"));
        }
        signed
    }

    /// Include transactions in a new chain block of `node`; remembers the block's DAA per output.
    pub fn include(&self, node: &MockNode, txs: &[&SignedTx]) -> Hash32 {
        let daa = node.tip_daa() + 1;
        for t in txs {
            self.daa.borrow_mut().insert(t.tx.id, daa);
        }
        node.push_block(txs.iter().map(|t| wire_tx(&t.tx)).collect())
    }

    /// Same, with extra unrelated transactions in the block.
    pub fn include_with(&self, node: &MockNode, txs: &[&SignedTx], extra: Vec<Tx>) -> Hash32 {
        let daa = node.tip_daa() + 1;
        for t in txs {
            self.daa.borrow_mut().insert(t.tx.id, daa);
        }
        let mut all: Vec<Tx> = txs.iter().map(|t| wire_tx(&t.tx)).collect();
        all.extend(extra);
        node.push_block(all)
    }

    /// Remember the DAA of transactions placed in a block by other means (reorg blocks).
    pub fn note_daa(&self, txs: &[&SignedTx], daa: u64) {
        for t in txs {
            self.daa.borrow_mut().insert(t.tx.id, daa);
        }
    }

    /// The output `idx` of a signed transaction as a spendable UTXO.
    pub fn utxo(&self, t: &SignedTx, idx: usize) -> Utxo {
        let o = &t.tx.outputs[idx];
        Utxo {
            transaction_id: t.tx.id,
            index: idx as u32,
            amount: o.value,
            block_daa_score: *self.daa.borrow().get(&t.tx.id).expect("transaction was not included in a block"),
            covenant_id: o.covenant.as_ref().map(|c| c.covenant_id),
        }
    }

    /// The output `idx` of `t` as an order UTXO with `state`.
    pub fn order<S>(&self, t: &SignedTx, idx: usize, state: S) -> OrderUtxo<S> {
        OrderUtxo { utxo: self.utxo(t, idx), state }
    }

    /// The output `idx` of `t` as a token UTXO with `state`.
    pub fn token_at(&self, t: &SignedTx, idx: usize, state: impl Into<TokenState>) -> TokenUtxo {
        TokenUtxo { utxo: self.utxo(t, idx), state: state.into() }
    }

    /// The covenant id of output `idx`.
    pub fn cov(&self, t: &SignedTx, idx: usize) -> Hash32 {
        Hash32(t.tx.outputs[idx].covenant.as_ref().expect("covenant output").covenant_id)
    }

    /// A create-order request (the maker's tokens are a fresh synthetic coin).
    pub fn create(&self, order: AnyState, value: u64, maker: u8, token_amount: i64) -> CreateOrder {
        let tokens = if order.holds_tokens() { vec![self.token_for(order.family(), maker, token_amount)] } else { vec![] };
        CreateOrder {
            order,
            value,
            tokens,
            token_carrier: CARRIER,
            funding: vec![self.coin(maker, 1_000)],
            change: None,
            lock_time: 0,
            deadline: None,
            records: vec![],
            fee: FeeOptions::default(),
        }
    }

    /// Sign a plain create of `order` (the maker's tokens are a fresh synthetic coin).
    pub fn create_tx(&self, order: AnyState, value: u64, maker: u8, token_amount: i64) -> SignedTx {
        let req = self.create(order, value, maker, token_amount);
        self.sign(&Action::CreateOrder(req))
    }

    /// A stray: tokens sent to an order's covenant id outside the protocol. Built with the real
    /// `SendTokens` builder and re-targeted at the order id (owner scheme 0x04) before signing.
    pub fn stray(&self, order_cov: Hash32, amount: i64, sender: u8) -> SignedTx {
        self.stray_for(Family::Kcc20, order_cov, amount, sender)
    }

    /// [`World::stray`] for a token family (KRON: the recipient is re-targeted to `id_type` 2).
    pub fn stray_for(&self, fam: Family, order_cov: Hash32, amount: i64, sender: u8) -> SignedTx {
        self.stray_with_payload(fam, order_cov, amount, sender, None)
    }

    /// [`World::stray_for`] carrying a payload. Anyone can put one on a token transfer, a KCC-23
    /// declaration for example.
    pub fn stray_with_payload(&self, fam: Family, order_cov: Hash32, amount: i64, sender: u8, payload: Option<Vec<u8>>) -> SignedTx {
        let tok = self.token_for(fam, sender, amount + 5);
        let coin = self.coin(sender, 100);
        let (cov, program) = if fam == Family::Kron { (TOKEN_COV_KRON, K3) } else { (TOKEN_COV, T3) };
        let req = SendTokens {
            token: TokenRef { covenant_id: cov, program },
            tokens: vec![tok],
            recipients: vec![TokenRecipient { pubkey: pk(30), amount, carrier: CARRIER }],
            token_change: Some(pk(sender)),
            token_change_carrier: CARRIER,
            funding: vec![coin],
            records: vec![],
            change: None,
            fee: FeeOptions::default(),
        };
        let mut built = build(&Action::SendTokens(req)).unwrap();
        let tpl = token_template(program);
        let from = TokenState::user(fam, amount, pk(30), EXT);
        let to = TokenState::custody(fam, amount, order_cov.0, EXT);
        let from_spk = spk_to_string(&from.spk_with(tpl));
        let to_spk = spk_to_string(&to.spk_with(tpl));
        let out = built.tx.outputs.iter_mut().find(|o| o.script_public_key == from_spk).expect("recipient output");
        out.script_public_key = to_spk;
        let mut patched = false;
        for p in built.plans.iter_mut() {
            match (p, &from, &to) {
                (SigPlan::TokenLeader { next_states, .. }, TokenState::Kcc20(f), TokenState::Kcc20(t)) => {
                    for s in next_states.iter_mut().filter(|s| *s == f) {
                        *s = t.clone();
                        patched = true;
                    }
                }
                (SigPlan::KronToken { next_states, .. }, TokenState::Kron(f), TokenState::Kron(t)) => {
                    for s in next_states.iter_mut().filter(|s| *s == f) {
                        *s = t.clone();
                        patched = true;
                    }
                }
                _ => {}
            }
        }
        assert!(patched, "the leader authorises the recipient state");
        if let Some(p) = payload {
            // The payload is paid for by mass, so the fee comes out of the recipient's carrier.
            let to_spk = spk_to_string(&TokenState::custody(fam, amount, order_cov.0, EXT).spk_with(token_template(program)));
            built.tx.outputs.iter_mut().find(|o| o.script_public_key == to_spk).expect("recipient output").value -= 5_000_000;
            built.tx.payload = p;
        }
        self.resign(built, true)
    }

    /// Recompute the sign requests of a built transaction whose outputs or plans were patched, then
    /// sign and finalize it (engine validation optional: a patched genesis is not consensus-valid).
    pub fn resign(&self, mut built: BuiltTx, validate: bool) -> SignedTx {
        let (tx, entries) = built.tx.to_tx().unwrap();
        for r in built.sign.iter_mut() {
            r.sighash = sighash(&tx, &entries, r.input_index);
        }
        built.tx = TxJson::from_tx(&tx, &entries);
        let sigs = sign_locally(&built, &self.keys).unwrap();
        let signed = finalize(&built, &sigs, FinalizeOptions::default()).unwrap_or_else(|e| panic!("finalize: {e}"));
        if validate && self.validate {
            kob_protocol::verify::validate_signed(&signed).unwrap_or_else(|e| panic!("engine rejected the transaction: {e}"));
        }
        signed
    }
}

// ---------------------------------------------------------------------------------------------
// in-memory node

#[derive(Clone)]
/// A block of the mock chain.
pub struct MBlock {
    /// The block hash.
    pub hash: Hash32,
    /// The parent block hash.
    pub parent: Hash32,
    /// The DAA score.
    pub daa: u64,
    /// The transactions the block accepts.
    pub txs: Vec<Tx>,
    /// A real header: `hash` is its hash (what a node other than the primary is checked against).
    pub header: kaspa_consensus_core::header::Header,
}

/// A real header of a mock chain block: `n` makes it unique.
fn mock_header(parent: Hash32, daa: u64, n: u64, ts: u64) -> kaspa_consensus_core::header::Header {
    use kaspa_consensus_core::header::{CompressedParents, Header};
    use kaspa_consensus_core::Hash;
    let parents = CompressedParents::try_from(vec![vec![Hash::from_bytes(parent.0)]]).expect("one level");
    Header::new_finalized(
        2,
        parents,
        Hash::from_bytes(h("hash-merkle", n).0),
        Hash::from_bytes(h("root", daa).0),
        Hash::from_bytes(h("utxo-commitment", n).0),
        ts,
        503_498_770,
        n,
        daa,
        kaspa_consensus_core::BlueWorkType::from_u64(daa),
        daa,
        Hash::from_bytes(h("pruning-point", 0).0),
    )
}

/// The time of a mock chain block at DAA 0 (Unix ms); each DAA after it is 100 ms later, unless
/// `MockNode::set_block_clock` says otherwise. It is in 2026-09, so a follower on the real clock
/// sees these blocks as weeks old: a follower of a `MockNode` with no block clock runs its clock
/// from here instead (`ChainSource::simulated_clock_ms`), so that its progress rule finds an
/// honest authority keeping up.
pub const MOCK_CLOCK_MS: u64 = 1_790_000_000_000;

impl MBlock {
    fn new(parent: Hash32, daa: u64, txs: Vec<Tx>, n: u64) -> MBlock {
        Self::stamped(parent, daa, txs, n, MOCK_CLOCK_MS + daa * 100)
    }

    fn stamped(parent: Hash32, daa: u64, txs: Vec<Tx>, n: u64, ts: u64) -> MBlock {
        let header = mock_header(parent, daa, n, ts);
        MBlock { hash: Hash32(header.hash.as_bytes()), parent, daa, txs, header }
    }
}

struct MockState {
    chain: Vec<MBlock>,
    side: HashMap<Hash32, MBlock>,
    forgotten: HashSet<Hash32>,
    retention_floor: usize,
    ibd: bool,
    synced: bool,
    network: String,
    added_cap: usize,
    fail: VecDeque<RpcError>,
    counter: u64,
    utxos: Vec<(String, AddressUtxo)>,
    vspc_calls: usize,
    /// A response carrying more transactions than this times out (a link slower than the chain).
    link_txs: Option<usize>,
    /// `(start hash, minConfirmationCount, timeout scale, answered)` of every VSPC request.
    vspc_log: Vec<(Hash32, Option<u64>, u32, bool)>,
    /// A VSPC answer takes this long to arrive (the round trip and transfer of a remote link, per
    /// connection).
    vspc_delay: std::time::Duration,
    /// Plus this long per transaction of the answer (the bandwidth of one connection).
    vspc_delay_per_tx: std::time::Duration,
    /// VSPC requests being answered now, and the most at once.
    vspc_in_flight: usize,
    vspc_max_in_flight: usize,
    /// `getVirtualChainFromBlock` (hashes only) calls.
    hash_calls: usize,
    /// Round trip of a `getVirtualChainFromBlock` (hashes) answer.
    hashes_delay: std::time::Duration,
    /// A reorg to apply before the VSPC request of this number: `(call, depth, new blocks)`.
    pending_reorg: Option<(usize, usize, Vec<Vec<Tx>>)>,
    /// Ignore a request's size limit (`VspcRequest::max_bytes`). The node answers whatever it
    /// holds, as a source without the transport check would. The default is to refuse a larger
    /// answer with `RpcError::TooLarge`, as the websocket transport does.
    ignore_size_limit: bool,
    /// Answers refused as too large.
    too_large: usize,
    /// `getVirtualChainFromBlock` with transaction ids.
    ids_calls: usize,
    /// VSPC answers remove first a block the store never had (a contradiction).
    contradict: bool,
    /// An older node without `getVirtualChainFromBlockV2`: it closes the connection on it.
    no_vspc_v2: bool,
    /// The follower asks at `Full` verbosity (`set_full_windows`).
    full_windows: bool,
    /// `getVirtualChainFromBlockV2` answers "RPC method not found".
    vspc_v2_not_found: bool,
    /// The header time of new blocks: `(DAA score, its time in Unix ms, ms per DAA)`. `None`: the
    /// fixed 2026-09 clock of 100 ms per DAA.
    block_clock: Option<(u64, u64, u64)>,
}

/// An in-memory node that answers the `ChainSource` calls from a scripted chain.
///
/// The tests shape the chain (blocks, reorgs, pruning) and the link (errors, delays, size limits).
pub struct MockNode {
    st: Mutex<MockState>,
}

/// DAA score of the anchor block of a default mock node (a realistic scale for the fixtures).
pub const ANCHOR_DAA: u64 = 1_000_000;

impl MockNode {
    /// A node with the anchor block at [`ANCHOR_DAA`].
    pub fn new(network: &str) -> Arc<MockNode> {
        Self::new_at(network, ANCHOR_DAA)
    }

    /// A node with the anchor block at `anchor_daa`.
    pub fn new_at(network: &str, anchor_daa: u64) -> Arc<MockNode> {
        let anchor = MBlock::new(Hash32::ZERO, anchor_daa, vec![], 0);
        Arc::new(MockNode {
            st: Mutex::new(MockState {
                chain: vec![anchor],
                side: HashMap::new(),
                forgotten: HashSet::new(),
                retention_floor: 0,
                ibd: false,
                synced: true,
                network: network.to_string(),
                added_cap: 2_480,
                fail: VecDeque::new(),
                counter: 1,
                utxos: vec![],
                vspc_calls: 0,
                link_txs: None,
                vspc_log: vec![],
                vspc_delay: std::time::Duration::ZERO,
                vspc_delay_per_tx: std::time::Duration::ZERO,
                vspc_in_flight: 0,
                vspc_max_in_flight: 0,
                hash_calls: 0,
                hashes_delay: std::time::Duration::ZERO,
                pending_reorg: None,
                ignore_size_limit: false,
                too_large: 0,
                ids_calls: 0,
                contradict: false,
                no_vspc_v2: false,
                full_windows: false,
                vspc_v2_not_found: false,
                block_clock: None,
            }),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&mut MockState) -> T) -> T {
        f(&mut self.st.lock().unwrap())
    }

    /// The anchor block, the first block of the chain.
    pub fn anchor(&self) -> Hash32 {
        self.with(|s| s.chain[0].hash)
    }

    /// The hash of the chain tip.
    pub fn tip(&self) -> Hash32 {
        self.with(|s| s.chain.last().unwrap().hash)
    }

    /// The DAA score of the chain tip.
    pub fn tip_daa(&self) -> u64 {
        self.with(|s| s.chain.last().unwrap().daa)
    }

    /// The hashes of the chain blocks, the anchor first.
    pub fn chain_hashes(&self) -> Vec<Hash32> {
        self.with(|s| s.chain.iter().map(|b| b.hash).collect())
    }

    /// The chain blocks, the anchor first.
    pub fn chain(&self) -> Vec<MBlock> {
        self.with(|s| s.chain.clone())
    }

    fn make_block(s: &mut MockState, parent: Hash32, daa: u64, txs: Vec<Tx>) -> MBlock {
        s.counter += 1;
        match s.block_clock {
            Some((d0, t0, per)) => MBlock::stamped(parent, daa, txs, s.counter, t0 + daa.saturating_sub(d0) * per),
            None => MBlock::new(parent, daa, txs, s.counter),
        }
    }

    /// Stamps the blocks pushed from now on: the next one at `next_ms` (Unix ms), each later one
    /// `ms_per_block` after the one before.
    pub fn set_block_clock(&self, next_ms: u64, ms_per_block: u64) {
        self.with(|s| s.block_clock = Some((s.chain.last().unwrap().daa + 1, next_ms, ms_per_block)))
    }

    /// Pushes a chain block with `txs` and returns its hash.
    pub fn push_block(&self, txs: Vec<Tx>) -> Hash32 {
        self.with(|s| {
            let last = s.chain.last().unwrap().clone();
            let b = Self::make_block(s, last.hash, last.daa + 1, txs);
            let hash = b.hash;
            s.chain.push(b);
            hash
        })
    }

    /// Push `n` empty chain blocks.
    pub fn push_empty(&self, n: usize) {
        for _ in 0..n {
            self.push_block(vec![]);
        }
    }

    /// Replace the last `depth` chain blocks with new ones (the old ones stay known, off-chain).
    pub fn reorg(&self, depth: usize, new_blocks: Vec<Vec<Tx>>) -> Vec<Hash32> {
        self.with(|s| Self::reorg_in(s, depth, new_blocks))
    }

    /// [`MockNode::reorg`] just before VSPC request number `call` (counted from the node's start,
    /// 1-based) is answered.
    ///
    /// The requests before it saw the old chain. The ones from it on see the new one.
    pub fn reorg_at_vspc_call(&self, call: usize, depth: usize, new_blocks: Vec<Vec<Tx>>) {
        self.with(|s| s.pending_reorg = Some((call, depth, new_blocks)))
    }

    fn reorg_in(s: &mut MockState, depth: usize, new_blocks: Vec<Vec<Tx>>) -> Vec<Hash32> {
        assert!(depth < s.chain.len());
        for _ in 0..depth {
            let b = s.chain.pop().unwrap();
            s.side.insert(b.hash, b);
        }
        let mut out = vec![];
        for txs in new_blocks {
            let last = s.chain.last().unwrap().clone();
            let b = Self::make_block(s, last.hash, last.daa + 1, txs);
            out.push(b.hash);
            s.chain.push(b);
        }
        out
    }

    /// Makes the node forget the block `hash`, as if it were pruned.
    pub fn forget(&self, hash: Hash32) {
        self.with(|s| {
            s.forgotten.insert(hash);
        })
    }

    /// The node knows the block `hash` again (undoes [`MockNode::forget`]).
    pub fn remember(&self, hash: Hash32) {
        self.with(|s| {
            s.forgotten.remove(&hash);
        })
    }

    /// Sets what `getServerInfo` reports as `isSynced`.
    pub fn set_synced(&self, on: bool) {
        self.with(|s| s.synced = on)
    }

    /// The follower asks this node at `Full` verbosity, as a production follower asks its chain
    /// authority, without the chain proofs.
    pub fn set_full_windows(&self, on: bool) {
        self.with(|s| s.full_windows = on)
    }

    /// While on, the node answers `getVirtualChainFromBlockV2` as an older node does: it closes
    /// the connection. Its calls are then checked (`ChainSource::check_capabilities`).
    pub fn set_no_vspc_v2(&self, on: bool) {
        self.with(|s| s.no_vspc_v2 = on)
    }

    /// While on, the node answers `getVirtualChainFromBlockV2` with "RPC method not found". Its
    /// calls are then checked.
    pub fn set_vspc_v2_not_found(&self, on: bool) {
        self.with(|s| s.vspc_v2_not_found = on)
    }

    /// While on, VSPC answers first remove a block the store never had, which contradicts it.
    pub fn set_contradict(&self, on: bool) {
        self.with(|s| s.contradict = on)
    }

    /// Chain blocks with index below `floor` no longer have the retention root on their chain.
    pub fn set_retention_floor(&self, floor: usize) {
        self.with(|s| s.retention_floor = floor)
    }

    /// Switches the node's IBD state on or off. While it is on, chain answers fail.
    pub fn set_ibd(&self, on: bool) {
        self.with(|s| s.ibd = on)
    }

    /// Caps the added block hashes of one chain answer.
    pub fn set_added_cap(&self, cap: usize) {
        self.with(|s| s.added_cap = cap)
    }

    /// Queues an error that a later VSPC request returns, once.
    pub fn inject_error(&self, e: RpcError) {
        self.with(|s| s.fail.push_back(e))
    }

    /// Sets the UTXOs the node reports, with their address.
    pub fn set_utxos(&self, u: Vec<(String, AddressUtxo)>) {
        self.with(|s| s.utxos = u)
    }

    /// The number of VSPC requests so far.
    pub fn vspc_calls(&self) -> usize {
        self.with(|s| s.vspc_calls)
    }

    /// Answers VSPC requests whatever their size limit (`VspcRequest::max_bytes`), as a source
    /// without the transport's check would. By default a larger answer is refused with
    /// `RpcError::TooLarge`, as the websocket transport does.
    pub fn set_ignore_size_limit(&self, ignore: bool) {
        self.with(|s| s.ignore_size_limit = ignore)
    }

    /// VSPC answers refused as larger than the request allowed.
    pub fn too_large(&self) -> usize {
        self.with(|s| s.too_large)
    }

    /// A slow link: a VSPC response with more than `txs` transactions times out. The count is
    /// scaled by the request's timeout scale, so a request that may wait twice as long gets twice
    /// as much through.
    pub fn set_link_txs(&self, txs: Option<usize>) {
        self.with(|s| s.link_txs = txs)
    }

    /// Every VSPC answer arrives `d` after the request. It models a remote link, where concurrent
    /// requests overlap their delays.
    pub fn set_vspc_delay(&self, d: std::time::Duration) {
        self.with(|s| s.vspc_delay = d)
    }

    /// The round trip of a hashes-only chain answer (`getVirtualChainFromBlock`).
    ///
    /// The chain grows while the answer travels.
    pub fn set_hashes_delay(&self, d: std::time::Duration) {
        self.with(|s| s.hashes_delay = d)
    }

    /// A link of limited bandwidth per connection: an answer arrives `rtt` plus `per_tx` per
    /// transaction after the request.
    pub fn set_vspc_link(&self, rtt: std::time::Duration, per_tx: std::time::Duration) {
        self.with(|s| {
            s.vspc_delay = rtt;
            s.vspc_delay_per_tx = per_tx;
        })
    }

    /// The most VSPC requests answered at once so far.
    pub fn vspc_max_in_flight(&self) -> usize {
        self.with(|s| s.vspc_max_in_flight)
    }

    /// `getVirtualChainFromBlock` (hashes only) calls so far.
    pub fn hash_calls(&self) -> usize {
        self.with(|s| s.hash_calls)
    }

    /// The chain from `start` as `getVirtualChainFromBlock` reports it without transaction ids.
    ///
    /// It has the removed hashes (tip-first) and up to `added_cap` added hashes, with no head
    /// stripping.
    fn chain_answer(&self, start: Hash32) -> Result<ChainHashes, RpcError> {
        self.with(|s| {
            s.hash_calls += 1;
            if s.ibd {
                return Err(RpcError::Node("consensus is currently in a transitional ibd state".into()));
            }
            let (removed, anc_idx) = Self::path_from(s, start)?;
            let added = s.chain.iter().skip(anc_idx + 1).take(s.added_cap).map(|b| b.hash).collect();
            Ok(ChainHashes { removed_chain_block_hashes: removed, added_chain_block_hashes: added })
        })
    }

    /// The blocks to remove from `start` (tip-first) and the index of the chain block they lead
    /// back to.
    fn path_from(s: &MockState, start: Hash32) -> Result<(Vec<Hash32>, usize), RpcError> {
        let unknown = || RpcError::Node(format!("cannot find header {start}"));
        if s.forgotten.contains(&start) {
            return Err(unknown());
        }
        let no_root = || RpcError::Node("the queried hash does not have retention root on its chain".into());
        let mut removed = vec![];
        let mut cur = start;
        loop {
            if let Some(j) = s.chain.iter().position(|b| b.hash == cur) {
                if j < s.retention_floor {
                    return Err(no_root());
                }
                return Ok((removed, j));
            }
            let b = s.side.get(&cur).ok_or_else(unknown)?;
            removed.push(cur);
            cur = b.parent;
        }
    }

    /// Every VSPC request so far: `(start, minConfirmationCount, timeout scale, answered)`.
    pub fn vspc_log(&self) -> Vec<(Hash32, Option<u64>, u32, bool)> {
        self.with(|s| s.vspc_log.clone())
    }

    /// A chain block as the node reports it.
    ///
    /// The header is whole at both verbosities, as the real node's is at `Full`, the verbosity the
    /// indexer asks the chain authority at in production: the follower takes the cursor's time only
    /// from a header that hashes to its block. At `High` the transactions have neither
    /// version nor lock time, as with the real node.
    fn block_json(b: &MBlock, full: bool) -> serde_json::Value {
        let hd = &b.header;
        let txs: Vec<serde_json::Value> = b
            .txs
            .iter()
            .map(|t| {
                let mut v = serde_json::to_value(t).unwrap();
                if !full {
                    v["version"] = serde_json::Value::Null;
                    v["lockTime"] = serde_json::Value::Null;
                }
                v
            })
            .collect();
        json!({
            "chainBlockHeader": {
                "hash": b.hash, "daaScore": hd.daa_score, "blueScore": hd.blue_score, "timestamp": hd.timestamp,
                "bits": hd.bits, "nonce": hd.nonce, "version": hd.version, "parentsByLevel": hd.parents_by_level,
                "hashMerkleRoot": hd.hash_merkle_root, "acceptedIdMerkleRoot": hd.accepted_id_merkle_root, "blueWork": hd.blue_work,
                "pruningPoint": hd.pruning_point,
                "utxoCommitment": hd.utxo_commitment,
            },
            "acceptedTransactions": txs
        })
    }

    fn vspc_raw(&self, start: Hash32, min_conf: Option<u64>, timeout_scale: u32, full: bool) -> Result<RawVspcResponse, RpcError> {
        let r = self.vspc_answer(start, min_conf, timeout_scale, full);
        self.with(|s| s.vspc_log.push((start, min_conf, timeout_scale, r.is_ok())));
        r
    }

    /// The chain blocks a request from `start` answers.
    ///
    /// They are the removed ones (tip-first) and the added ones, capped and stripped at the head
    /// for `minConfirmationCount`.
    fn answer_blocks(s: &MockState, start: Hash32, min_conf: Option<u64>) -> Result<(Vec<Hash32>, Vec<MBlock>), RpcError> {
        let (removed, anc_idx) = Self::path_from(s, start)?;
        let mut added: Vec<MBlock> = s.chain.iter().skip(anc_idx + 1).take(s.added_cap).cloned().collect();
        // The node's head stripping (blue score = DAA score here): keep a block while
        // sink - blue > minConf.
        if let Some(mc) = min_conf.filter(|m| *m > 0) {
            let sink_blue = s.chain.last().unwrap().daa;
            while added.last().is_some_and(|b| sink_blue.saturating_sub(b.daa) <= mc) {
                added.pop();
            }
        }
        Ok((removed, added))
    }

    /// `getVirtualChainFromBlock` with accepted transaction ids.
    fn ids_answer(&self, start: Hash32, min_conf: Option<u64>) -> Result<ChainIds, RpcError> {
        self.with(|s| {
            s.ids_calls += 1;
            if s.ibd {
                return Err(RpcError::Node("consensus is currently in a transitional ibd state".into()));
            }
            let (removed, added) = Self::answer_blocks(s, start, min_conf)?;
            Ok(ChainIds {
                removed_chain_block_hashes: removed,
                added_chain_block_hashes: added.iter().map(|b| b.hash).collect(),
                accepted_transaction_ids: added
                    .iter()
                    .map(|b| AcceptedIds {
                        accepting_block_hash: b.hash,
                        accepted_transaction_ids: b.txs.iter().map(|t| t.verbose_data.transaction_id).collect(),
                    })
                    .collect(),
            })
        })
    }

    /// `getVirtualChainFromBlock` with transaction ids so far.
    pub fn ids_calls(&self) -> usize {
        self.with(|s| s.ids_calls)
    }

    fn vspc_answer(&self, start: Hash32, min_conf: Option<u64>, timeout_scale: u32, full: bool) -> Result<RawVspcResponse, RpcError> {
        self.with(|s| {
            s.vspc_calls += 1;
            if s.pending_reorg.as_ref().is_some_and(|p| p.0 <= s.vspc_calls) {
                let (_, depth, blocks) = s.pending_reorg.take().expect("checked");
                Self::reorg_in(s, depth, blocks);
            }
            if s.ibd {
                return Err(RpcError::Node("consensus is currently in a transitional ibd state".into()));
            }
            if let Some(e) = s.fail.pop_front() {
                return Err(e);
            }
            let (mut removed, added) = Self::answer_blocks(s, start, min_conf)?;
            if s.contradict {
                removed.insert(0, h("contradiction", 0));
            }
            if let Some(limit) = s.link_txs {
                let txs: usize = added.iter().map(|b| b.txs.len()).sum();
                if txs > limit.saturating_mul(timeout_scale.max(1) as usize) {
                    return Err(RpcError::Timeout(std::time::Duration::from_secs(180 * timeout_scale.max(1) as u64)));
                }
            }
            let v = json!({
                "removedChainBlockHashes": removed,
                "addedChainBlockHashes": added.iter().map(|b| b.hash).collect::<Vec<_>>(),
                "chainBlockAcceptedTransactions": added.iter().map(|b| Self::block_json(b, full)).collect::<Vec<_>>()
            });
            let text = v.to_string();
            let mut r: RawVspcResponse = serde_json::from_str(&text).map_err(|e| RpcError::Decode(e.to_string()))?;
            r.wire_bytes = text.len();
            Ok(r)
        })
    }
}

impl ChainSource for MockNode {
    fn simulated_clock_ms(&self) -> Option<u64> {
        // Blocks stamped by `set_block_clock` are on the real clock.
        self.with(|s| s.block_clock.is_none().then_some(MOCK_CLOCK_MS))
    }
    fn authority_verbosity(&self) -> Verbosity {
        if self.with(|s| s.full_windows) {
            Verbosity::Full
        } else {
            Verbosity::High
        }
    }
    async fn vspc_v2(&self, req: VspcRequest) -> Result<RawVspcResponse, RpcError> {
        let full = match req.data_verbosity_level {
            Verbosity::High => false,
            // A window from a node other than the primary (`rpc::multi`).
            Verbosity::Full => true,
            v => panic!("the indexer must request High (or Full from another node), not {v:?}"),
        };
        let delay = self.with(|s| {
            s.vspc_in_flight += 1;
            s.vspc_max_in_flight = s.vspc_max_in_flight.max(s.vspc_in_flight);
            (s.vspc_delay, s.vspc_delay_per_tx)
        });
        // Counted out on drop too: the follower aborts prefetched requests it no longer needs.
        struct InFlight<'a>(&'a MockNode);
        impl Drop for InFlight<'_> {
            fn drop(&mut self) {
                self.0.with(|s| s.vspc_in_flight -= 1);
            }
        }
        let _guard = InFlight(self);
        if self.with(|s| s.no_vspc_v2) {
            return Err(RpcError::Transport("connection closed".into()));
        }
        if self.with(|s| s.vspc_v2_not_found) {
            return Err(RpcError::Node("RPC method not found".into()));
        }
        let r = self.vspc_raw(req.start_hash, req.min_confirmation_count, req.timeout_scale, full);
        let txs = r
            .as_ref()
            .map(|r| r.chain_block_accepted_transactions.iter().map(|b| b.accepted_transactions.len()).sum::<usize>())
            .unwrap_or(0);
        let delay = delay.0 + delay.1 * txs as u32;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        // The transport's size limit: a larger answer is refused as its frame header arrives.
        match (r, req.max_bytes) {
            (Ok(r), Some(max)) if r.wire_bytes > max && !self.with(|s| s.ignore_size_limit) => {
                self.with(|s| s.too_large += 1);
                Err(RpcError::TooLarge { size: r.wire_bytes, limit: max })
            }
            (r, _) => r,
        }
    }

    /// Checked only for a node set to lack a call, so that the check takes no scripted answer.
    async fn check_capabilities(&self, lane_proofs: bool) -> crate::rpc::Capable {
        if !self.with(|s| s.no_vspc_v2 || s.vspc_v2_not_found) {
            return crate::rpc::Capable::Yes;
        }
        crate::rpc::probe_calls(self, lane_proofs).await
    }

    async fn chain_hashes(&self, start: Hash32) -> Result<ChainHashes, RpcError> {
        let r = self.chain_answer(start);
        let delay = self.with(|s| s.hashes_delay);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        r
    }

    async fn chain_with_ids(&self, start: Hash32, min_confirmations: Option<u64>) -> Result<ChainIds, RpcError> {
        self.ids_answer(start, min_confirmations)
    }

    async fn sink_blue_score(&self) -> Result<u64, RpcError> {
        self.with(|s| Ok(s.chain.last().unwrap().daa))
    }

    async fn block_blue_score(&self, hash: Hash32) -> Result<Option<u64>, RpcError> {
        self.with(|s| {
            if s.forgotten.contains(&hash) {
                return Ok(None);
            }
            Ok(s.chain.iter().find(|b| b.hash == hash).or_else(|| s.side.get(&hash)).map(|b| b.daa))
        })
    }

    async fn block_daa_score(&self, hash: Hash32) -> Result<Option<u64>, RpcError> {
        self.with(|s| {
            if s.forgotten.contains(&hash) {
                return Ok(None);
            }
            Ok(s.chain.iter().find(|b| b.hash == hash).or_else(|| s.side.get(&hash)).map(|b| b.daa))
        })
    }

    async fn dag_info(&self) -> Result<DagInfo, RpcError> {
        self.with(|s| {
            Ok(DagInfo {
                network: s.network.clone(),
                sink: s.chain.last().unwrap().hash,
                pruning_point_hash: s.chain[s.retention_floor.min(s.chain.len() - 1)].hash,
                virtual_daa_score: s.chain.last().unwrap().daa,
            })
        })
    }

    async fn server_info(&self) -> Result<ServerInfo, RpcError> {
        self.with(|s| {
            Ok(ServerInfo {
                server_version: "2.1.0".into(),
                network_id: s.network.clone(),
                is_synced: s.synced,
                has_utxo_index: true,
                virtual_daa_score: s.chain.last().unwrap().daa,
            })
        })
    }

    async fn utxos_by_addresses(&self, addresses: &[String]) -> Result<Vec<AddressUtxo>, RpcError> {
        self.with(|s| Ok(s.utxos.iter().filter(|(a, _)| addresses.contains(a)).map(|(_, u)| u.clone()).collect()))
    }

    async fn block_exists(&self, hash: Hash32) -> Result<bool, RpcError> {
        self.with(|s| Ok(!s.forgotten.contains(&hash) && (s.chain.iter().any(|b| b.hash == hash) || s.side.contains_key(&hash))))
    }
}

// ---------------------------------------------------------------------------------------------
// snapshot

fn blob_hex(b: Option<Vec<u8>>) -> String {
    b.map(|b| crate::hex::encode(&b)).unwrap_or_else(|| "-".into())
}

/// A deterministic dump of every derived table with block sequence numbers mapped to block hashes.
///
/// Two databases that reached the same state through different histories compare equal. It
/// requires the reorg window to cover the chain under test (no pruned block rows).
pub fn snapshot(conn: &Connection) -> String {
    let mut out = String::new();
    let seq_to_hash: HashMap<i64, String> = {
        let mut st = conn.prepare("SELECT seq, hash FROM blocks").unwrap();
        st.query_map([], |r| Ok((r.get::<_, i64>(0)?, crate::hex::encode(&r.get::<_, Vec<u8>>(1)?))))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let bh = |seq: Option<i64>| -> String {
        match seq {
            None => "-".into(),
            Some(0) => "import".into(),
            Some(s) => seq_to_hash.get(&s).cloned().unwrap_or_else(|| format!("MISSING-BLOCK-{s}")),
        }
    };
    let dump = |sql: &str, cols: usize, out: &mut String, name: &str, block_cols: &[usize]| {
        let mut st = conn.prepare(sql).unwrap();
        let rows = st
            .query_map([], |r| {
                let mut parts = Vec::with_capacity(cols);
                for i in 0..cols {
                    let v: rusqlite::types::Value = r.get(i)?;
                    let s = match v {
                        rusqlite::types::Value::Null => "-".to_string(),
                        rusqlite::types::Value::Integer(n) if block_cols.contains(&i) => bh(Some(n)),
                        rusqlite::types::Value::Integer(n) => n.to_string(),
                        rusqlite::types::Value::Real(f) => f.to_string(),
                        rusqlite::types::Value::Text(t) => t,
                        rusqlite::types::Value::Blob(b) => blob_hex(Some(b)),
                    };
                    parts.push(s);
                }
                Ok(parts.join(" "))
            })
            .unwrap();
        for r in rows {
            out.push_str(&format!("{name} {}\n", r.unwrap()));
        }
    };
    dump(
        &format!(
            "SELECT o.covenant_id, o.contract, o_tm.h, o.side, o_mk.h, o_tk.h, o_tp.h, o_ex.h, o.scale, o.min_fill, o.price, o.tip, o.tif, o.expiry_daa, o.active_from, o.in_book, o.budget_rate, o.reserve, o.initial_amount, o.deadline, {}, o.genesis_txid, o.genesis_out, o.genesis_block, o.genesis_daa, o.parent, o.listed, o.unlisted_reason, o.origin, o_qt.h FROM orders o{}{} ORDER BY o.covenant_id",
            crate::indexer::packed::sql_genesis!("o"),
            crate::indexer::packed::ORDER_IDS_O,
            crate::indexer::packed::sql_order_ids_more!("o")
        ),
        30,
        &mut out,
        "order",
        &[23],
    );
    dump(
        &format!(
            "SELECT u.txid, u.idx, o.covenant_id, u.value, u.spk, kob_ustate(u.state, {}), u.created_block, u.created_daa, u.spent_block, u.spent_txid, u.spent_entry, u.spent_amount FROM order_utxos u JOIN orders o ON o.id = u.order_id{} ORDER BY u.txid, u.idx",
            crate::indexer::packed::sql_genesis!("o"),
            crate::indexer::packed::ORDER_IDS_O
        ),
        12,
        &mut out,
        "utxo",
        &[6, 8],
    );
    dump(
        "SELECT o.covenant_id, e.block_seq, e.daa, e.ts, e.txid, e.tx_pos, e.kind, t.h, e.side, e.amount, e.price, e.payout, e.closes, kob_dtext(e.detail), e.fee, x.spk FROM order_events e JOIN orders o ON o.id = e.order_id LEFT JOIN ids t ON t.id = e.token_id LEFT JOIN scripts x ON x.id = e.executor_id ORDER BY e.id",
        16,
        &mut out,
        "event",
        &[1],
    );
    dump(
        "SELECT o.covenant_id, s.status, s.filled_amount, s.remaining_amount, s.amount_exact, s.cur_txid, s.cur_idx, s.cur_value, s.state_known, s.last_block, s.last_daa FROM order_state s JOIN orders o ON o.id = s.order_id ORDER BY o.covenant_id",
        11,
        &mut out,
        "state",
        &[9],
    );
    dump(
        "SELECT u.txid, u.idx, t.h, o.covenant_id, u.amount, u.value, u.role, u.created_block, u.created_daa, u.spent_block, u.spent_txid FROM token_utxos u JOIN ids t ON t.id = u.token_id JOIN orders o ON o.id = u.order_id ORDER BY u.txid, u.idx",
        11,
        &mut out,
        "token_utxo",
        &[7, 9],
    );
    dump(
        "SELECT h.txid, h.idx, t.h, h.program, h.family, w.h, h.owner_kind, h.amount, h.value, kob_hstate(h.state, h.family, w.h, h.owner_kind, h.amount), h.role, h.created_block, h.created_daa, h.spent_block, h.spent_txid FROM token_holdings_named h JOIN ids t ON t.id = h.token_id JOIN ids w ON w.id = h.owner_id ORDER BY h.txid, h.idx",
        15,
        &mut out,
        "holding",
        &[11, 13],
    );
    dump(
        "SELECT token_cov_id, tpl_hash, ext_commit, kind, txid, block_seq, daa FROM token_events ORDER BY id",
        7,
        &mut out,
        "token_event",
        &[5],
    );
    dump("SELECT block_seq, txid, reason FROM rejects ORDER BY id", 3, &mut out, "reject", &[0]);
    dump(
        "SELECT o.covenant_id, a.block_seq, a.price, a.tip, a.tif, a.expiry_daa, a.active_from, a.deadline, a.listed, a.unlisted_reason FROM order_amends a JOIN orders o ON o.id = a.order_id ORDER BY a.id",
        10,
        &mut out,
        "amend",
        &[1],
    );
    dump("SELECT txid, tx, created_block, daa FROM kcc23_candidates ORDER BY txid", 4, &mut out, "kcc23_candidate", &[2]);
    dump("SELECT txid, tx FROM kcc23_txs ORDER BY txid", 2, &mut out, "kcc23_tx", &[]);
    // The kept previous transactions (`indexer::prev_txs`) and their counters are left out: a window
    // carries their fields only at `Full` verbosity, and a body from a node other than the chain
    // authority is always read at `Full`, so which ones a follower of mock nodes keeps depends on
    // which node served each window. `tests/prev_txs.rs` compares them.
    dump(
        "SELECT lock_key, genesis_block, covenant_id FROM kcc23_locks ORDER BY lock_key, covenant_id",
        3,
        &mut out,
        "kcc23_lock",
        &[1],
    );
    dump(
        "SELECT covenant_id, proof, preparation_txid, genesis_txid, genesis_block, genesis_daa FROM kcc23_declarations ORDER BY covenant_id",
        6,
        &mut out,
        "kcc23_declaration",
        &[4],
    );
    // A status whose last order changed status keeps a zero row (incremental), which a rebuild
    // never writes. The bytes of the KCC-23 candidates follow the candidate rows above, which are
    // in the database only (a rebuild from the record log lacks the unbound ones).
    dump(
        "SELECT name, n FROM counters WHERE n != 0 AND name NOT IN ('kcc23_candidate_bytes', 'prev_txs', 'prev_tx_bytes') ORDER BY name",
        2,
        &mut out,
        "counter",
        &[],
    );
    dump(&format!("SELECT {ACTIVITY_COLS} FROM activity ORDER BY iv, t"), 13, &mut out, "activity", &[]);
    dump(
        "SELECT block_seq, daa, ts, txid, income, miner_fee, own_trade FROM executor_txs ORDER BY daa, txid",
        7,
        &mut out,
        "executor_tx",
        &[0],
    );
    dump(ACTORS_KEPT, 3, &mut out, "actor", &[2]);
    assert_read_invariants(conn);
    out
}

/// The columns of an activity bucket (schema.sql).
const ACTIVITY_COLS: &str = "iv, t, fills, fees, orders, txs, income, income_n, miner_fees, miner_fee_n, net, net_n, own_n";

/// What the read paths rely on, checked on every [`snapshot`].
///
/// The row counters the triggers keep equal the counts of the tables (`/v1/health`). An order has a
/// current UTXO exactly when its status is `open` or `partial`. The books, the counts and the
/// matcher's book read the live set through the status (`reads::LIVE_FROM`).
pub fn assert_read_invariants(conn: &Connection) {
    let kept = crate::indexer::reads::counters(conn).unwrap();
    let counted = crate::indexer::reads::counted(conn, kept.last_block_seq, kept.last_block_daa).unwrap();
    assert_eq!(
        serde_json::to_value(&kept).unwrap(),
        serde_json::to_value(&counted).unwrap(),
        "the kept row counters differ from the counted ones"
    );
    let off: i64 = conn
        .query_row("SELECT COUNT(*) FROM order_state WHERE (cur_txid IS NOT NULL) != (status IN ('open','partial'))", [], |r| r.get(0))
        .unwrap();
    assert_eq!(off, 0, "an order's current UTXO and its live status disagree");
    assert_txs_counted(conn);
    // The activity totals the triggers keep (`GET /v1/stats`) are the ones the events and orders
    // give.
    let rows = |sql: &str| -> Vec<Vec<rusqlite::types::Value>> {
        let mut st = conn.prepare(sql).unwrap();
        let n = st.column_count();
        st.query_map([], |r| (0..n).map(|i| r.get(i)).collect()).unwrap().map(|r| r.unwrap()).collect()
    };
    // A lean store that has pruned keeps the totals of what it deleted. They are not the rows' any
    // more (`indexer::lean`).
    if crate::indexer::db::meta_get(conn, "pruned").unwrap().is_some() {
        return;
    }
    assert_eq!(
        rows(&format!("SELECT {ACTIVITY_COLS} FROM activity ORDER BY iv, t")),
        rows(COUNTED_ACTIVITY),
        "the kept activity buckets differ from the counted ones"
    );
    assert_eq!(
        rows(ACTORS_KEPT),
        rows(
            "SELECT 1, (SELECT h FROM ids WHERE id = maker_id), MAX(genesis_block) FROM orders WHERE maker_id IS NOT NULL GROUP BY maker_id              UNION ALL SELECT 2, (SELECT spk FROM scripts WHERE id = executor_id), MAX(block_seq) FROM order_events              WHERE kind = 'fill' AND executor_id IS NOT NULL GROUP BY executor_id ORDER BY 1, 2"
        ),
        "the kept makers and executors differ from the counted ones"
    );
}

/// The transaction ids of the holdings (`txs`, schema 14) are each stored once, every holding's
/// resolves, and each row counts exactly the holdings that name it: none is left that names
/// nothing, whatever reverts and prunings the store went through.
pub fn assert_txs_counted(conn: &Connection) {
    let q = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(q("SELECT COUNT(*) FROM (SELECT h FROM txs GROUP BY h HAVING COUNT(*) > 1)"), 0, "a transaction id is stored twice");
    assert_eq!(
        q("SELECT COUNT(*) FROM token_holdings h WHERE NOT EXISTS (SELECT 1 FROM txs t WHERE t.id = h.tx_id) \
           OR (h.spent_tx_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM txs t WHERE t.id = h.spent_tx_id))"),
        0,
        "a holding names a transaction id that is not stored"
    );
    assert_eq!(
        q("SELECT COUNT(*) FROM txs x LEFT JOIN (SELECT id, COUNT(*) AS c FROM (SELECT tx_id AS id FROM token_holdings \
           UNION ALL SELECT spent_tx_id FROM token_holdings WHERE spent_tx_id IS NOT NULL) GROUP BY id) r ON r.id = x.id \
           WHERE r.c IS NOT x.n"),
        0,
        "a transaction id's count is not the holdings that name it"
    );
}

/// Makes `token_holdings_named` (schema 14: the holdings in the columns of schema 13) writable on
/// `conn`, for tests that store holdings directly: an insert into it interns the transaction ids
/// and the program, and inserts the holding, with the conflict rule of the insert (`OR IGNORE`,
/// `OR REPLACE`).
pub fn named_holdings_writable(conn: &Connection) {
    conn.execute_batch(
        "CREATE TEMP TRIGGER IF NOT EXISTS token_holdings_named_insert INSTEAD OF INSERT ON main.token_holdings_named BEGIN
             INSERT INTO main.txs (h, n) SELECT NEW.txid, 0
                 WHERE NOT EXISTS (SELECT 1 FROM main.txs WHERE substr(h, 1, 8) = substr(NEW.txid, 1, 8) AND h = NEW.txid);
             INSERT INTO main.txs (h, n) SELECT NEW.spent_txid, 0
                 WHERE NEW.spent_txid IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM main.txs WHERE substr(h, 1, 8) = substr(NEW.spent_txid, 1, 8) AND h = NEW.spent_txid);
             INSERT INTO main.programs (name) SELECT NEW.program WHERE NOT EXISTS (SELECT 1 FROM main.programs WHERE name = NEW.program);
             INSERT INTO main.token_holdings (tx_id, idx, token_id, program_id, family, owner_id, owner_kind, amount, value, state, role_code,
                                              created_block, created_daa, spent_block, spent_tx_id)
                 VALUES ((SELECT id FROM main.txs WHERE substr(h, 1, 8) = substr(NEW.txid, 1, 8) AND h = NEW.txid), NEW.idx, NEW.token_id,
                         (SELECT id FROM main.programs WHERE name = NEW.program), NEW.family, NEW.owner_id, NEW.owner_kind, NEW.amount,
                         NEW.value, NEW.state, CASE NEW.role WHEN 'owned' THEN 0 WHEN 'custody' THEN 1 WHEN 'stray' THEN 2 WHEN 'bought' THEN 3 END,
                         NEW.created_block, NEW.created_daa, NEW.spent_block,
                         (SELECT id FROM main.txs WHERE substr(h, 1, 8) = substr(NEW.spent_txid, 1, 8) AND h = NEW.spent_txid));
         END;",
    )
    .unwrap();
}

/// The activity buckets the events and the executors' transactions give.
///
/// These are what the triggers must have kept.
const COUNTED_ACTIVITY: &str = "SELECT v.iv, x.ts - x.ts % v.iv AS t, SUM(x.f), SUM(x.fe), SUM(x.o), SUM(x.tx), SUM(x.inc), SUM(x.inc_n), SUM(x.mf), SUM(x.mf_n), SUM(x.net), SUM(x.net_n), SUM(x.own) FROM (SELECT ts, kind = 'fill' AS f, CASE WHEN kind = 'fill' THEN COALESCE(fee, 0) ELSE 0 END AS fe, kind = 'create' AS o, 0 AS tx, 0 AS inc, 0 AS inc_n, 0 AS mf, 0 AS mf_n, 0 AS net, 0 AS net_n, 0 AS own FROM order_events WHERE kind IN ('fill', 'create') UNION ALL SELECT ts, 0, 0, 0, 1, COALESCE(ci, 0), ci IS NOT NULL, COALESCE(miner_fee, 0), miner_fee IS NOT NULL, COALESCE(ci - miner_fee, 0), ci IS NOT NULL AND miner_fee IS NOT NULL, own_trade FROM (SELECT ts, miner_fee, own_trade, CASE WHEN own_trade = 0 THEN income END AS ci FROM executor_txs)) x, (SELECT 60000 AS iv UNION ALL SELECT 3600000) v GROUP BY 1, 2 ORDER BY 1, 2";

/// The makers (their keys) and executors (their scripts) the activity totals keep, with the newest
/// block of each.
const ACTORS_KEPT: &str = "SELECT a.kind, CASE a.kind WHEN 1 THEN (SELECT h FROM ids WHERE id = a.actor_id) ELSE (SELECT spk FROM scripts WHERE id = a.actor_id) END,      a.last_block FROM actors a ORDER BY 1, 2";

// ---------------------------------------------------------------------------------------------
// harness

use crate::config::StartMode;
use crate::indexer::follower::{Follower, FollowerConfig, StepOutcome};
use crate::indexer::ingest::{Ingest, IngestConfig};
use crate::indexer::processor::Processor;
use crate::indexer::recordlog::RecordLog;
use crate::indexer::status::{HealthState, IndexEvent};
use crate::tokens::{ListingRules, TokenAllowlist, TokenEntry};
use tokio::sync::broadcast;

/// Allowlist of the fixtures' token.
pub fn allowlist() -> TokenAllowlist {
    TokenAllowlist::from_entries([
        TokenEntry {
            ticker: "TST".into(),
            covenant_id: Hash32(TOKEN_COV),
            template_hash: None,
            extension_commitment: None,
            decimals: None,
            family: None,
            enabled: true,
            template_id: None,
            powers: vec![],
        },
        TokenEntry {
            ticker: "KTST".into(),
            covenant_id: Hash32(TOKEN_COV_KRON),
            template_hash: None,
            extension_commitment: None,
            decimals: None,
            family: None,
            enabled: true,
            template_id: None,
            powers: vec![],
        },
    ])
}

/// The indexer's processor with the fixtures' token allowlist and relaxed listing rules.
pub fn processor() -> Processor {
    Processor {
        tokens: Arc::new(allowlist()),
        // Relaxed rules: the fixtures use round numbers and long expiries.
        rules: ListingRules { min_order_value_sompi: 1, max_expiry_span_daa: 1 << 40, ..ListingRules::default() },
    }
}

/// A window that covers any test chain (no block row is pruned).
pub fn wide_window() -> IngestConfig {
    IngestConfig { reorg_window_daa: u64::MAX / 4, checkpoint_daa: u64::MAX / 4, ..IngestConfig::default() }
}

/// A follower over a mock node, with its store, health and event channel.
pub struct Harness {
    /// The mock node the follower reads.
    pub node: Arc<MockNode>,
    /// The store.
    pub ingest: Arc<Mutex<Ingest>>,
    /// The follower.
    pub follower: Follower<MockNode>,
    /// The follower's health.
    pub health: Arc<HealthState>,
    /// The indexer events the follower publishes.
    pub events: broadcast::Sender<Arc<IndexEvent>>,
}

impl Harness {
    /// A harness over a default mock node, with the wide reorg window.
    pub fn new(conn: Connection, log: Option<RecordLog>) -> Harness {
        Self::with_node(MockNode::new("testnet-10"), conn, log, wide_window())
    }

    /// A harness over `node` with the given ingest configuration.
    pub fn with_node(node: Arc<MockNode>, conn: Connection, log: Option<RecordLog>, cfg: IngestConfig) -> Harness {
        Self::with_processor(node, conn, log, cfg, processor())
    }

    /// [`Harness::with_node`] with a custom processor (another allowlist or listing rules).
    pub fn with_processor(
        node: Arc<MockNode>,
        conn: Connection,
        log: Option<RecordLog>,
        cfg: IngestConfig,
        proc: Processor,
    ) -> Harness {
        Self::with_follower(node, conn, log, cfg, proc, |_| {})
    }

    /// [`Harness::with_processor`] with the follower's configuration adjusted (parallel fetch,
    /// windows).
    pub fn with_follower(
        node: Arc<MockNode>,
        conn: Connection,
        log: Option<RecordLog>,
        cfg: IngestConfig,
        proc: Processor,
        adjust: impl FnOnce(&mut FollowerConfig),
    ) -> Harness {
        let ingest = Arc::new(Mutex::new(Ingest::new(conn, proc, log).with_config(cfg)));
        let health = Arc::new(HealthState::new("testnet-10"));
        let (events, _) = broadcast::channel(64);
        let fcfg = FollowerConfig {
            network: "testnet-10".into(),
            start: StartMode::Hash(node.anchor()),
            poll_interval: std::time::Duration::from_millis(1),
            backoff: std::time::Duration::from_millis(1),
            max_backoff: std::time::Duration::from_millis(5),
            min_confirmations: None,
            max_walkback_blocks: 1_000,
            status_refresh: std::time::Duration::from_millis(0),
            caught_up_daa: 100,
            batch_initial_blue: 600,
            batch_target: std::time::Duration::from_secs(30),
            fetch_parallel: 1,
            prefetch_max_bytes: 256 << 20,
            prefetch_min_lag_blue: 1_200,
            prefetch_initial_blocks: 64,
            authority_failures: crate::indexer::follower::AUTHORITY_FAILURES,
            authority_stall: crate::indexer::follower::AUTHORITY_STALL,
            authority_lag_tolerance: crate::indexer::follower::AUTHORITY_LAG_TOLERANCE,
            chain_proof: None,
        };
        let mut fcfg = fcfg;
        adjust(&mut fcfg);
        let follower = Follower::new(node.clone(), ingest.clone(), fcfg, health.clone(), events.clone());
        Harness { node, ingest, follower, health, events }
    }

    /// Lean storage or archive pruning: prune until a batch finds nothing more.
    ///
    /// It does nothing for a store that does not prune. `sync` does it, as the follower's loop does
    /// between its steps.
    pub fn lean_prune_all(&self) {
        for _ in 0..100_000 {
            match self.ingest.lock().unwrap().prune_batch(None) {
                Ok(Some(r)) if r.more => continue,
                _ => return,
            }
        }
    }

    /// A harness whose store is lean with the smallest retention the reorg window allows (`window`
    /// DAA).
    ///
    /// What the matcher and the keepers read must not depend on a single row of history. The tests
    /// of `tests/` run under it with `KOB_TEST_LEAN=1`.
    pub fn lean(window: u64) -> Harness {
        let cfg = IngestConfig { reorg_window_daa: window, lean: Some(crate::indexer::lean::LeanConfig::new(0, 0)), ..wide_window() };
        Self::with_node(MockNode::new("testnet-10"), crate::indexer::db::open_memory("testnet-10").unwrap(), None, cfg)
    }

    /// Step until the follower reports idle (or stops making progress); returns every outcome.
    pub async fn sync(&self) -> Vec<StepOutcome> {
        let mut out = vec![];
        for _ in 0..500 {
            let o = self.follower.step().await;
            let stop = matches!(o, StepOutcome::Idle | StepOutcome::Gap(_) | StepOutcome::Halted(_) | StepOutcome::Retry(_));
            out.push(o);
            if stop {
                self.lean_prune_all();
                return out;
            }
        }
        panic!("follower did not settle: {out:?}");
    }

    /// [`Harness::sync`] through transient failures (timeouts of a slow link).
    ///
    /// It steps until the follower is idle at the node's sink. It panics on a gap or after
    /// `max_steps`.
    pub async fn sync_through_retries(&self, max_steps: usize) -> Vec<StepOutcome> {
        let mut out = vec![];
        for _ in 0..max_steps {
            let o = self.follower.step().await;
            let done = matches!(o, StepOutcome::Idle);
            assert!(!matches!(o, StepOutcome::Gap(_)), "gap: {o:?}");
            out.push(o);
            if done {
                self.lean_prune_all();
                return out;
            }
        }
        panic!("follower did not reach the sink in {max_steps} steps: {:?}", &out[out.len().saturating_sub(20)..]);
    }

    /// A deterministic dump of the store ([`snapshot`]).
    pub fn snapshot(&self) -> String {
        snapshot(self.ingest.lock().unwrap().conn())
    }

    /// The first column of the first row of `sql`.
    pub fn query<T: rusqlite::types::FromSql>(&self, sql: &str, p: impl rusqlite::Params) -> T {
        self.ingest.lock().unwrap().conn().query_row(sql, p, |r| r.get(0)).unwrap()
    }

    /// The status of the order with covenant id `cov`.
    pub fn status(&self, cov: &Hash32) -> String {
        self.query("SELECT status FROM order_state WHERE order_id = (SELECT id FROM orders WHERE covenant_id = ?1)", [&cov.0[..]])
    }

    /// The proven state of an order's current UTXO.
    pub fn tip_state(&self, cov: &Hash32) -> Option<AnyState> {
        let g = self.ingest.lock().unwrap();
        let (contract, state): (String, Option<Vec<u8>>) = g
            .conn()
            .query_row(
                concat!(
                    "SELECT o.contract, kob_ustate(u.state, ",
                    crate::indexer::packed::sql_genesis!("o"),
                    ") FROM orders o JOIN order_state s ON s.order_id = o.id LEFT JOIN order_utxos u ON u.txid = s.cur_txid AND u.idx = s.cur_idx",
                    crate::indexer::packed::sql_order_ids!("o"),
                    "WHERE o.covenant_id = ?1"
                ),
                [&cov.0[..]],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        crate::indexer::reads::tip_state(&contract, state)
    }

    /// Rows of `order_events.kind` of an order, oldest first.
    pub fn event_kinds(&self, cov: &Hash32) -> Vec<String> {
        let g = self.ingest.lock().unwrap();
        let mut st = g
            .conn()
            .prepare("SELECT kind FROM order_events WHERE order_id = (SELECT id FROM orders WHERE covenant_id = ?1) ORDER BY id")
            .unwrap();
        st.query_map([&cov.0[..]], |r| r.get::<_, String>(0)).unwrap().map(|r| r.unwrap()).collect()
    }

    /// The `detail` JSON of an order's latest event of `kind` (for example `detail["evidence"]`
    /// of an arm).
    pub fn event_detail(&self, cov: &Hash32, kind: &str) -> serde_json::Value {
        let d: String = self.query(
            "SELECT kob_dtext(detail) FROM order_events WHERE order_id = (SELECT id FROM orders WHERE covenant_id = ?1) AND kind = ?2 ORDER BY id DESC LIMIT 1",
            rusqlite::params![&cov.0[..], kind],
        );
        serde_json::from_str(&d).unwrap()
    }
}

/// Snapshot of a database that applied `chain` (blocks after the anchor) in one go, from scratch.
pub fn fresh_snapshot(chain: &[MBlock]) -> String {
    let conn = crate::indexer::db::open_memory("testnet-10").unwrap();
    let mut ing = Ingest::new(conn, processor(), None).with_config(wide_window());
    let anchor = chain[0].hash;
    ing.init_cursor(&crate::indexer::ingest::Cursor { hash: anchor, daa: chain[0].daa }).unwrap();
    let added = chain
        .iter()
        .skip(1)
        .map(|b| AddedBlock {
            header: ChainBlockHeader {
                hash: b.hash,
                daa_score: b.daa,
                blue_score: b.daa,
                timestamp: 1_790_000_000_000u64 + b.daa * 100,
                ..ChainBlockHeader::default()
            },
            txs: b.txs.clone(),
        })
        .collect();
    ing.apply_batch(anchor, &VspcBatch { removed: vec![], added, wire_bytes: 0 }).unwrap();
    snapshot(ing.conn())
}

// ---------------------------------------------------------------------------------------------
// KCC-23 declarations (`indexer::kcc23`)

/// The KCC-23 example declaration (`kcc-0023.md`).
pub const KCC23_EXAMPLE: &str = r#"{"name":"Example Token","symbol":"EXT","decimals":8}"#;

/// The id of a consensus transaction (recomputed: a mutated transaction's cached id is stale).
pub fn kcc23_txid(t: &kaspa_consensus_core::tx::Transaction) -> Hash32 {
    Hash32(kaspa_consensus_core::hashing::tx::id(t).as_bytes())
}

/// A version 1 preparation transaction carrying `payload`.
///
/// It has one input funded by `h("kcc23-funding", salt)` and one plain output.
pub fn kcc23_prep(salt: u64, payload: Vec<u8>) -> kaspa_consensus_core::tx::Transaction {
    use kaspa_consensus_core::subnets::SUBNETWORK_ID_NATIVE;
    use kaspa_consensus_core::tx::{ScriptPublicKey, Transaction, TransactionInput, TransactionOutpoint, TransactionOutput};
    let funding = TransactionOutpoint::new(kaspa_consensus_core::Hash::from_bytes(h("kcc23-funding", salt).0), 0);
    let out = TransactionOutput::new(100_000_000, ScriptPublicKey::from_vec(0, vec![0x20, 0x51, 0xac]));
    Transaction::new(1, vec![TransactionInput::new(funding, vec![], 0, 0)], vec![out], 0, SUBNETWORK_ID_NATIVE, 0, payload)
}

/// The genesis of a covenant spending output `out` of `prep`, and the covenant id.
///
/// The authorising input is 0. One covenant output carries the KIP-20 genesis id of that outpoint
/// and group.
pub fn kcc23_genesis(
    prep: &kaspa_consensus_core::tx::Transaction,
    out: u32,
    salt: u64,
) -> (kaspa_consensus_core::tx::Transaction, Hash32) {
    use kaspa_consensus_core::subnets::SUBNETWORK_ID_NATIVE;
    use kaspa_consensus_core::tx::{
        CovenantBinding as Binding, ScriptPublicKey, Transaction, TransactionInput, TransactionOutpoint, TransactionOutput,
    };
    let spent = TransactionOutpoint::new(kaspa_consensus_core::Hash::from_bytes(kcc23_txid(prep).0), out);
    let spk = ScriptPublicKey::from_vec(0, [&[0xaa, 0x20][..], &h("kcc23-covenant", salt).0, &[0x87]].concat());
    let mut g = Transaction::new(
        1,
        vec![TransactionInput::new(spent, vec![], 0, 0)],
        vec![TransactionOutput::new(90_000_000, spk)],
        0,
        SUBNETWORK_ID_NATIVE,
        0,
        vec![],
    );
    let id = kaspa_consensus_core::hashing::covenant_id::covenant_id(spent, [(0u32, &g.outputs[0])].into_iter());
    g.outputs[0].covenant = Some(Binding::new(0, id));
    (g, Hash32(id.as_bytes()))
}

/// A consensus transaction as VSPC v2 reports it accepted.
///
/// At `High` verbosity (`full` false) it has no version, lock time, subnetwork and gas.
pub fn kcc23_wire(t: &kaspa_consensus_core::tx::Transaction, full: bool) -> Tx {
    Tx {
        inputs: t
            .inputs
            .iter()
            .map(|i| TxInput {
                previous_outpoint: Outpoint {
                    transaction_id: Hash32(i.previous_outpoint.transaction_id.as_bytes()),
                    index: i.previous_outpoint.index,
                },
                signature_script: HexBytes(vec![0x41; 65]),
                sequence: Some(i.sequence),
                verbose_data: Some(InputVerbose {
                    utxo_entry: Some(SpentUtxo {
                        amount: Some(100_000_000),
                        script_public_key: HexBytes(vec![0, 0, 0x20, 0x51, 0xac]),
                        block_daa_score: None,
                        covenant_id: None,
                    }),
                }),
            })
            .collect(),
        outputs: t
            .outputs
            .iter()
            .map(|o| TxOutput {
                value: o.value,
                script_public_key: HexBytes([&o.script_public_key.version().to_be_bytes()[..], o.script_public_key.script()].concat()),
                covenant: o.covenant.map(|c| CovenantBinding {
                    authorizing_input: c.authorizing_input as u32,
                    covenant_id: Hash32(c.covenant_id.as_bytes()),
                }),
            })
            .collect(),
        payload: HexBytes(t.payload.clone()),
        verbose_data: TxVerbose { transaction_id: kcc23_txid(t), block_time: 0, block_hash: None },
        version: full.then_some(t.version),
        lock_time: full.then_some(t.lock_time),
        subnetwork_id: full.then(|| HexBytes(AsRef::<[u8]>::as_ref(&t.subnetwork_id).to_vec())),
        gas: full.then_some(t.gas),
    }
}

/// Convenience for tests: a record with a client note (a payload the indexer must ignore).
pub fn note_record() -> Record {
    Record::Note { text: "kob-test/1".into() }
}
