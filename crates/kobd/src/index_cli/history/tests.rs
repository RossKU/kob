use super::*;
use crate::indexer::{follower::StepOutcome, kcc23::proof_json, Indexer};
use crate::testkit::*;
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

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let node = MockNode::new("testnet-10");
    let mut config =
        IndexerConfig { network: "testnet-10".into(), data_dir: dir.path().join("source"), checkpoint_secs: 0, ..Default::default() };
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
    let receipt = choose(&f.config, &f.join).unwrap().manifest;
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
    let counts = choose(&f.config, &f.join).unwrap().manifest.checkpoint.tokens;
    assert_eq!((counts.metadata, counts.kcc20, counts.declarations), (Some(1), 1, 1));
    bootstrap(&f.config, &f.join, f.node.as_ref()).await.unwrap();
    let restored = Indexer::open(f.config).unwrap();
    {
        let ing = restored.ingest.lock().unwrap();
        let c = ing.conn();
        assert!(kcc23::metadata_proof(c, &id).unwrap().is_some());
        assert_eq!(reads::token_decimals(c, &restored.tokens, &id).unwrap(), Some(8));
        assert_eq!(reads::open_standard_scale(c, &id, None).unwrap(), None);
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
    let m = choose(cfg, args).unwrap().manifest;
    assert!(check_time(&m, m.expires).is_err());
    assert!(check_time(&m, m.issued - 1).is_err());
    assert!(validate_files(&m.files, 1).is_err());
    f.node.set_synced(false);
    assert!(bootstrap(cfg, args, f.node.as_ref()).await.unwrap_err().to_string().contains("unsynced"));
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
    let files = choose(&f.config, &f.join).unwrap().manifest.files;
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
    let mut m = choose(&f.config, &f.join).unwrap().manifest;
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
    let dst = dir.join("assembled");
    chunks::fetch(&dst, DB, &parts, &peers).unwrap();
    assert_eq!(entry(&dst, DB.to_owned()).unwrap().blake3, parts.blake3);
    m.files[0] = parts;
    validate_files(&m.files, 64 << 20).unwrap();
    m.files[0].blake3 = Hash32::ZERO;
    assert!(chunks::fetch(&dst, DB, &m.files[0], &peers).is_err());
    fs::write(b.join(last), [1; 11]).unwrap();
    assert!(chunks::fetch(&dst, DB, &m.files[0], &peers).unwrap_err().to_string().contains("no valid copy"));
    m.files[0].chunks.pop();
    assert!(validate_files(&m.files, 64 << 20).is_err());
}
