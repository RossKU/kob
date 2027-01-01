use super::*;
use crate::indexer::{follower::StepOutcome, kcc23::proof_json, Indexer};
use crate::testkit::*;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

async fn sync(index: &Indexer, node: &Arc<MockNode>) {
    let follower = index.follower(node.clone());
    for _ in 0..20 {
        if matches!(follower.step().await, StepOutcome::Idle) {
            return;
        }
    }
    panic!("failed to reach tip")
}

struct Fixture {
    dir: tempfile::TempDir,
    node: Arc<MockNode>,
    config: IndexerConfig,
    publish: Publish,
    join: BootstrapOpts,
    genesis: crate::rpc::types::Tx,
    cov: Hash32,
}

/// Completes one release at `root`.
fn fetch_files(root: &Path, m: &Manifest, peers: &[String]) -> Result<()> {
    transfer::fetch(&[missing(root, m)?], peers, Vec::new(), chunks::store)?;
    check_files(root, m)
}

/// The newest acceptable release.
fn newest(cfg: &IndexerConfig, args: &BootstrapOpts) -> Result<Manifest> {
    Ok(choose(cfg, args)?.remove(0).manifest)
}

async fn fixture() -> Fixture {
    fixture_with(|_| ()).await
}

/// A source index whose chain also holds what `extra` adds, and its release 7.
async fn fixture_with(extra: impl FnOnce(&MockNode)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let node = MockNode::new("testnet-10");
    let mut config =
        IndexerConfig { network: "testnet-10".into(), data_dir: dir.path().join("source"), checkpoint_secs: 0, ..Default::default() };
    config.rules.max_expiry_span_daa = 1 << 40;
    config.rules.require_allowlist = false;
    let prep = kcc23_prep(1, kob_protocol::kcc23::encode(KCC23_EXAMPLE).unwrap());
    let (gen, cov) = kcc23_genesis(&prep, 0, 1);
    let genesis = kcc23_wire(&gen, true);
    node.push_block(vec![kcc23_wire(&prep, true)]);
    // An already declared KCC-20 token without a KOB order must also survive.
    use kob_protocol::issue::{build_creation, FundingUtxo, Holder, IssueSpec};
    let funding = FundingUtxo {
        outpoint: kaspa_consensus_core::tx::TransactionOutpoint::new(kaspa_consensus_core::Hash::from_bytes([0x5a; 32]), 0),
        amount: 1000 * KAS,
        owner_pubkey: pk(TAKER),
    };
    let issue = IssueSpec::new("Archive Token", "ARCH", 8, 1000, vec![Holder::new(pk(MAKER_A), 0, 1000)], vec![funding]);
    let launch = build_creation(&issue).unwrap();
    node.push_block(vec![kcc23_wire(&launch.prep.tx, true), kcc23_wire(&launch.genesis.tx, true)]);
    extra(&node);
    node.push_empty(3);
    let live = Indexer::open(config.clone()).unwrap();
    sync(&live, &node).await;
    let publish_args = Publish {
        verify_replay: true,
        out: dir.path().join("public"),
        metadata_dir: None,
        signing_key: dir.path().join("key"),
        sequence: 7,
        lifetime: 600,
    };
    // Synthetic archive test key. Never funded.
    let fake = [9u8; 32];
    let mut file = fs::OpenOptions::new();
    file.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.mode(0o600);
    }
    file.open(&publish_args.signing_key).unwrap().write_all(&fake).unwrap();
    assert!(publish(&config, &publish_args, None).is_err());
    drop(live);
    publish(&config, &publish_args, None).unwrap();
    let key = Keypair::from_seckey_slice(SECP256K1, &fake).unwrap().x_only_public_key().0;
    let join = BootstrapOpts {
        peer: vec![publish_args.out.to_str().unwrap().to_owned()],
        trusted_key: key.to_string(),
        expected_start: node.anchor().to_hex(),
        min_sequence: 7,
        max_bytes: 64 << 20,
    };
    config.data_dir = dir.path().join("joined");
    Fixture { dir, node, config, publish: publish_args, join, genesis, cov }
}

#[tokio::test]
async fn signed_archive_continues_across_pruning_and_never_overwrites() {
    let f = fixture().await;
    let receipt = newest(&f.config, &f.join).unwrap();
    let tokens = receipt.checkpoint.tokens;
    assert_eq!((tokens.kcc20, tokens.kcc20_with_declaration, tokens.declarations), (1, 1, 1));
    f.node.set_retention_floor(3);
    f.node.push_block(vec![f.genesis]);
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    assert!(bootstrap(&f.config, &f.join, f.node.as_ref()).await.is_err());
    let restored = Indexer::open(f.config).unwrap();
    sync(&restored, &f.node).await;
    let ing = restored.ingest.lock().unwrap();
    assert_eq!(coverage(ing.conn()).unwrap().declarations, 2);
    let json = proof_json(ing.conn(), &f.cov).unwrap().unwrap();
    let proof: kob_protocol::kcc23::LaunchProof = serde_json::from_str(&json).unwrap();
    assert_eq!(proof.verify().unwrap().covenant_id, f.cov.0);
}

