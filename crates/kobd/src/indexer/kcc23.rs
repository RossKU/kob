//! KCC-23 token declarations, captured from preparation transactions and stored as launch proofs.
//!
//! A declaration is the metadata JSON in the payload of a version 1 *preparation transaction*
//! (kaspanet/kccs `kcc-0023.md`, see `kob_protocol::kcc23`). It is bound to a covenant id because
//! the covenant's genesis spends an output of the preparation. Storage and bounds are described in
//! `docs/spec/token-metadata.md`, section 4.
//!
//! # Capture
//!
//! Every accepted transaction whose payload is a declaration (`0x00` and one strict I-JSON object
//! of at most [`kcc23::MAX_READ_PAYLOAD`] bytes) is kept as a *candidate preparation*. A candidate
//! holds the fields its version 1 id commits to ([`ProofTx`], at most [`MAX_CANDIDATE_BYTES`]) and
//! is keyed by that id.
//!
//! An accepted transaction with a covenant output is a genesis candidate when the authorising input
//! of that output spends an output of a candidate, accepted in the same batch or earlier. The
//! launch proof of each covenant id it creates is built from the two transactions. It is kept only
//! when [`LaunchProof::verify`] accepts it. That check recomputes both ids and the covenant id, so
//! the continuation of an existing covenant is refused: its id was not created from that outpoint.
//! The first declaration of a covenant id stays, because a covenant id has one genesis.
//!
//! # Fields a `High` answer lacks
//!
//! VSPC v2 at `High` verbosity carries outpoints, sequences, outputs and payloads. It does not
//! carry the version, lock time, subnetwork or gas, which `Full` does. They are taken as the
//! standard ones (version 1, lock time 0, the native subnetwork, gas 0) unless the node reported
//! them. The fields are kept only when they hash to the transaction id the node reported. A
//! transaction that hashes otherwise, for example with a non-zero lock time, yields no candidate
//! and no proof, never a wrong one.
//!
//! # Reorgs and the record log
//!
//! Both kinds of row are stamped with the chain block that accepted the transaction and are deleted
//! when it is reverted. The record of a genesis carries a declaration section ([`DeclSection`])
//! with its own fields and the preparations it binds. A rebuild from the record log therefore
//! re-creates the proofs with the code of the live path.
//!
//! A candidate preparation that no genesis has bound is kept in the database only, never in the
//! record log. Any transaction can carry a 16 KiB `0x00{..}` payload, and the log is permanent and
//! shipped to followers.
//!
//! # Bounds
//!
//! - A genesis binds at most [`MAX_BOUND_PREPARATIONS`] preparations and declares at most
//!   [`MAX_BOUND_COVENANTS`] covenant ids. At most [`MAX_COVENANTS_TRIED`] are examined.
//! - The preparation and genesis of a pair are checked once, then each covenant id costs one
//!   binding check.
//! - A preparation is written to the record log once, in the frame of the first genesis that binds
//!   it. The frame of a later genesis names it by transaction id ([`DeclSection::refs`]), resolved
//!   from `kcc23_txs`, where the earlier genesis put it.
//! - A record that is relevant to KOB for another reason, such as a token transfer, carries a
//!   declaration section only when it binds. A preparation payload on it is a database candidate
//!   like any other.
//!
//! # Proofs
//!
//! A proof is stored once per transaction, not once per covenant id. The genesis and the
//! preparations it binds are rows of `kcc23_txs`, keyed by transaction id, and each covenant id's
//! declaration row names them. The proof JSON a client fetches is assembled on read
//! ([`proof_json`]). It is byte for byte the document that the covenant id's verified
//! [`LaunchProof`] serialises to.
//!
//! Rows with a non-empty proof column are read as they are and moved to the shared form in bounded
//! batches ([`compact_legacy`]). Candidates that no genesis spent are pruned once older than the
//! declaration window (`IndexerConfig::declaration_window_hours`, 72 h by default). A candidate is
//! kept while a declaration of the reorg window still names it, because a reverted genesis that is
//! accepted again needs its preparation.

use super::db::{DbError, DbResult};
use crate::hex::Hash32;
use crate::rpc::types::Tx;
use crate::wire::{Reader, WireError, WireResult, Writer};
use kob_protocol::kcc23::{self, LaunchProof, ProofCovenant, ProofInput, ProofOutput, ProofSpk, ProofTx};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;

/// Largest encoding of a candidate preparation, in the record log and in the database.
///
/// Its payload is at most [`kcc23::MAX_READ_PAYLOAD`] bytes, and its inputs and outputs get as much
/// again. A token preparation of KOB is a few hundred bytes. A larger transaction is not kept as a
/// candidate.
pub const MAX_CANDIDATE_BYTES: usize = 2 * kcc23::MAX_READ_PAYLOAD;

/// Most preparations one genesis binds.
///
/// They are the ones that the authorising inputs of its covenant outputs spend first, in output
/// order.
pub const MAX_BOUND_PREPARATIONS: usize = 4;
/// Most covenant ids one genesis declares.
pub const MAX_BOUND_COVENANTS: usize = 32;
/// Most distinct (authorising input, covenant id) pairs of one transaction examined for a binding.
pub const MAX_COVENANTS_TRIED: usize = 256;

/// The subnetwork id of ordinary transactions.
const NATIVE_SUBNETWORK: [u8; 20] = [0; 20];

/// Section flags of a record ([`DeclSection::encode`]).
const PREPARATION: u8 = 1;
const GENESIS: u8 = 2;
/// Some bound preparations are named by transaction id instead of carried, because an earlier frame
/// has them.
const REFS: u8 = 4;

