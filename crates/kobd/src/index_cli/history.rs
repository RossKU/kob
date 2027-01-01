//! Explicit archive handoff only. Neither the follower nor the executor fetches an archive.
//! The operator trusts a publisher for the historical prefix. Mirrors only supply bytes.

mod chunks;
mod transfer;
pub(super) mod verify;

use crate::config::IndexerConfig;
use crate::hex::Hash32;
use crate::indexer::{
    archive, db, ingest, kcc23, load_tokens,
    lock::WriterLock,
    packed, processor,
    recordlog::{self, LogOp},
};
use crate::matcher::wallet::{check_permissions, wipe};
use crate::rpc::ChainSource;
use crate::version;
use anyhow::{ensure, Context, Result};
use clap::Args;
use secp256k1::{schnorr::Signature, Keypair, Message, XOnlyPublicKey, SECP256K1};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use transfer::{why, Why};

const FORMAT: &str = "kob-index-history/1";
const MANIFEST: &str = "manifest.json";
/// The signed manifest a download belongs to.
const RECEIPT: &str = "bootstrap.json";
const DB: &str = "index.sqlite3";
const MAX_MANIFEST: u64 = 4 << 20;
const MAX_LIFETIME: u64 = 86400;
#[derive(Args)]
pub struct Publish {
    /// Rebuild a temporary index from the log and compare indexed facts before signing.
    #[arg(long)]
    verify_replay: bool,
    /// New output directory. Publish only this directory.
    #[arg(long)]
    out: PathBuf,
    /// Optional local inventory.json and proofs/ directory for historical KCC-23 metadata.
    #[arg(long)]
    metadata_dir: Option<PathBuf>,
    /// Dedicated offline archive key file (32 random bytes, owner only).
    #[arg(long)]
    signing_key: PathBuf,
    /// Increasing release number for this publisher and network.
    #[arg(long)]
    sequence: u64,
    /// Seconds before a joining indexer must obtain a fresher archive (maximum one day).
    #[arg(long, default_value_t = 21600)]
    lifetime: u64,
}

#[derive(Args)]
pub struct BootstrapOpts {
    /// Archive directory or HTTPS base URL. Repeat for independent mirrors.
    #[arg(long, required = true)]
    peer: Vec<String>,
    /// Publisher's x-only public key, obtained independently.
    #[arg(long)]
    trusted_key: String,
    /// First record-log start hash, pinned independently of the mirror.
    #[arg(long)]
    expected_start: String,
    /// Lowest acceptable release number, obtained independently of the mirror.
    #[arg(long)]
    min_sequence: u64,
    /// Local limit for the stored bytes of a release, default 64 GiB.
    #[arg(long, default_value_t = 64 << 30)]
    max_bytes: u64,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    first_start: Hash32,
    frames: u64,
    log_cursor: Hash32,
    cursor: Hash32,
    daa: u64,
    history_from_daa: Option<u64>,
    tokens: Coverage,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    bytes: u64,
    blake3: Hash32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chunks: Vec<Hash32>,
}