fn inventory(dir: &Path) -> (Hash32, serde_json::Value) {
    let prep = kcc23_prep(1, kob_protocol::kcc23::encode(KCC23_EXAMPLE).unwrap());
    let (gen, id) = kcc23_genesis(&prep, 0, 1);
    let proof = kob_protocol::kcc23::LaunchProof::of(&prep, &gen, kaspa_consensus_core::Hash::from_bytes(id.0));
    let bytes = serde_json::to_vec(&proof).unwrap();
    fs::create_dir(dir.join("proofs")).unwrap();
    fs::write(dir.join(format!("proofs/{id}.json")), &bytes).unwrap();
    let row = serde_json::json!({
        "covenant_id": id, "preparation_txid": kcc23_txid(&prep), "genesis_txid": kcc23_txid(&gen),
        "sha256": Hash32(Sha256::digest(&bytes).into())
    });
    (id, row)
}

#[tokio::test]
async fn metadata_survives_restore_without_registering_or_listing_a_token() {
    use crate::indexer::reads;
    let mut f = fixture().await;
    let src = IndexerConfig { data_dir: f.dir.path().join("source"), ..f.config.clone() };
    let (id, row) = inventory(f.dir.path());
    let inventory = serde_json::json!({"network":src.network,"proofs":[row]});
    fs::write(f.dir.path().join("inventory.json"), inventory.to_string()).unwrap();
    f.publish.metadata_dir = Some(f.dir.path().into());
    f.publish.out = f.dir.path().join("supplemented");
    publish(&src, &f.publish, None).unwrap();
    assert!(kcc23::metadata_proof(&db::open_reader(&src.db_path(), &src.network).unwrap(), &id).unwrap().is_none());
    f.join.peer = vec![f.publish.out.display().to_string()];
    let counts = newest(&f.config, &f.join).unwrap().checkpoint.tokens;
    assert_eq!((counts.metadata, counts.kcc20, counts.declarations), (Some(1), 1, 1));
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    let restored = Indexer::open(f.config).unwrap();
    {
        let ing = restored.ingest.lock().unwrap();
        let c = ing.conn();
        assert!(kcc23::metadata_proof(c, &id).unwrap().is_some());
        assert_eq!(reads::token_decimals(c, &restored.tokens, &id).unwrap(), Some(8));
        // The listing rule names the same decimals as the views.
        assert_eq!(reads::open_standard_scale(c, &id, None).unwrap(), Some(100_000_000));
        assert!(reads::token_view(c, &restored.tokens, &id).unwrap().is_none());
        assert!(!reads::token_known(c, &id).unwrap());
        assert!(!kcc23::declared(c, &id).unwrap());
    }
    // The follower can still capture the same launch normally.
    f.node.push_block(vec![f.genesis]);
    sync(&restored, &f.node).await;
    let ing = restored.ingest.lock().unwrap();
    let c = ing.conn();
    assert!(kcc23::declared(c, &id).unwrap());
    assert_eq!(reads::open_standard_scale(c, &id, None).unwrap(), Some(100_000_000));
    db::meta_set(c, &kcc23::metadata_key(&id), "{}").unwrap();
    assert_eq!(kcc23::metadata_proof(c, &id).unwrap(), proof_json(c, &id).unwrap());
    assert!(coverage(c).is_err());
}

#[tokio::test]
async fn invalid_metadata_never_publishes() {
    let mut f = fixture().await;
    f.config.data_dir = f.dir.path().join("source");
    f.publish.metadata_dir = Some(f.dir.path().into());
    f.publish.out = f.dir.path().join("invalid");
    let (id, row) = inventory(f.dir.path());
    let reject = |network: &str, rows: Vec<serde_json::Value>, why: &str| {
        let doc = serde_json::json!({"network":network,"proofs":rows});
        fs::write(f.dir.path().join("inventory.json"), doc.to_string()).unwrap();
        assert!(publish(&f.config, &f.publish, None).unwrap_err().to_string().contains(why));
        assert!(!f.publish.out.exists());
    };
    reject("mainnet", vec![row.clone()], "network");
    reject("testnet-10", vec![row.clone(), row.clone()], "duplicate");
    for field in ["sha256", "genesis_txid", "preparation_txid"] {
        let mut bad = row.clone();
        bad[field] = serde_json::json!(Hash32::ZERO);
        reject("testnet-10", vec![bad], "mismatch");
    }
    // A matching file checksum cannot substitute for the binding to the preparation.
    let path = f.dir.path().join(format!("proofs/{id}.json"));
    let mut proof: kob_protocol::kcc23::LaunchProof = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    proof.preparation.payload.push(b' ');
    let bytes = serde_json::to_vec(&proof).unwrap();
    fs::write(path, &bytes).unwrap();
    let mut edited = row;
    edited["sha256"] = serde_json::json!(Hash32(Sha256::digest(&bytes).into()));
    reject("testnet-10", vec![edited], "no genesis input");
}

