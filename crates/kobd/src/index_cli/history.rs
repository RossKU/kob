//! Explicit archive handoff only. Neither the follower nor the executor fetches an archive.
//! The operator trusts a publisher for the historical prefix. Mirrors only supply bytes.

mod chunks;
pub(super) mod verify;

use crate::config::IndexerConfig;
use crate::hex::Hash32;
use crate::indexer::{
    db, ingest, kcc23, load_tokens,
    lock::WriterLock,
    recordlog::{self, LogOp},
};
use crate::matcher::wallet::{check_permissions, wipe};
use crate::rpc::{tls, ChainSource};
use crate::version;
use anyhow::{ensure, Context, Result};
use clap::Args;
use secp256k1::{schnorr::Signature, Keypair, Message, XOnlyPublicKey, SECP256K1};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FORMAT: &str = "kob-index-history/1";
const MANIFEST: &str = "manifest.json";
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
    /// Local limit for the total stored bytes, default 64 GiB.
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

fn message(m: &Manifest) -> Result<Message> {
    let mut hasher = blake3::Hasher::new_derive_key("KOB indexer history manifest v1");
    hasher.update(&serde_json::to_vec(m)?);
    Ok(Message::from_digest(*hasher.finalize().as_bytes()))
}

fn sign(m: Manifest, key: &Path) -> Result<(Signed, XOnlyPublicKey)> {
    check_permissions(key)?;
    let mut file = File::open(key)?;
    ensure!(file.metadata()?.len() == 32, "expected a dedicated 32-byte archive key");
    let mut secret = [0u8; 32];
    let result = file.read_exact(&mut secret).map(|()| Keypair::from_seckey_slice(SECP256K1, &secret));
    wipe(&mut secret);
    let pair = result??;
    let signature = SECP256K1.sign_schnorr_no_aux_rand(&message(&m)?, &pair).to_string();
    Ok((Signed { manifest: m, signature }, pair.x_only_public_key().0))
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
        if !f.chunks.is_empty() {
            ensure!(f.bytes > chunks::SIZE && f.chunks.len() as u64 == f.bytes.div_ceil(chunks::SIZE), "invalid chunk count");
        }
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

fn install(dir: tempfile::TempDir, dest: &Path) -> Result<()> {
    ensure!(!dest.try_exists()?, "destination already exists");
    fs::rename(dir.path(), dest)?;
    Ok(())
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

// Only the staged copy receives these proofs. They are never chain events or token registrations.
fn add_metadata(root: &Path, network: &str, dir: &Path) -> Result<()> {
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
    ensure!(inventory.network == network && !inventory.proofs.is_empty(), "wrong network or empty metadata inventory");
    let mut c = rusqlite::Connection::open(root.join(DB))?;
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
        for rec in b.blocks.iter().flat_map(|block| &block.txs) {
            crate::indexer::historical_bid::check(&c, rec)?;
        }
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
        add_metadata(root, &cfg.network, dir)?;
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
    install(stage, &args.out)?;
    println!("Trusted key {public}\nFirst start {}\nSequence {}", signed.manifest.checkpoint.first_start, args.sequence);
    Ok(())
}

// Static peers serve ordinary files with Content-Length. No directory discovery,
// redirects, credentials, content decoding or peer-provided URLs.
fn source(peer: &str, name: &str, cap: u64) -> Result<Box<dyn Read>> {
    if !peer.contains("://") {
        let path = Path::new(peer).join(name);
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file() && meta.len() <= cap, "invalid local archive file");
        return Ok(Box::new(File::open(path)?));
    }
    ensure!(!peer.contains(['@', '#', '?', '\\']) && peer.bytes().all(|c| c.is_ascii_graphic()), "invalid peer URL");
    let url = format!("{}/{name}", peer.trim_end_matches('/'));
    let t = tls::target(&url).map_err(anyhow::Error::msg)?;
    ensure!(url.starts_with("https://") || (url.starts_with("http://") && t.host == "127.0.0.1"), "use HTTPS or loopback HTTP");
    let mut s = tls::connect(&t, Duration::from_secs(30)).map_err(anyhow::Error::msg)?;
    let host = if t.host.contains(':') { format!("[{}]", t.host) } else { t.host };
    write!(s, "GET {} HTTP/1.1\r\nHost: {host}:{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n", t.path, t.port)?;
    let mut reader = BufReader::new(s);
    let mut headers = reader.by_ref().take(16384);
    let mut line = String::new();
    headers.read_line(&mut line)?;
    ensure!(line.split_whitespace().nth(1) == Some("200"), "peer did not return HTTP 200");
    let mut size = None;
    loop {
        line.clear();
        ensure!(headers.read_line(&mut line)? > 0, "missing or oversized peer headers");
        if line == "\r\n" {
            break;
        }
        let (field, value) = line.split_once(':').context("invalid response header")?;
        ensure!(!field.eq_ignore_ascii_case("transfer-encoding"), "expected static file");
        if field.eq_ignore_ascii_case("content-length") {
            ensure!(size.is_none(), "ambiguous peer length");
            size = Some(value.trim().parse::<u64>()?);
        }
    }
    let bytes = size.context("peer must send Content-Length")?;
    ensure!(bytes <= cap, "peer file too large");
    Ok(Box::new(reader.take(bytes)))
}

fn choose(cfg: &IndexerConfig, args: &BootstrapOpts) -> Result<Signed> {
    let key = args.trusted_key.parse::<XOnlyPublicKey>()?;
    let start = Hash32::parse(&args.expected_start)?;
    let local = policy(cfg)?;
    let mut best: Option<Signed> = None;
    for peer in &args.peer {
        let result = (|| -> Result<Signed> {
            let mut bytes = Vec::new();
            source(peer, MANIFEST, MAX_MANIFEST)?.take(MAX_MANIFEST + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 <= MAX_MANIFEST, "manifest too large");
            let Signed { manifest: m, signature } = serde_json::from_slice(&bytes)?;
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
            Err(e) => tracing::warn!("skipping archive manifest: {e}"),
            Ok(m) => match &best {
                Some(old) if m.manifest.sequence == old.manifest.sequence => {
                    ensure!(m.manifest == old.manifest, "conflicting signed archives at the same sequence")
                }
                Some(old) if m.manifest.sequence < old.manifest.sequence => (),
                _ => best = Some(m),
            },
        }
    }
    best.context("no acceptable signed history manifest")
}

fn fetch_files(root: &Path, m: &Manifest, peers: &[String]) -> Result<()> {
    fs::create_dir(root.join("records"))?;
    for f in &m.files {
        let name = if f.name == DB { DB.to_owned() } else { format!("records/{}", f.name) };
        let path = root.join(&name);
        if !f.chunks.is_empty() {
            chunks::fetch(&path, &name, f, peers)?;
            continue;
        }
        let mut error = None;
        for peer in peers {
            let transfer = (|| -> Result<()> {
                let mut input = source(peer, &name, f.bytes)?;
                let mut out = File::create(&path)?;
                let bytes = io::copy(&mut input.by_ref().take(f.bytes), &mut out)?;
                ensure!(bytes == f.bytes && entry(&path, f.name.clone())? == *f, "length or digest mismatch");
                out.sync_all()?;
                Ok(())
            })();
            error = transfer.err();
            if error.is_none() {
                break;
            }
        }
        if let Some(e) = error {
            return Err(e.context(format!("no valid copy of {name}")));
        }
    }
    Ok(())
}

async fn check_cursor(node: &impl ChainSource, network: &str, cursor: Hash32, cursor_daa: u64) -> Result<u64> {
    let info = node.server_info().await?;
    ensure!(info.is_synced && info.network_id == network, "node unsynced or on another network");
    let floor = node.dag_info().await?.pruning_point_hash;
    let daa = node.block_daa_score(floor).await?.context("missing pruning point")?;
    ensure!(cursor_daa > daa, "no overlap with retained history, obtain a newer archive");
    ensure!(node.block_daa_score(cursor).await? == Some(cursor_daa), "node cannot confirm cursor");
    ensure!(node.chain_hashes(cursor).await?.removed_chain_block_hashes.is_empty(), "cursor left the selected chain");
    Ok(info.virtual_daa_score)
}

pub(super) async fn bootstrap(cfg: &IndexerConfig, args: &BootstrapOpts, node: &impl ChainSource) -> Result<()> {
    ensure!(
        cfg.records.enabled && cfg.records.dir.is_none() && !cfg.lean && !cfg.archive_pruning,
        "need full storage with default records directory"
    );
    ensure!(!args.peer.is_empty() && args.peer.len() <= 16, "provide one to sixteen peers");
    let dir = stage(&cfg.data_dir)?;
    let signed = choose(cfg, args)?;
    let m = &signed.manifest;
    check_cursor(node, &m.network, m.checkpoint.cursor, m.checkpoint.daa).await?;
    fetch_files(dir.path(), m, &args.peer)?;
    ensure!(inspect(dir.path(), &cfg.network)? == m.checkpoint, "checkpoint mismatch");
    // The pruning point can move during a multi-gigabyte transfer.
    check_cursor(node, &m.network, m.checkpoint.cursor, m.checkpoint.daa).await?;
    check_time(m, now()?)?;
    fs::write(dir.path().join("bootstrap.json"), serde_json::to_vec_pretty(&signed)?)?;
    install(dir, &cfg.data_dir)?;
    println!(
        "Installed signed history {} at {} (DAA {}). Start kobd --indexer with the same configuration.",
        m.sequence, m.checkpoint.cursor, m.checkpoint.daa
    );
    Ok(())
}

#[cfg(test)]
mod tests;