impl Entry {
    /// Its path in a release.
    fn key(&self) -> String {
        if self.name == DB {
            DB.to_owned()
        } else {
            format!("records/{}", self.name)
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: String,
    network: String,
    schema: i64,
    templates: String,
    build: Option<String>,
    policy: Hash32,
    sequence: u64,
    issued: u64,
    expires: u64,
    checkpoint: Checkpoint,
    files: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    manifest: Manifest,
    signature: String,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn policy(cfg: &IndexerConfig) -> Result<Hash32> {
    let tokens = load_tokens(cfg)?;
    let registry = tokens.info().map(|i| &i.sha256);
    let settings = (registry, &cfg.rules, cfg.declaration_window_hours, cfg.daa_per_second);
    Ok(Hash32(*blake3::hash(&serde_json::to_vec(&settings)?).as_bytes()))
}

fn digest(m: &Manifest) -> Result<Hash32> {
    let mut hasher = blake3::Hasher::new_derive_key("KOB indexer history manifest v1");
    hasher.update(&serde_json::to_vec(m)?);
    Ok(Hash32(*hasher.finalize().as_bytes()))
}

fn message(m: &Manifest) -> Result<Message> {
    Ok(Message::from_digest(digest(m)?.0))
}

fn archive_key(key: &Path) -> Result<Keypair> {
    check_permissions(key)?;
    let mut file = File::open(key)?;
    ensure!(file.metadata()?.len() == 32, "expected a dedicated 32-byte archive key");
    let mut secret = [0u8; 32];
    let result = file.read_exact(&mut secret).map(|()| Keypair::from_seckey_slice(SECP256K1, &secret));
    wipe(&mut secret);
    Ok(result??)
}

fn sign(m: Manifest, key: &Path) -> Result<(Signed, XOnlyPublicKey)> {
    let digest = message(&m)?;
    let mut pair = archive_key(key)?;
    let signature = SECP256K1.sign_schnorr_no_aux_rand(&digest, &pair).to_string();
    let public = pair.x_only_public_key().0;
    pair.non_secure_erase();
    Ok((Signed { manifest: m, signature }, public))
}

fn check_time(m: &Manifest, time: u64) -> Result<()> {
    ensure!(
        m.issued <= time && time < m.expires && m.expires - m.issued <= MAX_LIFETIME,
        "archive expired or outside its validity window"
    );
    Ok(())
}

// Only the database and canonical record segment names can cross the boundary.
fn segment(name: &str) -> bool {
    let raw = name.strip_suffix(".zst").or_else(|| name.strip_suffix(".gz")).unwrap_or(name);
    let Some(n) = raw.strip_prefix("seg-").and_then(|s| s.strip_suffix(".kobrec")) else { return false };
    n.parse::<u64>().is_ok_and(|v| format!("{v:012}") == n)
}

fn validate_files(files: &[Entry], limit: u64) -> Result<()> {
    ensure!(files.len() >= 2 && files[0].name == DB && files[0].bytes > 0, "missing database or records");
    let mut total = 0u64;
    let mut seen = std::collections::HashSet::new();
    for (i, f) in files.iter().enumerate() {
        ensure!(i == 0 || segment(&f.name), "invalid archive filename");
        ensure!(seen.insert(f.name.split('.').next()), "duplicate archive entry");
        // A part is held in memory until its digest is checked.
        let parts = if f.bytes > chunks::SIZE { f.bytes.div_ceil(chunks::SIZE) } else { 0 };
        ensure!(f.chunks.len() as u64 == parts, "invalid chunk count");
        total = total.checked_add(f.bytes).context("archive size overflow")?;
        ensure!(total <= limit, "archive exceeds local byte limit");
    }
    Ok(())
}

fn stage(dest: &Path) -> Result<tempfile::TempDir> {
    ensure!(!dest.try_exists()?, "destination already exists: {}", dest.display());
    let parent = std::path::absolute(dest)?;
    Ok(tempfile::Builder::new().prefix(".kob-stage-").tempdir_in(parent.parent().context("destination needs a parent")?)?)
}

fn install(dir: &Path, dest: &Path) -> Result<()> {
    ensure!(!dest.try_exists()?, "destination already exists");
    fs::rename(dir, dest).with_context(|| format!("move {} to {}", dir.display(), dest.display()))
}

/// The directory downloads go to, `<destination>.partial`. Each release has its own in there, so an older one does not take
/// the place of a newer one that is not complete. It stays after a failure. The next run checks what is in it against the
/// signed digests, as if a peer had sent it, and asks for the rest only.
fn partial(dest: &Path) -> Result<PathBuf> {
    let full = std::path::absolute(dest)?;
    let mut name = full.file_name().context("destination needs a name")?.to_owned();
    name.push(".partial");
    ensure!(full.parent().is_some_and(Path::is_dir), "the parent of {} does not exist", full.display());
    Ok(full.with_file_name(name))
}

/// The name of the directory of `m` in there.
fn folder(m: &Manifest) -> Result<String> {
    Ok(format!("{}-{}", m.sequence, &digest(m)?.to_hex()[..16]))
}

fn private_dir(dir: &Path) -> Result<()> {
    let mut new = fs::DirBuilder::new();
    new.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut new, 0o700);
    Ok(new.create(dir)?)
}

fn keep_only(dir: &Path, keep: impl Fn(&str) -> bool) -> Result<()> {
    for file in fs::read_dir(dir)? {
        let file = file?;
        if !keep(&file.file_name().to_string_lossy()) {
            let path = file.path();
            if file.file_type()?.is_dir() {
                fs::remove_dir_all(path)?
            } else {
                fs::remove_file(path)?
            }
        }
    }
    Ok(())
}

/// Makes `root` the directory of this release, with what an earlier run left of its files. Another file would be read as part
/// of the log.
fn prepare(root: &Path, signed: &Signed) -> Result<()> {
    private_dir(&root.join("records"))?;
    let named = |name: &str| signed.manifest.files.iter().any(|f| f.name == name);
    keep_only(root, |name| named(name) || name == "records" || name == RECEIPT)?;
    keep_only(&root.join("records"), named)?;
    // Never half a receipt. Without one, and without a peer that offers the release, the next run would delete the files.
    let new = root.join("receipt.new");
    fs::write(&new, serde_json::to_vec_pretty(signed)?)?;
    fs::OpenOptions::new().write(true).open(&new)?.sync_all()?;
    Ok(fs::rename(new, root.join(RECEIPT))?)
}

// This inventory includes supported holdings which never had an order. A declaration
// can also belong to a different kind of covenant. Keep the two populations distinct.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Coverage {
    kcc20: u64,
    kcc20_with_declaration: u64,
    declarations: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<u64>,
    digest: Hash32,
}

// Only the staged copy receives these proofs. They are never chain events or token registrations. The declared decimals
// count in the listing of open orders as those of `kobd db fetch-declarations` do.
fn add_metadata(root: &Path, cfg: &IndexerConfig, dir: &Path) -> Result<()> {
    #[derive(Deserialize)]
    struct Inventory {
        network: String,
        proofs: Vec<Reference>,
    }
    #[derive(Deserialize)]
    struct Reference {
        covenant_id: Hash32,
        preparation_txid: Hash32,
        genesis_txid: Hash32,
        sha256: Hash32,
    }
    fn read(path: &Path, cap: u64) -> Result<Vec<u8>> {
        ensure!(path.symlink_metadata()?.is_file(), "expected regular metadata file");
        let mut bytes = Vec::new();
        File::open(path)?.take(cap + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= cap, "metadata file exceeds limit");
        Ok(bytes)
    }
    let inventory: Inventory = serde_json::from_slice(&read(&dir.join("inventory.json"), MAX_MANIFEST)?)?;
    ensure!(inventory.network == cfg.network && !inventory.proofs.is_empty(), "wrong network or empty metadata inventory");
    let processor = processor(cfg, load_tokens(cfg)?);
    let mut c = rusqlite::Connection::open(root.join(DB))?;
    packed::register(&c)?;
    let tx = c.transaction()?;
    let mut seen = std::collections::HashSet::new();
    let mut remaining = 64 << 20;
    for item in inventory.proofs {
        let id = item.covenant_id;
        ensure!(seen.insert(id), "duplicate metadata for {id}");
        let bytes = read(&dir.join("proofs").join(format!("{id}.json")), std::cmp::min(remaining, 1 << 20))?;
        remaining -= bytes.len() as u64;
        ensure!(Sha256::digest(&bytes)[..] == item.sha256.0, "metadata checksum mismatch for {id}");
        let proof: kob_protocol::kcc23::LaunchProof = serde_json::from_slice(&bytes)?;
        let v = proof.verify().map_err(anyhow::Error::msg)?;
        ensure!(
            v.covenant_id == id.0 && v.preparation_txid == item.preparation_txid.0 && v.genesis_txid == item.genesis_txid.0,
            "metadata identity mismatch for {id}"
        );
        let json = serde_json::to_string(&proof)?;
        if let Some(old) = kcc23::metadata_proof(&tx, &id)? {
            ensure!(old == json, "conflicting declaration for {id}");
        } else {
            db::meta_set(&tx, &kcc23::metadata_key(&id), &json)?;
            processor.relist_declared(&tx, &id)?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn coverage(c: &rusqlite::Connection) -> Result<Coverage> {
    let mut hash = blake3::Hasher::new_derive_key("KOB observed token history v1");
    let mut counts = Coverage { kcc20: 0, kcc20_with_declaration: 0, declarations: 0, metadata: None, digest: Hash32::default() };
    let mut q = c.prepare(
        "SELECT DISTINCT i.h, d.covenant_id IS NOT NULL FROM token_holdings h
        JOIN ids i ON i.id=h.token_id LEFT JOIN kcc23_declarations d ON d.covenant_id=i.h
        WHERE h.family=1 ORDER BY i.h",
    )?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        counts.kcc20 += 1;
        counts.kcc20_with_declaration += u64::from(row.get::<_, bool>(1)?);
        hash.update(b"T").update(&row.get::<_, [u8; 32]>(0)?);
    }
    let mut q = c.prepare("SELECT covenant_id,preparation_txid,genesis_txid FROM kcc23_declarations ORDER BY covenant_id")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let id = Hash32(row.get(0)?);
        let json = crate::indexer::kcc23::proof_json(c, &id)?.context("missing launch proof")?;
        let proof: kob_protocol::kcc23::LaunchProof = serde_json::from_str(&json)?;
        let v = proof.verify().map_err(anyhow::Error::msg)?;
        ensure!(
            v.covenant_id == id.0
                && v.preparation_txid == row.get::<_, [u8; 32]>(1)?
                && v.genesis_txid == row.get::<_, [u8; 32]>(2)?,
            "launch proof mismatch"
        );
        hash.update(b"D").update(id.as_bytes()).update(&v.preparation_txid).update(&v.genesis_txid);
        counts.declarations += 1;
    }
    // Verify the supplemental records on both publication and restore, independently of the
    // database checksum. The separate count keeps the observed history comparable.
    let mut q = c.prepare("SELECT k,v FROM meta WHERE k GLOB 'kcc23:*' ORDER BY k")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let proof: kob_protocol::kcc23::LaunchProof = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let v = proof.verify().map_err(anyhow::Error::msg)?;
        ensure!(kcc23::metadata_key(&Hash32(v.covenant_id)) == row.get::<_, String>(0)?, "metadata key mismatch");
        hash.update(b"M").update(&v.covenant_id).update(&v.preparation_txid).update(&v.genesis_txid);
        *counts.metadata.get_or_insert(0) += 1;
    }
    counts.digest = Hash32(*hash.finalize().as_bytes());
    Ok(counts)
}

// A database advanced between log checkpoints can have a newer cursor than its last frame.
// Check against the recorded log position, not the follower's current DAA.
fn inspect(root: &Path, network: &str) -> Result<Checkpoint> {
    let c = db::open_reader(&root.join(DB), network)?;
    let check: String = c.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    ensure!(check == "ok", "database integrity check failed");
    ensure!(c.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))? != 2, "lean store");
    // Pruning may be off now. The rows it deleted are missing all the same.
    ensure!(db::meta_get(&c, archive::MARK_KEY)?.is_none(), "pruned store: rebuild it from its record log first");
    for name in ["logo_reports", "logo_blocklist", "logo_votes", "logo_vote_totals"] {
        if c.table_exists(None, name)? {
            let any: bool = c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {name})"), [], |r| r.get(0))?;
            ensure!(!any, "use a clean archive without moderation records");
        }
    }
    let field = |name| -> Result<String> { db::meta_get(&c, name)?.with_context(|| format!("missing {name}")) };
    let mut first = None;
    let mut end = None;
    let stream = recordlog::for_each_from::<anyhow::Error>(&root.join("records"), 0, None, |n, b| {
        first.get_or_insert(b.start);
        // An explicit initial hash may set the history marker. A later rebase or
        // import cannot be represented as continuous chain-derived history.
        for op in b.ops {
            ensure!(n == 0 && matches!(op, LogOp::HistoryFrom { .. }), "gap or operator import in frame {n}");
        }
        end = Some(b.cursor);
        Ok(())
    })?;
    ensure!(!stream.torn && stream.skipped.is_empty() && stream.dropped.dropped() == 0, "torn or unsupported record log");
    let last = end.context("empty record log")?;
    ensure!(
        stream.frames == ingest::records_next_n(&c)?
            && last.hash == Hash32::parse(&field("log_cursor_hash")?)?
            && last.daa == field("log_cursor_daa")?.parse::<u64>()?,
        "record log does not match database"
    );
    Ok(Checkpoint {
        first_start: first.unwrap(),
        frames: stream.frames,
        log_cursor: last.hash,
        cursor: Hash32::parse(&field("cursor_hash")?)?,
        daa: field("cursor_daa")?.parse()?,
        history_from_daa: ingest::history_from_daa(&c)?,
        tokens: coverage(&c)?,
    })
}