#[tokio::test]
async fn rejects_corruption_then_fetches_a_matching_copy() {
    let mut f = fixture().await;
    let other = f.dir.path().join("mirror");
    fs::create_dir(&other).unwrap();
    fs::copy(f.publish.out.join(DB), other.join(DB)).unwrap();
    fs::write(f.publish.out.join(DB), b"incomplete").unwrap();
    assert!(bootstrap(&f.config, &f.join, f.node.as_ref()).await.is_err());
    assert!(!f.config.data_dir.exists());
    f.join.peer.push(other.to_string_lossy().into_owned());
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
}

#[tokio::test]
async fn rejects_wrong_pins_stale_release_and_pruned_cursor() {
    let mut f = fixture().await;
    let cfg = &f.config;
    let args = &mut f.join;
    let key = std::mem::replace(
        &mut args.trusted_key,
        Keypair::from_seckey_slice(SECP256K1, &[4; 32]).unwrap().x_only_public_key().0.to_string(),
    );
    assert!(choose(cfg, args).is_err());
    args.trusted_key = key;
    let hash = std::mem::replace(&mut args.expected_start, f.node.tip().to_hex());
    assert!(choose(cfg, args).is_err());
    args.expected_start = hash;
    args.min_sequence += 1;
    assert!(choose(cfg, args).is_err());
    args.min_sequence -= 1;
    let mut wrong = cfg.clone();
    wrong.network = "mainnet".into();
    assert!(choose(&wrong, args).is_err());
    wrong = cfg.clone();
    wrong.rules.min_order_value_sompi += 1;
    assert!(choose(&wrong, args).is_err());
    let m = newest(cfg, args).unwrap();
    assert!(check_time(&m, m.expires).is_err());
    assert!(check_time(&m, m.issued - 1).is_err());
    assert!(validate_files(&m.files, 1).is_err());
    f.node.set_synced(false);
    let e = bootstrap(cfg, args, f.node.as_ref()).await.unwrap_err();
    assert!(why(&e) == Some(&Why::Node) && format!("{e:#}").contains("unsynced"));
    f.node.set_synced(true);
    f.node.push_empty(3);
    f.node.set_retention_floor(6);
    assert!(bootstrap(cfg, args, f.node.as_ref()).await.unwrap_err().to_string().contains("overlap"));
    assert!(!cfg.data_dir.exists());
}

#[tokio::test]
async fn refuses_manifest_edits_and_unsafe_names() {
    let f = fixture().await;
    let path = f.publish.out.join(MANIFEST);
    let mut signed: Signed = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    signed.manifest.sequence += 1;
    fs::write(path, serde_json::to_vec(&signed).unwrap()).unwrap();
    assert!(choose(&f.config, &f.join).is_err());
    for name in ["../index.sqlite3", "records/seg-000000000000.kobrec", "seg-1.kobrec", "seg-000000000000.kobrec.zst.gz"] {
        assert!(!segment(name))
    }
}

#[test]
fn both_commands_parse() {
    use clap::Parser;
    #[derive(Parser)]
    struct Db {
        #[command(flatten)]
        args: crate::index_cli::DbArgs,
    }
    Db::try_parse_from([
        "db",
        "bootstrap",
        "--peer",
        "a",
        "--peer",
        "b",
        "--trusted-key",
        "key",
        "--expected-start",
        "block",
        "--min-sequence",
        "1",
        "--data-dir",
        "new",
        "--network",
        "testnet-10",
        "--rpc-url",
        "ws://127.0.0.1",
    ])
    .unwrap();
    Db::try_parse_from([
        "db",
        "publish-history",
        "--out",
        "public",
        "--signing-key",
        "key",
        "--sequence",
        "1",
        "--check-settled",
        "--verify-replay",
        "--rpc-url",
        "ws://127.0.0.1",
    ])
    .unwrap();
}