/// The declaration section of a record.
///
/// It holds the transaction's id-relevant fields, whether it is a candidate preparation, and the
/// candidate preparations that its covenant outputs bind. The last is empty unless the transaction
/// is a genesis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclSection {
    /// The transaction's own fields (they hash to its id).
    pub tx: ProofTx,
    /// Its payload is a declaration: kept as a candidate preparation.
    pub preparation: bool,
    /// The preparations at least one of its covenant ids was verified against.
    ///
    /// Only those that the record log does not hold yet.
    pub binds: Vec<ProofTx>,
    /// Ids of bound preparations that an earlier frame of the log already holds.
    ///
    /// An earlier declaration put them in `kcc23_txs`, so they are not carried again.
    pub refs: Vec<[u8; 32]>,
}

impl DeclSection {
    /// Whether a record whose only content is this section goes to the permanent record log.
    ///
    /// A genesis does: it carries the preparations it binds, so a replay needs nothing else. A
    /// candidate that no genesis has bound stays in the database only.
    pub fn is_logged(&self) -> bool {
        !self.binds.is_empty() || !self.refs.is_empty()
    }

    /// Writes the record-log encoding of the section.
    ///
    /// It is the flags, the transaction, then, for a genesis, the preparations carried and the ones
    /// named. A frame that names none is byte for byte what the first format wrote.
    pub fn encode(&self, w: &mut Writer) {
        let flags = if self.preparation { PREPARATION } else { 0 }
            | if self.is_logged() { GENESIS } else { 0 }
            | if self.refs.is_empty() { 0 } else { REFS };
        w.u8(flags);
        put_tx(w, &self.tx);
        if self.is_logged() {
            w.var(self.binds.len() as u64);
            for p in &self.binds {
                put_tx(w, p);
            }
        }
        if !self.refs.is_empty() {
            w.var(self.refs.len() as u64);
            for r in &self.refs {
                w.raw(r);
            }
        }
    }

    /// Reads a section written by [`DeclSection::encode`].
    ///
    /// Flags that are unknown, empty or inconsistent, and a genesis without a preparation, are
    /// errors.
    pub fn decode(r: &mut Reader<'_>) -> WireResult<DeclSection> {
        let flags = r.u8()?;
        if flags & !(PREPARATION | GENESIS | REFS) != 0 || flags == 0 || (flags & REFS != 0 && flags & GENESIS == 0) {
            return Err(WireError("declaration section flags"));
        }
        let tx = get_tx(r)?;
        let mut binds = Vec::new();
        let mut refs = Vec::new();
        if flags & GENESIS != 0 {
            let n = r.count(7)?;
            for _ in 0..n {
                binds.push(get_tx(r)?);
            }
            if flags & REFS != 0 {
                let n = r.count(32)?;
                if n == 0 {
                    return Err(WireError("preparation references"));
                }
                for _ in 0..n {
                    refs.push(r.raw(32)?.try_into().expect("32"));
                }
            }
            if binds.is_empty() && refs.is_empty() {
                return Err(WireError("genesis without a preparation"));
            }
        }
        Ok(DeclSection { tx, preparation: flags & PREPARATION != 0, binds, refs })
    }
}

/// Writes the compact encoding of a [`ProofTx`].
pub fn put_tx(w: &mut Writer, t: &ProofTx) {
    w.var(t.version as u64);
    w.var(t.inputs.len() as u64);
    for i in &t.inputs {
        w.raw(&i.transaction_id);
        w.var(i.index as u64);
        w.var(i.sequence);
    }
    w.var(t.outputs.len() as u64);
    for o in &t.outputs {
        w.var(o.value);
        w.var(o.script_public_key.version as u64);
        w.bytes(&o.script_public_key.script);
        match &o.covenant {
            Some(c) => {
                w.u8(1);
                w.var(c.authorizing_input as u64);
                w.raw(&c.covenant_id);
            }
            None => w.u8(0),
        }
    }
    w.var(t.lock_time);
    w.bytes(&t.subnetwork_id);
    w.var(t.gas);
    w.bytes(&t.payload);
}

fn small<T: TryFrom<u64>>(v: u64, what: &'static str) -> WireResult<T> {
    T::try_from(v).map_err(|_| WireError(what))
}

/// Reads a transaction written by [`put_tx`].
pub fn get_tx(r: &mut Reader<'_>) -> WireResult<ProofTx> {
    let version = small(r.var()?, "transaction version")?;
    let n = r.count(34)?;
    let mut inputs = Vec::with_capacity(n);
    for _ in 0..n {
        let transaction_id: [u8; 32] = r.raw(32)?.try_into().expect("32");
        inputs.push(ProofInput { transaction_id, index: small(r.var()?, "input index")?, sequence: r.var()? });
    }
    let n = r.count(4)?;
    let mut outputs = Vec::with_capacity(n);
    for _ in 0..n {
        let value = r.var()?;
        let version = small(r.var()?, "script version")?;
        let script = r.bytes()?.to_vec();
        let covenant = match r.u8()? {
            0 => None,
            1 => Some(ProofCovenant {
                authorizing_input: small(r.var()?, "authorizing input")?,
                covenant_id: r.raw(32)?.try_into().expect("32"),
            }),
            _ => return Err(WireError("covenant tag")),
        };
        outputs.push(ProofOutput { value, script_public_key: ProofSpk { version, script }, covenant });
    }
    Ok(ProofTx {
        version,
        inputs,
        outputs,
        lock_time: r.var()?,
        subnetwork_id: r.bytes()?.to_vec(),
        gas: r.var()?,
        payload: r.bytes()?.to_vec(),
    })
}

/// [`put_tx`] into a buffer of its own, which is the database form of a candidate.
pub fn encode_tx(t: &ProofTx) -> Vec<u8> {
    let mut w = Writer::new();
    put_tx(&mut w, t);
    w.buf
}