fn entry(path: &Path, name: String) -> Result<Entry> {
    let mut h = blake3::Hasher::new();
    let bytes = io::copy(&mut File::open(path)?, &mut h)?;
    Ok(Entry { name, bytes, chunks: Vec::new(), blake3: Hash32(*h.finalize().as_bytes()) })
}

pub(super) fn publish(cfg: &IndexerConfig, args: &Publish, checked: Option<Hash32>) -> Result<()> {
    ensure!(
        cfg.records.enabled && !cfg.lean && !cfg.archive_pruning && cfg.db_path().is_file(),
        "need a stopped full index with records"
    );
    ensure!((1..=MAX_LIFETIME).contains(&args.lifetime) && args.sequence > 0, "invalid lifetime or sequence");
    // A key that cannot sign is refused now, not after the copy and the rebuild.
    archive_key(&args.signing_key)?.non_secure_erase();
    let stage = stage(&args.out)?;
    let root = stage.path();
    let records = root.join("records");
    fs::create_dir(&records)?;
    let mut paths = vec![root.join(DB)];
    {
        let _lock = WriterLock::acquire(cfg)?;
        let src = db::open_reader(&cfg.db_path(), &cfg.network)?;
        src.execute("VACUUM INTO ?1", [root.join(DB).to_str().context("non-UTF8 path")?])?;
        for p in recordlog::segment_paths(&cfg.records_dir())? {
            ensure!(p.symlink_metadata()?.is_file(), "expected regular segment");
            let dest = records.join(p.file_name().context("invalid segment")?);
            fs::copy(p, &dest)?;
            paths.push(dest);
        }
    }
    if let Some(dir) = &args.metadata_dir {
        add_metadata(root, cfg, dir)?;
    }
    let checkpoint = inspect(root, &cfg.network)?;
    ensure!(checked.is_none_or(|hash| hash == checkpoint.cursor), "cursor changed after settlement check");
    if args.verify_replay {
        verify::replay(cfg, root)?;
    }
    let files = paths.iter().map(|p| chunks::publish(p)).collect::<Result<Vec<_>>>()?;
    validate_files(&files, u64::MAX)?;
    let issued = now()?;
    let m = Manifest {
        format: FORMAT.into(),
        network: cfg.network.clone(),
        schema: db::SCHEMA_VERSION,
        templates: version::template_generation().into(),
        build: version::commit().map(String::from),
        policy: policy(cfg)?,
        sequence: args.sequence,
        issued,
        expires: issued + args.lifetime,
        checkpoint,
        files,
    };
    let (signed, public) = sign(m, &args.signing_key)?;
    let data = serde_json::to_vec_pretty(&signed)?;
    ensure!(data.len() as u64 <= MAX_MANIFEST, "manifest too large");
    fs::write(root.join(MANIFEST), data)?;
    install(root, &args.out)?;
    println!("Trusted key {public}\nFirst start {}\nSequence {}", signed.manifest.checkpoint.first_start, args.sequence);
    Ok(())
}