#[tokio::test]
async fn fetches_a_static_peer_over_loopback() {
    use std::net::TcpListener;
    let mut f = fixture().await;
    let peer = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", peer.local_addr().unwrap());
    let root = f.publish.out.clone();
    let files = newest(&f.config, &f.join).unwrap().files;
    let server = std::thread::spawn(move || {
        for name in std::iter::once(MANIFEST.to_string()).chain(files.iter().map(|e| {
            if e.name == DB {
                DB.into()
            } else {
                format!("records/{}", e.name)
            }
        })) {
            let (mut socket, _) = peer.accept().unwrap();
            let mut request = BufReader::new(&socket).lines().map(|r| r.unwrap());
            assert_eq!(request.next().unwrap(), format!("GET /{name} HTTP/1.1"));
            assert!(request.any(|s| s.is_empty()));
            let bytes = fs::read(root.join(name)).unwrap();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", bytes.len()).unwrap();
            socket.write_all(&bytes).unwrap();
        }
    });
    f.join.peer = vec![url];
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    server.join().unwrap();
    assert!(f.config.data_dir.join("bootstrap.json").is_file());
}

#[tokio::test]
async fn refuses_a_torn_log_moderation_and_invalid_proofs() {
    let f = fixture().await;
    let root = &f.publish.out;
    let conn = rusqlite::Connection::open(root.join(DB)).unwrap();
    let network = &f.config.network;
    conn.execute_batch("DROP TABLE IF EXISTS logo_reports; CREATE TABLE logo_reports(n INTEGER); INSERT INTO logo_reports VALUES(1);")
        .unwrap();
    assert!(inspect(root, network).err().unwrap().to_string().contains("moderation"));
    conn.execute("DELETE FROM logo_reports", []).unwrap();
    conn.execute("INSERT INTO kcc23_declarations VALUES(zeroblob(32),'{}',zeroblob(32),zeroblob(32),1,1)", []).unwrap();
    assert!(inspect(root, network).is_err());
    conn.execute("DELETE FROM kcc23_declarations WHERE covenant_id=zeroblob(32)", []).unwrap();
    inspect(root, network).unwrap();
    let log = recordlog::segment_paths(&root.join("records")).unwrap().pop().unwrap();
    fs::OpenOptions::new().append(true).open(log).unwrap().write_all(&[0, 1]).unwrap();
    assert!(inspect(root, network).is_err());
}

#[tokio::test]
async fn settlement_requires_depth_and_selected_chain_membership() {
    let f = fixture().await;
    let mut src = IndexerConfig { data_dir: f.dir.path().join("source"), ..f.config.clone() };
    src.settle_depth_daa = 2;
    assert!(verify::settled(&src, f.node.as_ref()).await.is_err());
    f.node.push_empty(2);
    let hash = verify::settled(&src, f.node.as_ref()).await.unwrap();
    assert_ne!(hash, f.node.tip());
    f.node.reorg(3, vec![vec![], vec![], vec![], vec![]]);
    assert!(verify::settled(&src, f.node.as_ref()).await.is_err());
}

#[tokio::test]
async fn matching_cursor_and_frame_count_do_not_hide_bad_holdings() {
    let mut f = fixture().await;
    let src = IndexerConfig { data_dir: f.dir.path().join("source"), ..f.config.clone() };
    f.publish.out = f.dir.path().join("rechecked");
    assert!(publish(&src, &f.publish, Some(Hash32::ZERO)).unwrap_err().to_string().contains("cursor changed"));
    let c = db::open_writer(&src.db_path(), &src.network).unwrap();
    assert!(c.execute("UPDATE token_holdings SET amount=amount+1", []).unwrap() > 0);
    drop(c);
    let e = publish(&src, &f.publish, None).unwrap_err().to_string();
    assert!(e.contains("token_holdings"), "{e}");
    assert!(!f.publish.out.exists());
}