/// The transaction in an [`encode_tx`] buffer. Nothing may follow it.
pub fn decode_tx(b: &[u8]) -> WireResult<ProofTx> {
    let mut r = Reader::new(b);
    let t = get_tx(&mut r)?;
    if !r.done() {
        return Err(WireError("trailing bytes after a transaction"));
    }
    Ok(t)
}

/// The id of a [`ProofTx`], or `None` for a subnetwork id that is not 20 bytes.
pub fn proof_txid(t: &ProofTx) -> Option<Hash32> {
    t.to_tx().ok().map(|tx| Hash32(kaspa_consensus_core::hashing::tx::id(&tx).as_bytes()))
}

/// The id-relevant fields of an accepted transaction.
///
/// The fields a `High` answer lacks are taken as the standard ones (see the module docs). The
/// result is `None` when the fields do not hash to the id the node reported.
pub fn proof_tx(tx: &Tx) -> Option<ProofTx> {
    let p = proof_fields(tx, true)?;
    (proof_txid(&p) == Some(tx.verbose_data.transaction_id)).then_some(p)
}

/// The fields of `tx` that its version 1 id commits to, as the node reported them.
///
/// With `standard`, a field a `High` answer lacks (the version, the lock time, the subnetwork,
/// the gas, an input sequence) is taken as the standard one. Without it, a missing field gives
/// `None`. `None` too for an output whose script public key has no version. The id is not
/// checked here.
pub fn proof_fields(tx: &Tx, standard: bool) -> Option<ProofTx> {
    let or_standard = |v: Option<u64>| if standard { Some(v.unwrap_or(0)) } else { v };
    let inputs = tx
        .inputs
        .iter()
        .map(|i| {
            Some(ProofInput {
                transaction_id: i.previous_outpoint.transaction_id.0,
                index: i.previous_outpoint.index,
                sequence: or_standard(i.sequence)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let outputs = tx
        .outputs
        .iter()
        .map(|o| {
            let spk = &o.script_public_key.0;
            let version = u16::from_be_bytes([*spk.first()?, *spk.get(1)?]);
            let covenant = match &o.covenant {
                Some(c) => {
                    Some(ProofCovenant { authorizing_input: u16::try_from(c.authorizing_input).ok()?, covenant_id: c.covenant_id.0 })
                }
                None => None,
            };
            Some(ProofOutput { value: o.value, script_public_key: ProofSpk { version, script: spk[2..].to_vec() }, covenant })
        })
        .collect::<Option<Vec<_>>>()?;
    let subnetwork_id = match &tx.subnetwork_id {
        Some(s) => s.0.clone(),
        None if standard => NATIVE_SUBNETWORK.to_vec(),
        None => return None,
    };
    Some(ProofTx {
        version: if standard { tx.version.unwrap_or(1) } else { tx.version? },
        inputs,
        outputs,
        lock_time: or_standard(tx.lock_time)?,
        subnetwork_id,
        gas: or_standard(tx.gas)?,
        payload: tx.payload.0.clone(),
    })
}

/// Whether the payload of a transaction of this version is a declaration a reader accepts.
pub fn is_declaration(version: u16, payload: &[u8]) -> bool {
    version == 1 && kcc23::looks_like_declaration(payload) && kcc23::decode_limited(payload, kcc23::MAX_READ_PAYLOAD).is_ok()
}

/// A covenant id that a genesis creates from an output of one of the preparations, verified.
pub struct Binding {
    /// Index into the preparations.
    pub prep: usize,
    /// The covenant id the genesis created.
    pub covenant_id: Hash32,
    /// The recomputed id of the preparation.
    pub preparation_txid: [u8; 32],
}

/// Every covenant id of `genesis` that is bound to one of `preps` as [`LaunchProof::verify`]
/// demands.
///
/// `genesis_id` is the id of `genesis`. A covenant id qualifies when its authorising input spends
/// an output of one of `preps`. At most [`MAX_BOUND_COVENANTS`] are returned, out of
/// [`MAX_COVENANTS_TRIED`] examined.
///
/// The transactions are rebuilt and hashed, and the declaration decoded, once per preparation and
/// genesis, not once per covenant id. A covenant id then costs one binding check.
pub fn bindings(genesis: &ProofTx, genesis_id: &Hash32, preps: &[ProofTx]) -> Vec<Binding> {
    use kaspa_consensus_core::Hash;
    // Per preparation, built when a covenant output first names it. `Some(None)` means it fails the
    // id-independent checks.
    type Built = Option<(kaspa_consensus_core::tx::Transaction, Hash)>;
    let ids: Vec<Option<Hash32>> = preps.iter().map(proof_txid).collect();
    let mut prepared: Vec<Option<Built>> = (0..preps.len()).map(|_| None).collect();
    let genesis_tx = match genesis.to_tx() {
        Ok(t) if proof_txid(genesis).as_ref() == Some(genesis_id) => t,
        _ => return Vec::new(),
    };
    let mut seen: HashSet<(u16, [u8; 32])> = HashSet::new();
    let mut out: Vec<Binding> = Vec::new();
    let orders = order_covenants(genesis);
    for c in genesis.outputs.iter().filter_map(|o| o.covenant.as_ref()) {
        if out.len() >= MAX_BOUND_COVENANTS || seen.len() >= MAX_COVENANTS_TRIED {
            break;
        }
        // an order placed in the genesis (a curve) shares the authorising input: it is no token
        if orders.contains(&c.covenant_id) {
            continue;
        }
        if !seen.insert((c.authorizing_input, c.covenant_id)) || out.iter().any(|b: &Binding| b.covenant_id.0 == c.covenant_id) {
            continue;
        }
        let Some(input) = genesis.inputs.get(c.authorizing_input as usize) else { continue };
        let Some(k) = ids.iter().position(|id| id.is_some_and(|id| id.0 == input.transaction_id)) else { continue };
        let built = prepared[k].get_or_insert_with(|| {
            let tx = preps[k].to_tx().ok()?;
            kcc23::check_launch(&tx, &genesis_tx).ok()?;
            Some((tx, Hash::from_bytes(input.transaction_id)))
        });
        match built {
            Some((tx, id)) if kcc23::is_bound(tx, *id, &genesis_tx, Hash::from_bytes(c.covenant_id)) => {
                out.push(Binding { prep: k, covenant_id: Hash32(c.covenant_id), preparation_txid: input.transaction_id })
            }
            _ => tracing::debug!(covenant_id = %Hash32(c.covenant_id), "not a KCC-23 genesis"),
        }
    }
    out
}

/// The covenant ids of the outputs a KOB1 payload of `genesis` places orders at.
fn order_covenants(genesis: &ProofTx) -> HashSet<[u8; 32]> {
    let Ok(Some(p)) = kob_protocol::payload::decode(&genesis.payload) else { return HashSet::new() };
    p.records
        .iter()
        .filter_map(|r| match r {
            kob_protocol::payload::Record::Order { output, .. } => {
                genesis.outputs.get(*output as usize)?.covenant.as_ref().map(|c| c.covenant_id)
            }
            _ => None,
        })
        .collect()
}

fn candidate(conn: &Connection, txid: &Hash32) -> DbResult<Option<ProofTx>> {
    let b: Option<Vec<u8>> =
        conn.prepare_cached("SELECT tx FROM kcc23_candidates WHERE txid = ?1")?.query_row([&txid.0[..]], |r| r.get(0)).optional()?;
    Ok(b.and_then(|b| decode_tx(&b).ok()))
}

/// The declaration section of an accepted transaction, looked up against the stored candidates.
///
/// The result is `None` when the transaction is neither a candidate preparation nor a verified
/// genesis.
pub fn extract(conn: &Connection, tx: &Tx) -> DbResult<Option<DeclSection>> {
    let version = tx.version.unwrap_or(1);
    let prepares = is_declaration(version, &tx.payload.0);
    let mut preps = Vec::new();
    if version >= 1 {
        let mut asked: HashSet<Hash32> = HashSet::new();
        // Bounded: one primary-key lookup per distinct spent transaction, and few preparations.
        for c in tx.outputs.iter().filter_map(|o| o.covenant.as_ref()).take(MAX_COVENANTS_TRIED) {
            if preps.len() >= MAX_BOUND_PREPARATIONS {
                break;
            }
            let Some(input) = tx.inputs.get(c.authorizing_input as usize) else { continue };
            let prev = input.previous_outpoint.transaction_id;
            if asked.insert(prev) {
                preps.extend(candidate(conn, &prev)?);
            }
        }
    }
    if !prepares && preps.is_empty() {
        return Ok(None);
    }
    let txid = tx.verbose_data.transaction_id;
    let Some(me) = proof_tx(tx) else {
        tracing::debug!(%txid, "a KCC-23 candidate whose fields do not hash to its id with the standard version, lock time, subnetwork and gas: not kept");
        return Ok(None);
    };
    let preparation = prepares && encode_tx(&me).len() <= MAX_CANDIDATE_BYTES;
    // The preparations a covenant id was verified against. The first genesis carries one in full,
    // because nothing of the store names it yet. Later ones name it by id.
    let (mut binds, mut refs): (Vec<ProofTx>, Vec<[u8; 32]>) = (vec![], vec![]);
    if !preps.is_empty() {
        let found = bindings(&me, &txid, &preps);
        for p in preps.into_iter().enumerate().filter(|(k, _)| found.iter().any(|b| b.prep == *k)).map(|(_, p)| p) {
            match proof_txid(&p) {
                Some(id) if stored_tx(conn, &id.0)?.is_some() => refs.push(id.0),
                _ => binds.push(p),
            }
        }
    }
    if !preparation && binds.is_empty() && refs.is_empty() {
        return Ok(None);
    }
    Ok(Some(DeclSection { tx: me, preparation, binds, refs }))
}

/// A transaction of `kcc23_txs`, the table of the transactions that declarations name.
fn stored_tx(conn: &Connection, id: &[u8; 32]) -> DbResult<Option<ProofTx>> {
    let b: Option<Vec<u8>> =
        conn.prepare_cached("SELECT tx FROM kcc23_txs WHERE txid = ?1")?.query_row([&id[..]], |r| r.get(0)).optional()?;
    Ok(b.and_then(|b| decode_tx(&b).ok()))
}

/// Applies a record's declaration section in chain block `seq`, with DAA `daa`.
///
/// It stores the candidate and the verified proofs of a genesis. The first declaration of a
/// covenant id stays. Returns the covenant ids that got a declaration.
pub fn apply(conn: &Connection, seq: i64, daa: u64, txid: &Hash32, d: &DeclSection) -> DbResult<Vec<Hash32>> {
    if d.preparation {
        conn.prepare_cached("INSERT OR IGNORE INTO kcc23_candidates (txid, tx, created_block, daa) VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![&txid.0[..], encode_tx(&d.tx), seq, daa as i64])?;
    }
    let mut declared = Vec::new();
    if !d.is_logged() {
        return Ok(declared);
    }
    // The preparations the frame carries, then the ones it names, which an earlier declaration
    // stored.
    let mut preps = d.binds.clone();
    for r in &d.refs {
        match stored_tx(conn, r)? {
            Some(p) => preps.push(p),
            None => {
                tracing::warn!(preparation = %Hash32(*r), genesis = %txid, "a KCC-23 genesis names a preparation the store lacks: no declaration")
            }
        }
    }
    for b in bindings(&d.tx, txid, &preps) {
        // The proof is assembled on read from the two transactions, which are stored once each. The
        // proof column stays empty.
        let n = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO kcc23_declarations (covenant_id, proof, preparation_txid, genesis_txid, genesis_block, genesis_daa) \
                 VALUES (?1, '', ?2, ?3, ?4, ?5)",
            )?
            .execute(params![&b.covenant_id.0[..], &b.preparation_txid[..], &txid.0[..], seq, daa as i64])?;
        if n > 0 {
            let mut put = conn.prepare_cached("INSERT OR IGNORE INTO kcc23_txs (txid, tx) VALUES (?1, ?2)")?;
            put.execute(params![&txid.0[..], encode_tx(&d.tx)])?;
            put.execute(params![&b.preparation_txid[..], encode_tx(&preps[b.prep])])?;
            put_lock(conn, &preps[b.prep], &d.tx, seq, &b.covenant_id)?;
            declared.push(b.covenant_id);
        }
    }
    Ok(declared)
}

/// Deletes what chain block `seq` added.
///
/// That is its candidates and declarations, and the transactions that no declaration names any
/// more. Returns the number of declarations deleted. A candidate that no genesis bound is not in
/// the record log, so it does not make a revert relevant to it.
pub fn revert(conn: &Connection, seq: i64) -> DbResult<usize> {
    conn.prepare_cached("DELETE FROM kcc23_candidates WHERE created_block = ?1")?.execute([seq])?;
    let named: Vec<Vec<u8>> = {
        let mut st = conn.prepare_cached(
            "SELECT genesis_txid FROM kcc23_declarations WHERE genesis_block = ?1 UNION SELECT preparation_txid FROM kcc23_declarations WHERE genesis_block = ?1",
        )?;
        let v = st.query_map([seq], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        v
    };
    let n = conn.prepare_cached("DELETE FROM kcc23_declarations WHERE genesis_block = ?1")?.execute([seq])?;
    for t in named {
        conn.prepare_cached(
            "DELETE FROM kcc23_txs WHERE txid = ?1 AND NOT EXISTS (SELECT 1 FROM kcc23_declarations WHERE genesis_txid = ?1) \
             AND NOT EXISTS (SELECT 1 FROM kcc23_declarations WHERE preparation_txid = ?1)",
        )?
        .execute([t])?;
    }
    Ok(n)
}

/// Bytes a candidate's row and keys are counted for beside its encoding (`length(tx)`).
///
/// The trigger of `counters.kcc23_candidate_bytes` (schema.sql) adds the same.
pub const CANDIDATE_ROW_BYTES: i64 = 64;

/// Most bytes the candidates hold: their encodings plus [`CANDIDATE_ROW_BYTES`] each. Beyond it
/// the oldest go first.
///
/// It is the 8,192 candidates of [`MAX_CANDIDATE_BYTES`] each that an earlier build kept. The bound
/// is on bytes, not rows, so a flood of small preparations has to fill as many bytes as large
/// ones do. Each byte of an encoding is a byte of the accepted transaction (signature scripts are
/// not kept), and each such byte costs at least one gram of mass. To push out an honest
/// preparation before its genesis, one has to get about 256 MiB of transactions accepted in between:
/// some 540 full blocks, about 54 seconds of the whole network at 10 blocks per second and 500,000
/// grams a block. A bound of 8,192 rows took 8,192 small transactions, a few seconds of blocks.
pub const MAX_CANDIDATE_STORE_BYTES: i64 = 8_192 * MAX_CANDIDATE_BYTES as i64;

/// Deletes the candidates accepted before DAA `before` that no stored declaration names, and,
/// while the candidates hold more than [`MAX_CANDIDATE_STORE_BYTES`], the oldest of those.
///
/// Only declarations of the stored chain blocks, the reorg window, count. The bytes held are a
/// counter the triggers keep, so the check is one row, and the oldest are walked only while there
/// is too much.
pub fn prune(conn: &Connection, before: u64) -> DbResult<usize> {
    prune_to(conn, before, MAX_CANDIDATE_STORE_BYTES)
}

/// [`prune`] with a bound of `budget` bytes.
pub(crate) fn prune_to(conn: &Connection, before: u64, budget: i64) -> DbResult<usize> {
    const UNNAMED: &str = "NOT EXISTS (SELECT 1 FROM kcc23_declarations d JOIN blocks b ON b.seq = d.genesis_block \
                           WHERE d.preparation_txid = kcc23_candidates.txid)";
    let mut n =
        conn.prepare_cached(&format!("DELETE FROM kcc23_candidates WHERE daa < ?1 AND {UNNAMED}"))?.execute([before as i64])?;
    let held = candidate_bytes(conn)?;
    if held <= budget {
        return Ok(n);
    }
    // The oldest unnamed first, until what is left fits. The walk stops there.
    let mut over = held - budget;
    let doomed: Vec<Vec<u8>> = {
        let mut st = conn.prepare_cached(&format!(
            "SELECT txid, length(tx) + {CANDIDATE_ROW_BYTES} FROM kcc23_candidates WHERE {UNNAMED} ORDER BY daa, txid"
        ))?;
        let mut rows = st.query([])?;
        let mut v = vec![];
        while over > 0 {
            let Some(r) = rows.next()? else { break };
            over -= r.get::<_, i64>(1)?;
            v.push(r.get(0)?);
        }
        v
    };
    let mut del = conn.prepare_cached("DELETE FROM kcc23_candidates WHERE txid = ?1")?;
    for t in doomed {
        n += del.execute([t])?;
    }
    Ok(n)
}

/// The bytes the candidates hold (`counters.kcc23_candidate_bytes`).
pub fn candidate_bytes(conn: &Connection) -> DbResult<i64> {
    Ok(conn
        .prepare_cached("SELECT n FROM counters WHERE name = 'kcc23_candidate_bytes'")?
        .query_row([], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}

/// The launch proof (JSON, `kob-kcc23-proof/1`) the indexer holds for a covenant id.
pub fn proof_json(conn: &Connection, covenant_id: &Hash32) -> DbResult<Option<String>> {
    let row: Option<(String, Vec<u8>, Vec<u8>)> = conn
        .prepare_cached("SELECT proof, preparation_txid, genesis_txid FROM kcc23_declarations WHERE covenant_id = ?1")?
        .query_row([&covenant_id.0[..]], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((stored, prep, gen)) = row else { return Ok(None) };
    if !stored.is_empty() {
        return Ok(Some(stored)); // a row an earlier build wrote
    }
    let tx = |id: &[u8]| -> DbResult<ProofTx> {
        let b: Vec<u8> = conn
            .prepare_cached("SELECT tx FROM kcc23_txs WHERE txid = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| DbError::Invalid("a KCC-23 declaration names a transaction the store lacks".into()))?;
        decode_tx(&b).map_err(|e| DbError::Invalid(format!("stored KCC-23 transaction: {e}")))
    };
    let proof =
        LaunchProof { format: kcc23::PROOF_FORMAT.into(), covenant_id: covenant_id.0, preparation: tx(&prep)?, genesis: tx(&gen)? };
    Ok(Some(serde_json::to_string(&proof).map_err(|e| DbError::Invalid(format!("launch proof: {e}")))?))
}

pub(crate) fn metadata_key(id: &Hash32) -> String {
    format!("kcc23:{id}")
}

/// The launch proof held for a covenant id: the one captured from the chain, else one fetched from a peer
/// (`kobd db fetch-declarations`). The covenant id commits to the declaration, so both say the same about the token.
pub(crate) fn metadata_proof(conn: &Connection, id: &Hash32) -> DbResult<Option<String>> {
    match proof_json(conn, id)? {
        Some(json) => Ok(Some(json)),
        None => Ok(super::db::meta_get(conn, &metadata_key(id))?),
    }
}

/// Moves declarations stored with a whole proof to the shared form, `limit` at most.
///
/// Such a row holds the whole proof once per covenant id. The preparation and genesis go to
/// `kcc23_txs` once and the proof column is emptied. A row whose proof does not parse, or does not
/// serialise back to the stored document, is left as it is.
///
/// Each call is one short transaction, so a large store is converted in steps: call it until it
/// returns 0. An interrupted run resumes. The pages the proofs held are reused by the database, and
/// the file shrinks only on a `VACUUM`. Returns the rows converted.
pub fn compact_legacy(conn: &Connection, limit: usize) -> DbResult<usize> {
    let tx = conn.unchecked_transaction()?;
    let mut done = 0;
    // In rowid order, so a row that does not convert, such as a hand-edited one, is passed over and
    // never read again at the head of the scan. Only rows that changed count.
    let mut after = 0i64;
    'pages: loop {
        let rows: Vec<(i64, Vec<u8>, String)> = {
            let mut st = tx.prepare_cached(
                "SELECT rowid, covenant_id, proof FROM kcc23_declarations WHERE proof != '' AND rowid > ?1 ORDER BY rowid LIMIT ?2",
            )?;
            let v = st
                .query_map(params![after, limit.max(1) as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            v
        };
        let Some(last) = rows.last().map(|r| r.0) else { break };
        after = last;
        for (_, cov, json) in rows {
            let Ok(p) = serde_json::from_str::<LaunchProof>(&json) else { continue };
            let (Some(pid), Some(gid)) = (proof_txid(&p.preparation), proof_txid(&p.genesis)) else { continue };
            // Only a proof that assembles back to the very document that was stored is replaced, so
            // nothing is lost.
            if serde_json::to_string(&p).ok().as_deref() != Some(json.as_str()) {
                continue;
            }
            let changed = tx
                .prepare_cached(
                    "UPDATE kcc23_declarations SET proof = '' WHERE covenant_id = ?1 AND preparation_txid = ?2 AND genesis_txid = ?3",
                )?
                .execute(params![cov, &pid.0[..], &gid.0[..]])?;
            if changed == 0 {
                continue;
            }
            let mut put = tx.prepare_cached("INSERT OR IGNORE INTO kcc23_txs (txid, tx) VALUES (?1, ?2)")?;
            put.execute(params![&pid.0[..], encode_tx(&p.preparation)])?;
            put.execute(params![&gid.0[..], encode_tx(&p.genesis)])?;
            done += 1;
            if done >= limit {
                break 'pages;
            }
        }
    }
    tx.commit()?;
    Ok(done)
}

/// The key of the creator lock a preparation's declaration names, if it names one that parses.
///
/// Only the index [`creator_locks`] reads is keyed by it. The read verifies the proof again.
fn lock_key(prep: &ProofTx) -> Option<[u8; 32]> {
    let d = kcc23::TokenDeclaration::from_payload(&prep.payload).ok()?;
    Some(kob_protocol::creator_lock::CreatorLock::parse_hex(d.lock.as_deref()?)?.key)
}

/// The time and the locked genesis output of the automatic creator lock that the proof of
/// `covenant_id` (`prep`, `genesis`) verifies to, if it names one.
fn auto_lock_of(prep: &ProofTx, genesis: &ProofTx, covenant_id: &Hash32) -> Option<(u64, u32)> {
    let d = kcc23::TokenDeclaration::from_payload(&prep.payload).ok()?;
    if d.lock_kind() != kob_protocol::creator_lock::LockKind::Auto {
        return None;
    }
    let proof = LaunchProof {
        format: kcc23::PROOF_FORMAT.into(),
        covenant_id: covenant_id.0,
        preparation: prep.clone(),
        genesis: genesis.clone(),
    };
    let l = proof.verify().ok()?.lock?;
    (l.kind == kob_protocol::creator_lock::LockKind::Auto).then(|| l.outputs.first().map(|o| (l.until, o.index))).flatten()
}

/// Indexes the creator lock that the declaration of `covenant_id` (genesis block `seq`, bound to
/// `prep`, the genesis `genesis`) names: by its key, and an automatic one by its time.
fn put_lock(conn: &Connection, prep: &ProofTx, genesis: &ProofTx, seq: i64, covenant_id: &Hash32) -> DbResult<()> {
    if let Some(key) = lock_key(prep) {
        conn.prepare_cached("INSERT OR IGNORE INTO kcc23_locks (lock_key, genesis_block, covenant_id) VALUES (?1, ?2, ?3)")?
            .execute(params![&key[..], seq, &covenant_id.0[..]])?;
        if let Some((until, idx)) = auto_lock_of(prep, genesis, covenant_id) {
            let gid = genesis.to_tx().map_err(|e| DbError::Invalid(format!("genesis: {e}")))?.id();
            conn.prepare_cached(
                "INSERT OR IGNORE INTO kcc23_auto_locks (until, covenant_id, genesis_block, genesis_txid, idx) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![until as i64, &covenant_id.0[..], seq, &gid.as_bytes()[..], idx as i64])?;
        }
    }
    Ok(())
}

/// Fills `kcc23_locks` and `kcc23_auto_locks` once for a store whose declarations an earlier build
/// wrote (`meta.kcc23_locks`, `meta.kcc23_auto_locks`).
///
/// Returns the locks indexed, or `None` when it was done before.
pub fn backfill_locks(conn: &Connection) -> DbResult<Option<usize>> {
    if super::db::meta_get(conn, "kcc23_locks")?.is_some() && super::db::meta_get(conn, "kcc23_auto_locks")?.is_some() {
        return Ok(None);
    }
    let tx = conn.unchecked_transaction()?;
    let rows: Vec<(Vec<u8>, i64)> = {
        let mut st = tx.prepare("SELECT covenant_id, genesis_block FROM kcc23_declarations ORDER BY covenant_id")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        v
    };
    let mut n = 0;
    for (id, seq) in rows {
        let Ok(id) = <[u8; 32]>::try_from(id.as_slice()) else { continue };
        let Some(json) = proof_json(&tx, &Hash32(id))? else { continue };
        let Ok(p) = serde_json::from_str::<LaunchProof>(&json) else { continue };
        if lock_key(&p.preparation).is_some() {
            put_lock(&tx, &p.preparation, &p.genesis, seq, &Hash32(id))?;
            n += 1;
        }
    }
    super::db::meta_set(&tx, "kcc23_locks", "1")?;
    super::db::meta_set(&tx, "kcc23_auto_locks", "1")?;
    tx.commit()?;
    Ok(Some(n))
}

/// Most index rows one [`creator_locks`] call reads beyond its `limit`.
///
/// A row is passed over when its proof does not verify to the key or its lock holds nothing any
/// more. Past this many such rows the page ends early, with a cursor.
pub const CREATOR_LOCKS_SLACK: usize = 64;

/// The declared creator locks of `key` (`kob_protocol::creator_lock`), at most `limit`, after the
/// position `after` (`(genesis block, covenant id)`, exclusive), and the position to go on from
/// when there may be more.
///
/// The declarations that name a lock for `key` are read from the index `kcc23_locks`, in the
/// order of their genesis block, then covenant id. Each is verified again, and kept when its lock,
/// verified against the genesis, opens to `key`, and still holds tokens: one of its locked genesis
/// outputs is an unspent holding (`token_holdings`). A lock whose outputs were all spent
/// (unlocked, or a spent row the pruning removed) is not listed. At most `limit` +
/// [`CREATOR_LOCKS_SLACK`] index rows are read (this was a scan of
/// every stored declaration).
#[allow(clippy::type_complexity)]
pub fn creator_locks(
    conn: &Connection,
    key: &[u8; 32],
    limit: usize,
    after: Option<(i64, &[u8])>,
) -> DbResult<(Vec<kcc23::VerifiedDeclaration>, Option<(i64, Vec<u8>)>)> {
    let (from_block, from_id) = after.unwrap_or((i64::MIN, &[]));
    let budget = limit.saturating_add(CREATOR_LOCKS_SLACK);
    let rows: Vec<(i64, Vec<u8>)> = {
        let mut st = conn.prepare_cached(
            "SELECT genesis_block, covenant_id FROM kcc23_locks WHERE lock_key = ?1 AND (genesis_block, covenant_id) > (?2, ?3) \
             ORDER BY genesis_block, covenant_id LIMIT ?4",
        )?;
        let v = st
            .query_map(params![&key[..], from_block, from_id, budget.saturating_add(1) as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        v
    };
    if limit == 0 {
        return Ok((vec![], None));
    }
    let mut out = vec![];
    for (k, (_, id)) in rows.iter().enumerate() {
        if out.len() >= limit || k >= budget {
            // More rows follow: go on after the last one read.
            let (s, i) = rows[k - 1].clone();
            return Ok((out, Some((s, i))));
        }
        let Ok(cov) = <[u8; 32]>::try_from(id.as_slice()) else { continue };
        let Some(v) = verified(conn, &Hash32(cov))? else { continue };
        if v.lock.as_ref().is_some_and(|l| l.key == *key) && lock_holds(conn, &v)? {
            out.push(v);
        }
    }
    Ok((out, None))
}

/// Verified declarations [`verified`] keeps; it starts again when full.
const VERIFIED_CACHE_MAX: usize = 4_096;

/// The stored launch proof of `covenant_id`, verified (`LaunchProof::verify`); `None` when there is
/// none or it does not verify.
///
/// A proof is decoded and verified once per process: the result is kept under the covenant id and
/// the two transaction ids, which commit to everything it is made of. A list of locks then costs a
/// seek per row, not two transactions decoded and verified per row and request (`?due=`, finding R3C2-1).
fn verified(conn: &Connection, covenant_id: &Hash32) -> DbResult<Option<kcc23::VerifiedDeclaration>> {
    type Key = ([u8; 32], Vec<u8>, Vec<u8>);
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<Key, kcc23::VerifiedDeclaration>>> =
        std::sync::OnceLock::new();
    let ids: Option<(Vec<u8>, Vec<u8>)> = conn
        .prepare_cached("SELECT preparation_txid, genesis_txid FROM kcc23_declarations WHERE covenant_id = ?1")?
        .query_row([&covenant_id.0[..]], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((prep, gen)) = ids else { return Ok(None) };
    let key = (covenant_id.0, prep, gen);
    let cache = CACHE.get_or_init(Default::default);
    if let Some(v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(Some(v.clone()));
    }
    let Some(json) = proof_json(conn, covenant_id)? else { return Ok(None) };
    let Ok(v) = serde_json::from_str::<LaunchProof>(&json).map_err(|e| e.to_string()).and_then(|p| p.verify()) else {
        return Ok(None);
    };
    let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
    if c.len() >= VERIFIED_CACHE_MAX {
        c.clear();
    }
    c.insert(key, v.clone());
    Ok(Some(v))
}

/// Most automatic locks one [`due_locks`] call returns.
pub const DUE_LOCKS_MAX: usize = 200;

/// The automatic creator locks due at `now_ms` (`until <= now_ms`) whose locked output is still an
/// unspent holding, the earliest first, at most `limit` (and [`DUE_LOCKS_MAX`]). Each is verified
/// again from its proof. A released lock leaves the list, since its locked output is spent.
pub fn due_locks(conn: &Connection, now_ms: u64, limit: usize) -> DbResult<Vec<kcc23::VerifiedDeclaration>> {
    let limit = limit.min(DUE_LOCKS_MAX);
    if limit == 0 {
        return Ok(vec![]);
    }
    let rows: Vec<Vec<u8>> = {
        let mut st = conn.prepare_cached(concat!(
            // The locks still holding (`kcc23_auto_live`): the released ones are not read.
            "SELECT a.covenant_id FROM kcc23_auto_live l CROSS JOIN kcc23_auto_locks a ON a.until = l.until AND a.covenant_id = l.covenant_id \
             WHERE l.until <= ?1 AND EXISTS (SELECT 1 FROM token_holdings h WHERE h.tx_id = ",
            super::ids::tx_of!("a.genesis_txid"),
            " AND h.idx = a.idx AND h.spent_block IS NULL) ORDER BY l.until, l.covenant_id LIMIT ?2"
        ))?;
        let v =
            st.query_map(params![now_ms.min(i64::MAX as u64) as i64, limit as i64], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        v
    };
    let mut out = vec![];
    for id in rows {
        let Ok(cov) = <[u8; 32]>::try_from(id.as_slice()) else { continue };
        let Some(v) = verified(conn, &Hash32(cov))? else { continue };
        if v.lock.as_ref().is_some_and(|l| l.kind == kob_protocol::creator_lock::LockKind::Auto && l.until <= now_ms) {
            out.push(v);
        }
    }
    Ok(out)
}

/// Whether a verified creator lock still holds tokens: one of its genesis outputs is an unspent holding.
fn lock_holds(conn: &Connection, v: &kcc23::VerifiedDeclaration) -> DbResult<bool> {
    let Some(l) = &v.lock else { return Ok(false) };
    let mut st = conn.prepare_cached(concat!(
        "SELECT 1 FROM token_holdings WHERE tx_id = ",
        super::ids::tx_of!("?1"),
        " AND idx = ?2 AND spent_block IS NULL"
    ))?;
    for o in &l.outputs {
        if st.exists(params![&v.genesis_txid[..], o.index as i64])? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the indexer holds a declaration for a covenant id.
pub fn declared(conn: &Connection, covenant_id: &Hash32) -> DbResult<bool> {
    Ok(conn.prepare_cached("SELECT 1 FROM kcc23_declarations WHERE covenant_id = ?1")?.exists([&covenant_id.0[..]])?)
}

/// The decimals the indexer's declaration of a covenant id names.
///
/// `None` means no declaration, and `Some(None)` a declaration that names no usable `decimals`. The
/// stored proof ([`metadata_proof`]) was verified when it was kept, so only the declaration's own payload is read again.
///
/// The views and the listing rules read the same answer. A view that named decimals the rules do not hold orders to
/// would make clients price at a scale that this index lists beside any other.
pub fn declaration_decimals(conn: &Connection, covenant_id: &Hash32) -> DbResult<Option<Option<u32>>> {
    let Some(json) = metadata_proof(conn, covenant_id)? else { return Ok(None) };
    let decimals = serde_json::from_str::<LaunchProof>(&json)
        .ok()
        .and_then(|p| kcc23::TokenDeclaration::from_payload(&p.preparation.payload).ok())
        .and_then(|d| d.decimals)
        .map(u32::from);
    Ok(Some(decimals))
}

#[cfg(test)]
#[path = "kcc23_tests.rs"]
mod tests;