/// The acceptable releases of all peers and of earlier runs, the newest first. A mirror can be behind, or hold files that do
/// not match, and one of an older release can then still be whole.
fn choose(cfg: &IndexerConfig, args: &BootstrapOpts) -> Result<Vec<Signed>> {
    let key = args.trusted_key.parse::<XOnlyPublicKey>()?;
    let start = Hash32::parse(&args.expected_start)?;
    let local = policy(cfg)?;
    let mut found: Vec<Signed> = Vec::new();
    let mut refused = Vec::new();
    let mut offers: Vec<(String, &str)> = args.peer.iter().map(|p| (p.clone(), MANIFEST)).collect();
    let partial = partial(&cfg.data_dir)?;
    if partial.is_dir() {
        for dir in fs::read_dir(partial)? {
            let dir = dir?.path();
            if let Some(dir) = dir.to_str().filter(|_| dir.join(RECEIPT).is_file()) {
                offers.push((dir.to_owned(), RECEIPT));
            }
        }
    }
    for ((peer, name), answer) in offers.iter().zip(transfer::from_each(&offers, MAX_MANIFEST)) {
        if let (Err(e), true) = (&answer, *name == RECEIPT) {
            // To go on without it would remove what is here of its release.
            return Err(anyhow::Error::msg(format!("cannot read {RECEIPT} in {peer}: {e:#}")));
        }
        let result = (|| -> Result<Signed> {
            let Signed { manifest: m, signature } = serde_json::from_slice(&answer?)?;
            SECP256K1.verify_schnorr(&signature.parse::<Signature>()?, &message(&m)?, &key).context("untrusted signature")?;
            ensure!(
                m.format == FORMAT
                    && m.network == cfg.network
                    && m.schema == db::SCHEMA_VERSION
                    && m.templates == version::template_generation()
                    && m.policy == local,
                "network, schema, templates or policy mismatch"
            );
            ensure!(
                m.checkpoint.first_start == start && m.sequence >= args.min_sequence && m.sequence > 0,
                "unexpected history start or stale sequence"
            );
            check_time(&m, now()?)?;
            validate_files(&m.files, args.max_bytes)?;
            Ok(Signed { manifest: m, signature })
        })();
        match result {
            // The error can quote what the peer sent.
            Err(e) => refused.push(format!("{peer}: {e:#}").chars().filter(|c| !c.is_control()).take(400).collect::<String>()),
            Ok(m) => {
                if found.iter().all(|old| old.manifest != m.manifest) {
                    found.push(m);
                }
            }
        }
    }
    ensure!(!found.is_empty(), "no acceptable signed history manifest ({})", refused.join("; "));
    for why in refused {
        tracing::warn!("no release from {why}");
    }
    // Two releases under one number are the publisher's mistake. The later one goes first.
    found.sort_by_key(|s| std::cmp::Reverse((s.manifest.sequence, s.manifest.issued)));
    Ok(found)
}