#[tokio::test]
async fn chunk_retry_uses_only_the_missing_part_and_checks_the_whole_file() {
    let f = fixture().await;
    let mut m = newest(&f.config, &f.join).unwrap();
    let dir = f.dir.path();
    let a = dir.join("a");
    let b = dir.join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let src = a.join(DB);
    let file = File::create(&src).unwrap();
    file.set_len(chunks::SIZE + 11).unwrap();
    drop(file);
    let parts = chunks::publish(&src).unwrap();
    assert_eq!(parts.chunks.len(), 2);
    let last = format!("{DB}.part-00000001");
    // The first peer has a good first part and a short last part. The second has only the last.
    fs::rename(a.join(&last), b.join(&last)).unwrap();
    fs::write(a.join(&last), [0; 4]).unwrap();
    let peers = [a.display().to_string(), b.display().to_string()];
    m.files = vec![parts];
    let dst = dir.join("assembled");
    fs::create_dir(&dst).unwrap();
    let digest = |path: PathBuf| entry(&path, DB.to_owned()).unwrap().blake3;
    fetch_files(&dst, &m, &peers).unwrap();
    assert_eq!(digest(dst.join(DB)), m.files[0].blake3);
    // Another run asks for the damaged part only. No peer has the first one any more.
    fs::remove_file(a.join(format!("{DB}.part-00000000"))).unwrap();
    let mut file = fs::OpenOptions::new().write(true).open(dst.join(DB)).unwrap();
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(chunks::SIZE)).unwrap();
    file.write_all(&[7; 20]).unwrap();
    drop(file);
    fetch_files(&dst, &m, &peers).unwrap();
    assert_eq!(digest(dst.join(DB)), m.files[0].blake3);
    // Nothing is asked for once the release has expired.
    let late = dir.join("late");
    fs::create_dir(&late).unwrap();
    let expires = std::mem::replace(&mut m.expires, 1);
    assert!(fetch_files(&late, &m, &peers).unwrap_err().to_string().contains("expired"));
    m.expires = expires;
    fs::write(b.join(last), [1; 11]).unwrap();
    assert!(fetch_files(&late, &m, &peers).unwrap_err().to_string().contains("no valid copy"));
    let whole = std::mem::replace(&mut m.files[0].blake3, Hash32::ZERO);
    assert!(fetch_files(&dst, &m, &peers).unwrap_err().to_string().contains("digest mismatch"));
    m.files[0].blake3 = whole;
    m.files.push(Entry { name: "seg-000000000000.kobrec".into(), bytes: 1, chunks: Vec::new(), blake3: Hash32::ZERO });
    validate_files(&m.files, 64 << 20).unwrap();
    m.files[0].chunks.pop();
    assert!(validate_files(&m.files, 64 << 20).is_err());
    m.files[0].chunks.clear();
    assert!(validate_files(&m.files, 64 << 20).is_err(), "a large file needs parts");
}

#[tokio::test]
async fn a_failed_download_goes_on_where_it_stopped() {
    let mut f = fixture().await;
    let good = f.dir.path().join("mirror");
    fs::create_dir_all(good.join("records")).unwrap();
    let files = newest(&f.config, &f.join).unwrap().files;
    for e in &files[1..] {
        let name = format!("records/{}", e.name);
        fs::copy(f.publish.out.join(&name), good.join(&name)).unwrap();
        fs::write(f.publish.out.join(&name), b"cut").unwrap();
    }
    assert!(bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap_err().to_string().contains("no valid copy"));
    let partial = partial(&f.config.data_dir).unwrap();
    let dir = partial.join(folder(&newest(&f.config, &f.join).unwrap()).unwrap());
    assert!(dir.join(DB).is_file() && !f.config.data_dir.exists());
    // A file of an earlier release would be read as part of the log.
    fs::write(dir.join("records/seg-000000009999.kobrec"), b"stray").unwrap();
    fs::write(dir.join(format!("{DB}-wal")), b"stray").unwrap();
    // No peer has the database now. The one that is there is checked and kept.
    fs::remove_file(f.publish.out.join(DB)).unwrap();
    f.join.peer.push(good.display().to_string());
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    assert!(!partial.exists());
    assert_eq!(recordlog::segment_paths(&f.config.records_dir()).unwrap().len(), files.len() - 1);
    sync(&Indexer::open(f.config).unwrap(), &f.node).await;
}

#[tokio::test]
async fn an_older_release_is_restored_when_the_newest_is_not_whole() {
    let mut f = fixture().await;
    let src = IndexerConfig { data_dir: f.dir.path().join("source"), ..f.config.clone() };
    let (first, newer) = two_releases(&mut f).await;
    f.join.peer = vec![first.display().to_string(), newer.display().to_string()];
    assert_eq!(newest(&f.config, &f.join).unwrap().sequence, 8);
    fs::write(newer.join(DB), b"still uploading").unwrap();
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    assert_eq!(installed(&f.config), 7);

    // Two releases under one number: neither keeps the other from being used.
    f.publish.sequence = 7;
    f.publish.out = f.dir.path().join("again");
    publish(&src, &f.publish, None).unwrap();
    f.join.peer = vec![first.display().to_string(), f.publish.out.display().to_string()];
    assert_eq!(choose(&f.config, &f.join).unwrap().len(), 2);
    f.config.data_dir = f.dir.path().join("third");
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
}

/// A mirror of `root` on loopback that answers for the files `has` accepts. For any other it closes the connection, or never
/// answers when it `stalls`.
fn mirror(root: PathBuf, has: impl Fn(&str) -> bool + Send + 'static, stalls: bool) -> String {
    let peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", peer.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for socket in peer.incoming() {
            let mut socket = socket.unwrap();
            let mut request = BufReader::new(&socket).lines().map_while(io::Result::ok);
            let Some(line) = request.next() else { continue };
            let _ = request.any(|s| s.is_empty());
            let name = line.split(' ').nth(1).unwrap().trim_start_matches('/');
            if has(name) {
                let bytes = fs::read(root.join(name)).unwrap();
                let _ = write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", bytes.len());
                let _ = socket.write_all(&bytes);
            } else if stalls {
                held.push(socket);
            }
        }
    });
    url
}

/// Publishes release 8 of a source that went on, and returns the directories of releases 7 and 8.
async fn two_releases(f: &mut Fixture) -> (PathBuf, PathBuf) {
    let src = IndexerConfig { data_dir: f.dir.path().join("source"), ..f.config.clone() };
    let older = f.publish.out.clone();
    f.node.push_empty(2);
    f.node.push_block(vec![f.genesis.clone()]);
    sync(&Indexer::open(src.clone()).unwrap(), &f.node).await;
    f.publish.sequence = 8;
    f.publish.out = f.dir.path().join("newer");
    publish(&src, &f.publish, None).unwrap();
    (older, f.publish.out.clone())
}

fn installed(cfg: &IndexerConfig) -> u64 {
    serde_json::from_slice::<Signed>(&fs::read(cfg.data_dir.join(RECEIPT)).unwrap()).unwrap().manifest.sequence
}

#[tokio::test]
async fn a_peer_that_stalls_does_not_hold_the_download() {
    let mut f = fixture().await;
    // It takes connections and never answers. The good one is asked for its parts too.
    let stalled = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", stalled.local_addr().unwrap());
    let m = newest(&f.config, &f.join).unwrap();
    let dst = f.dir.path().join("dst");
    fs::create_dir_all(dst.join("records")).unwrap();
    let begin = std::time::Instant::now();
    fetch_files(&dst, &m, &[url, f.join.peer[0].clone()]).unwrap();
    assert!(begin.elapsed().as_secs() < 20);
    assert!(inspect(&dst, &f.config.network).unwrap() == m.checkpoint);
    drop(stalled);
    // One that comes back is used again.
    let asked = AtomicUsize::new(0);
    f.join.peer =
        vec![mirror(f.publish.out.clone(), move |name| name == MANIFEST || asked.fetch_add(1, Ordering::Relaxed) >= 4, false)];
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    assert_eq!(installed(&f.config), 7);
}

#[tokio::test]
async fn an_outage_keeps_the_newest_release_for_the_next_run() {
    let mut f = fixture().await;
    let (older, newer) = two_releases(&mut f).await;
    // The only peer goes away after the database.
    f.join.peer = vec![mirror(newer.clone(), |name| name == MANIFEST || name == DB, false)];
    let e = bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap_err();
    assert!(e.to_string().contains("no peer answers"), "{e:#}");
    let partial = partial(&f.config.data_dir).unwrap();
    let dir = partial.join(folder(&newest(&f.config, &f.join).unwrap()).unwrap());
    // The next run finds an older release only, and that one not whole. What is here of the newest stays.
    let damaged = f.dir.path().join("damaged");
    fs::create_dir(&damaged).unwrap();
    fs::copy(older.join(MANIFEST), damaged.join(MANIFEST)).unwrap();
    f.join.peer = vec![damaged.display().to_string()];
    let e = bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap_err();
    assert!(e.to_string().contains("no valid copy of records"), "the error is about the newest release: {e:#}");
    assert_eq!(entry(&dir.join(DB), DB.into()).unwrap().blake3, entry(&newer.join(DB), DB.into()).unwrap().blake3);
    // Its database comes from there, no peer has it any more.
    fs::remove_file(newer.join(DB)).unwrap();
    f.join.peer = vec![older.display().to_string(), newer.display().to_string()];
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    assert_eq!(installed(&f.config), 8);
    assert!(!partial.exists());
}

#[tokio::test]
async fn a_peer_that_stalls_the_newest_release_does_not_hold_an_older_one() {
    let mut f = fixture().await;
    let (older, newer) = two_releases(&mut f).await;
    f.join.peer = vec![mirror(newer, |name| name == MANIFEST, true), older.display().to_string()];
    assert_eq!(newest(&f.config, &f.join).unwrap().sequence, 8);
    let begin = std::time::Instant::now();
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    assert_eq!(installed(&f.config), 7);
    assert!(begin.elapsed().as_secs() < 25, "no wait for the answer of the other peer");
}