/// What is missing of `m` at `root`. What an earlier run left is checked as if a peer had sent it.
fn missing(root: &Path, m: &Manifest) -> Result<transfer::Release> {
    let mut parts = Vec::new();
    for f in &m.files {
        parts.extend(chunks::missing(root, f)?);
    }
    Ok(transfer::Release { root: root.to_owned(), expires: m.expires, parts })
}

/// Syncs the files of `m` at `root` and checks them as a whole.
fn check_files(root: &Path, m: &Manifest) -> Result<()> {
    for f in &m.files {
        let path = root.join(f.key());
        // Windows syncs a file that is open for writing only.
        fs::OpenOptions::new().write(true).open(&path)?.sync_all()?;
        let here = entry(&path, f.name.clone())?;
        ensure!(here.bytes == f.bytes && here.blake3 == f.blake3, "reassembled file digest mismatch: {}", f.name);
    }
    Ok(())
}

async fn check_cursor(node: &impl ChainSource, network: &str, cursor: Hash32, cursor_daa: u64) -> Result<u64> {
    let info = node.server_info().await.context(Why::Node)?;
    if !info.is_synced || info.network_id != network {
        return Err(anyhow::Error::msg("node unsynced or on another network").context(Why::Node));
    }
    let floor = node.dag_info().await.context(Why::Node)?.pruning_point_hash;
    let daa = node.block_daa_score(floor).await.context(Why::Node)?.context("missing pruning point")?;
    ensure!(cursor_daa > daa, "no overlap with retained history, obtain a newer archive");
    ensure!(node.block_daa_score(cursor).await.context(Why::Node)? == Some(cursor_daa), "node cannot confirm cursor");
    let chain = node.chain_hashes(cursor).await.context(Why::Node)?;
    ensure!(chain.removed_chain_block_hashes.is_empty(), "cursor left the selected chain");
    Ok(info.virtual_daa_score)
}