#[tokio::test]
async fn a_peer_that_goes_away_does_not_keep_an_older_release_from_being_used() {
    let mut f = fixture().await;
    let (older, newer) = two_releases(&mut f).await;
    f.join.peer = vec![older.display().to_string(), mirror(newer, |name| name == MANIFEST, false)];
    assert_eq!(newest(&f.config, &f.join).unwrap().sequence, 8);
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    assert_eq!(installed(&f.config), 7);
}

fn bytes_in(dir: &Path) -> u64 {
    let entries = fs::read_dir(dir).unwrap().map(|e| e.unwrap());
    entries.map(|e| if e.path().is_dir() { bytes_in(&e.path()) } else { e.metadata().unwrap().len() }).sum()
}

#[tokio::test]
async fn a_release_that_cannot_be_completed_gives_its_space_to_another() {
    let mut f = fixture().await;
    let (older, newer) = two_releases(&mut f).await;
    fs::remove_dir_all(newer.join("records")).unwrap();
    let dir = f.dir.path().join("disk");
    prepare_at(&newer, &dir.join("8"));
    fs::copy(newer.join(DB), dir.join("8").join(DB)).unwrap();
    let releases = [prepare_at(&newer, &dir.join("8")), prepare_at(&older, &dir.join("7"))];
    assert_eq!((releases[0].parts.len(), releases[1].parts.len()), (1, 2));
    // Room for one of them.
    let room = bytes_in(&newer).max(bytes_in(&older)) + 20_000;
    let store = |part: &transfer::Part, data: &[u8]| {
        if bytes_in(&dir) + data.len() as u64 > room {
            return Err(io::ErrorKind::StorageFull.into());
        }
        chunks::store(part, data)
    };
    let peers = [newer.display().to_string(), older.display().to_string()];
    assert_eq!(transfer::fetch(&releases, &peers, Vec::new(), store).unwrap(), 1);
    assert!(!releases[0].root.exists() && releases[1].root.exists());
    // With nothing to remove the files stay for the next run.
    let only = prepare_at(&older, &dir.join("only"));
    let full = |_: &transfer::Part, _: &[u8]| Err(io::ErrorKind::StorageFull.into());
    assert!(transfer::fetch(&[only], &peers, Vec::new(), full).unwrap_err().to_string().contains("cannot store"));
    assert!(dir.join("only").join(RECEIPT).exists());
    // A file that another program holds is written once it is free.
    let mut held = true;
    let store = |part: &transfer::Part, data: &[u8]| match std::mem::take(&mut held) {
        true => Err(io::ErrorKind::PermissionDenied.into()),
        false => chunks::store(part, data),
    };
    transfer::fetch(&[prepare_at(&older, &dir.join("only"))], &peers, Vec::new(), store).unwrap();
}

fn prepare_at(public: &Path, root: &Path) -> transfer::Release {
    let signed: Signed = serde_json::from_slice(&fs::read(public.join(MANIFEST)).unwrap()).unwrap();
    prepare(root, &signed).unwrap();
    missing(root, &signed.manifest).unwrap()
}

#[tokio::test]
async fn a_complete_release_that_fails_its_check_gives_way_to_another() {
    let mut f = fixture().await;
    let (older, newer) = two_releases(&mut f).await;
    let mut signed: Signed = serde_json::from_slice(&fs::read(newer.join(MANIFEST)).unwrap()).unwrap();
    signed.manifest.checkpoint.frames += 1;
    let (signed, _) = sign(signed.manifest, &f.publish.signing_key).unwrap();
    fs::write(newer.join(MANIFEST), serde_json::to_vec(&signed).unwrap()).unwrap();
    f.join.peer = vec![newer.display().to_string()];
    assert!(bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap_err().to_string().contains("checkpoint mismatch"));
    f.join.peer.push(older.display().to_string());
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    assert_eq!(installed(&f.config), 7);
}

/// An ask and a bid of 10 whole tokens, and a token program.
fn orders(node: &MockNode) {
    use kob_protocol::state::AnyState;
    let w = World::new();
    let sell = w.create_tx(AnyState::KobAsk(ask(MAKER_A, 250_000_000)), CARRIER, MAKER_A, 10 * WHOLE);
    let buy = bid(MAKER_B, 245_000_000);
    let escrow = buy.escrow(10 * WHOLE, 2).unwrap() as u64;
    let buy = w.create_tx(AnyState::KobBid(buy), escrow, MAKER_B, 0);
    w.include(node, &[&sell, &buy]);
}

#[tokio::test]
async fn the_rebuild_check_reads_orders_and_programs_by_name() {
    let mut f = fixture_with(orders).await;
    let src = IndexerConfig { data_dir: f.dir.path().join("source"), ..f.config.clone() };
    let change = |sql: &str| {
        let c = db::open_writer(&src.db_path(), &src.network).unwrap();
        assert!(c.query_row("SELECT COUNT(*) FROM orders", [], |r| r.get::<_, i64>(0)).unwrap() == 2);
        c.execute_batch(sql).unwrap();
    };
    // The row numbers of a migrated store differ from those of a rebuilt one.
    change("UPDATE programs SET id = id + 1000; UPDATE token_holdings SET program_id = program_id + 1000;");
    f.publish.out = f.dir.path().join("migrated");
    publish(&src, &f.publish, None).unwrap();
    // The listing follows the rules of the time, so it is not compared.
    change("UPDATE orders SET listed = 0, unlisted_reason = 'min_order_value';");
    f.publish.out = f.dir.path().join("unlisted");
    publish(&src, &f.publish, None).unwrap();
    f.publish.out = f.dir.path().join("refused");
    for (sql, table) in [
        ("INSERT INTO programs (id, name) VALUES (1, 'Another'); UPDATE token_holdings SET program_id = 1;", "token_holdings"),
        ("UPDATE orders SET budget_rate = budget_rate + 1 WHERE budget_rate IS NOT NULL;", "orders"),
    ] {
        change(sql);
        let e = publish(&src, &f.publish, None).unwrap_err().to_string();
        assert!(e.contains(table), "{e}");
    }
    assert!(!f.publish.out.exists());
    let left = fs::read_dir(f.dir.path()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(".kob-"));
    assert_eq!(left.count(), 0, "neither the stage nor the rebuilt store stays");
}

#[tokio::test]
async fn a_store_that_was_pruned_once_is_not_published() {
    let mut f = fixture().await;
    let src = IndexerConfig { data_dir: f.dir.path().join("source"), ..f.config.clone() };
    db::meta_set(&db::open_writer(&src.db_path(), &src.network).unwrap(), archive::MARK_KEY, "5").unwrap();
    f.publish.out = f.dir.path().join("pruned");
    assert!(publish(&src, &f.publish, None).unwrap_err().to_string().contains("pruned"));
    assert!(!f.publish.out.exists());
}

/// A supplemental proof fixes the scale of a token's orders in the release, as it does in an index that fetched it.
#[tokio::test]
async fn supplied_metadata_lists_the_open_orders_by_its_decimals() {
    use crate::indexer::reads;
    use kob_protocol::{artifacts::TemplateId, state::AnyState, state::BidState};
    let w = World::new();
    let prep = kcc23_prep(1, kob_protocol::kcc23::encode(KCC23_EXAMPLE).unwrap());
    let (_, token) = kcc23_genesis(&prep, 0, 1);
    let order = |scale: i64, maker: u8| {
        // The public-mint program has no default decimals, so any scale is listed without a declaration.
        let (token_tpl_hash, tpl_prefix_len, tpl_suffix_len) = tok_fields(TemplateId::Kcc20PublicMint);
        let b = BidState {
            token_cov_id: token.0,
            token_tpl_hash,
            tpl_prefix_len,
            tpl_suffix_len,
            refund_tip: rtip(TemplateId::Kcc20PublicMint),
            scale,
            ..bid(maker, 250_000_000)
        };
        let escrow = b.escrow(20 * scale, 2).unwrap() as u64;
        w.create_tx(AnyState::KobBid(b), escrow, maker, 0)
    };
    let (other, declared) = (order(1_000_000, MAKER_A), order(100_000_000, MAKER_B));
    let mut f = fixture_with(|node| {
        w.include(node, &[&other]);
        w.include(node, &[&declared]);
    })
    .await;
    let src = IndexerConfig { data_dir: f.dir.path().join("source"), ..f.config.clone() };
    let (id, row) = inventory(f.dir.path());
    assert_eq!(id, token);
    fs::write(f.dir.path().join("inventory.json"), serde_json::json!({"network":src.network,"proofs":[row]}).to_string()).unwrap();
    f.publish.metadata_dir = Some(f.dir.path().into());
    f.publish.out = f.dir.path().join("supplemented");
    publish(&src, &f.publish, None).unwrap();
    let listed = |root: &Path, tx: &kob_protocol::tx::SignedTx| {
        let c = db::open_reader(&root.join(DB), &src.network).unwrap();
        let ctx = reads::ReadCtx { node_daa: None, settle_depth_daa: 0, now_unix: None };
        reads::order(&c, &ctx, &w.cov(tx, 0)).unwrap().unwrap().listed
    };
    assert!(listed(&src.data_dir, &other) && listed(&src.data_dir, &declared), "the source is not changed");
    assert!(!listed(&f.publish.out, &other) && listed(&f.publish.out, &declared));
}