pub(super) async fn bootstrap(cfg: &IndexerConfig, args: &BootstrapOpts, node: &impl ChainSource) -> Result<()> {
    ensure!(
        cfg.records.enabled && cfg.records.dir.is_none() && !cfg.lean && !cfg.archive_pruning,
        "need full storage with default records directory"
    );
    ensure!(!args.peer.is_empty() && args.peer.len() <= 16, "provide one to sixteen peers");
    ensure!(!cfg.data_dir.try_exists()?, "destination already exists: {}", cfg.data_dir.display());
    let offers = choose(cfg, args)?;
    let folders = offers.iter().map(|s| folder(&s.manifest)).collect::<Result<Vec<_>>>()?;
    let dir = partial(&cfg.data_dir)?;
    private_dir(&dir)?;
    let lock = WriterLock::acquire(&IndexerConfig { data_dir: dir.clone(), ..cfg.clone() })?;
    // The lock is in `dir` and in its `records`.
    keep_only(&dir, |name| name.starts_with("kob-writer.") || name == "records" || folders.iter().any(|f| f == name))?;
    println!("Downloading to {}. After a failure the next run goes on from there.", dir.display());
    let mut releases = Vec::new();
    // Releases that are not used. They are removed when the space is needed.
    let mut spare = Vec::new();
    let mut failed = None;
    for (signed, folder) in offers.into_iter().zip(folders) {
        let root = dir.join(folder);
        match check_release(node, &signed.manifest).await {
            Ok(()) => releases.push((signed, root)),
            Err(e) => {
                refuse(&signed.manifest, e, &mut failed)?;
                spare.push(root);
            }
        }
    }
    while !releases.is_empty() {
        let mut wanted = Vec::new();
        for (signed, root) in &releases {
            prepare(root, signed)?;
            wanted.push(missing(root, &signed.manifest)?);
        }
        let n = match transfer::fetch(&wanted, &args.peer, spare.clone(), chunks::store) {
            Ok(n) => n,
            Err(e) => {
                return Err(match failed {
                    Some(first) => anyhow::Error::msg(format!("{first:#}. Of the other releases: {e:#}")),
                    None => e,
                })
            }
        };
        let (signed, root) = releases.remove(n);
        let m = &signed.manifest;
        // The pruning point can move during a multi-gigabyte transfer. A release that expired since it arrived is as good as
        // one installed before, as long as the node still has its cursor.
        let checked = match check_files(&root, m).and_then(|()| inspect(&root, &cfg.network)) {
            Ok(here) if here == m.checkpoint => check_release(node, m).await,
            Ok(_) => Err(anyhow::Error::msg("checkpoint mismatch")),
            Err(e) => Err(e),
        };
        if let Err(e) = checked {
            refuse(m, e, &mut failed)?;
            spare.push(root);
            continue;
        }
        install(&root, &cfg.data_dir)?;
        drop(lock);
        if let Err(e) = fs::remove_dir_all(&dir) {
            tracing::warn!("{} can be deleted: {e}", dir.display());
        }
        println!(
            "Installed signed history {} at {} (DAA {}). Start kobd --indexer with the same configuration.",
            m.sequence, m.checkpoint.cursor, m.checkpoint.daa
        );
        return Ok(());
    }
    Err(failed.context("no release")?)
}

async fn check_release(node: &impl ChainSource, m: &Manifest) -> Result<()> {
    check_cursor(node, &m.network, m.checkpoint.cursor, m.checkpoint.daa).await.map(|_| ())
}

/// Notes why `m` is not used. `failed` keeps the first reason, which is about the newest release. An error of the node or of
/// this machine says nothing about it and is returned: what is here stays for the next run.
fn refuse(m: &Manifest, e: anyhow::Error, failed: &mut Option<anyhow::Error>) -> Result<()> {
    if why(&e) == Some(&Why::Node) || e.chain().any(|c| c.is::<io::Error>() || c.is::<rusqlite::Error>()) {
        return Err(e);
    }
    tracing::warn!("release {}: {e:#}", m.sequence);
    failed.get_or_insert(e);
    Ok(())
}

#[cfg(test)]
mod tests;
