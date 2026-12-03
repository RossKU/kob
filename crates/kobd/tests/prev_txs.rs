//! The transactions that create tracked outputs (`indexer::prev_txs`): kept for every order UTXO, custody, stray and holding,
//! read back as each output's facts by the client's own check (`kob_protocol::prev_tx`), deleted once every output is spent
//! and final, reverted with their block, not kept when their id does not recompute, carried by the record log, absent from a
//! lean store, and absent for the outputs a store held before it kept them.

mod common;

use common::*;
use kob_protocol::artifacts::token_template;
use kob_protocol::build::*;
use kob_protocol::family::Family;
use kob_protocol::prev_tx::prev_output;
use kob_protocol::state::*;
use kob_protocol::tx::*;
use kobd::hex::Hash32;
use kobd::indexer::db::{self, open_memory};
use kobd::indexer::ingest::IngestConfig;
use kobd::indexer::prev_txs::{self, Lookup, Missing};
use kobd::testkit::*;

/// `c` with its node answering at `Full` verbosity, as the chain authority answers a production follower.
fn full(c: Ctx) -> Ctx {
    c.hs.node.set_full_windows(true);
    c
}

/// The stored transaction `txid`, or why there is none.
fn lookup(c: &Ctx, txid: [u8; 32]) -> Lookup {
    prev_txs::get(c.hs.ingest.lock().unwrap().conn(), &Hash32(txid)).unwrap()
}

fn kept(c: &Ctx) -> i64 {
    c.hs.query("SELECT COUNT(*) FROM prev_txs", [])
}

/// The script public keys of a transaction's outputs as the chain holds them: two version bytes, then the script, in hex.
fn spks_of(t: &SignedTx) -> Vec<String> {
    t.tx.outputs.iter().map(|o| o.script_public_key.clone()).collect()
}

fn spks_of_raw(t: &kaspa_consensus_core::tx::Transaction) -> Vec<String> {
    t.outputs.iter().map(|o| spk_to_string(&o.script_public_key)).collect()
}

/// Reads every tracked output of transaction `txid` from the stored transaction, as a client does (the id recomputes to
/// `txid`), and checks each against its row: the value, the covenant id (the order's or the token's) and, where the row has
/// it, the script public key; the script public key also against the chain's output (`spks`). Returns the rows checked.
fn check_rows(c: &Ctx, txid: [u8; 32], spks: &[String]) -> usize {
    let Lookup::Kept(p) = lookup(c, txid) else { panic!("transaction {} is not kept", kobd::hex::encode(&txid)) };
    let g = c.hs.ingest.lock().unwrap();
    let conn = g.conn();
    let read = |idx: i64| {
        let o = prev_output(&p, idx as u32).unwrap();
        assert_eq!(o.transaction_id, txid, "the id recomputes");
        assert_eq!(kobd::hex::encode(&o.script_public_key), spks[idx as usize], "output {idx} script as on chain");
        o
    };
    let mut n = 0;
    let mut st = conn
        .prepare("SELECT u.idx, u.value, u.spk, o.covenant_id FROM order_utxos u JOIN orders o ON o.id = u.order_id WHERE u.txid = ?1")
        .unwrap();
    let rows = st
        .query_map([&txid[..]], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?, r.get::<_, Vec<u8>>(3)?)))
        .unwrap();
    for r in rows {
        let (idx, value, spk, cov) = r.unwrap();
        let o = read(idx);
        assert_eq!(
            (o.value as i64, o.script_public_key, o.covenant_id.map(|c| c.to_vec())),
            (value, spk, Some(cov)),
            "order UTXO {idx}"
        );
        n += 1;
    }
    let mut st =
        conn.prepare("SELECT u.idx, u.value, t.h FROM token_utxos u JOIN ids t ON t.id = u.token_id WHERE u.txid = ?1").unwrap();
    let rows = st.query_map([&txid[..]], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?))).unwrap();
    for r in rows {
        let (idx, value, token) = r.unwrap();
        let o = read(idx);
        assert_eq!((o.value as i64, o.covenant_id.map(|c| c.to_vec())), (value, Some(token)), "order token UTXO {idx}");
        n += 1;
    }
    let mut st = conn
        .prepare("SELECT h.idx, h.value, t.h FROM token_holdings_named h JOIN ids t ON t.id = h.token_id WHERE h.txid = ?1")
        .unwrap();
    let rows = st.query_map([&txid[..]], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?))).unwrap();
    for r in rows {
        let (idx, value, token) = r.unwrap();
        let o = read(idx);
        assert_eq!((o.value as i64, o.covenant_id.map(|c| c.to_vec())), (value, Some(token)), "holding {idx}");
        n += 1;
    }
    n
}

fn cov_of(fam: Family) -> [u8; 32] {
    if fam == Family::Kron {
        TOKEN_COV_KRON
    } else {
        TOKEN_COV
    }
}

/// `sender` sends `amount` of the family's token in `input` to `to`, the change back to itself: the real `SendTokens` builder,
/// included in a block and followed. Returns the transaction and the recipient's and the change's token UTXOs.
async fn send(c: &Ctx, fam: Family, input: TokenUtxo, sender: u8, to: u8, amount: i64) -> (SignedTx, TokenUtxo, TokenUtxo) {
    let total = input.state.amount();
    let program = if fam == Family::Kron { K3 } else { T3 };
    let req = SendTokens {
        token: TokenRef { covenant_id: cov_of(fam), program },
        tokens: vec![input],
        recipients: vec![TokenRecipient { pubkey: pk(to), amount, carrier: CARRIER }],
        token_change: Some(pk(sender)),
        token_change_carrier: CARRIER,
        funding: vec![c.w.coin(sender, 100)],
        records: vec![],
        change: None,
        fee: FeeOptions::default(),
    };
    let tx = c.w.sign(&Action::SendTokens(req));
    c.push(&[&tx]).await;
    let tpl = token_template(program);
    let at = |st: &TokenState| {
        let spk = spk_to_string(&st.spk_with(tpl));
        tx.tx.outputs.iter().position(|o| o.script_public_key == spk).expect("output of the state")
    };
    let got = TokenState::user(fam, amount, pk(to), EXT);
    let change = TokenState::user(fam, total - amount, pk(sender), EXT);
    let (gi, ci) = (at(&got), at(&change));
    let (g, ch) = (c.w.token_at(&tx, gi, got), c.w.token_at(&tx, ci, change));
    (tx, g, ch)
}

/// A placement (the order and its custody), a fill (the order's continuation, its custody, the taker's units) and token
/// transfers in both families: each creating transaction is kept, and each tracked output reads back from it as its row.
#[tokio::test]
async fn every_tracked_output_reads_back_from_its_kept_transaction() {
    let c = full(Ctx::new());
    let r = resting(&c, SIDE_ASK, P250).await;
    assert!(check_rows(&c, r.create.tx.id, &spks_of(&r.create)) >= 3, "the order, its custody and the custody holding");
    let mut b = batch(&c.w, c.daa(), vec![]);
    r.add_to(&c, &mut b, 4 * WHOLE);
    let fill = c.w.sign(&Action::Batch(b));
    c.push(&[&fill]).await;
    assert!(check_rows(&c, fill.tx.id, &spks_of(&fill)) >= 3, "the continuation, its custody and holdings");
    for fam in [Family::Kcc20, Family::Kron] {
        let tok = c.w.token_for(fam, TAKER, 1_000);
        let (tx, _, _) = send(&c, fam, tok, TAKER, MAKER_A, 300).await;
        assert_eq!(check_rows(&c, tx.tx.id, &spks_of(&tx)), 2, "{fam:?}: the recipient's units and the change");
    }
    // the counters of `/v1/health` follow the table
    let g = c.hs.ingest.lock().unwrap();
    let (n, bytes) = prev_txs::totals(g.conn()).unwrap();
    let real: (i64, i64) =
        g.conn().query_row("SELECT COUNT(*), SUM(length(tx)) FROM prev_txs", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((n, bytes), real);
    assert_eq!(n, 4);
}

/// The outputs of a token genesis, a creator lock's share (owner scheme 3) among them, are holdings from its block: the
/// genesis is kept and each reads back from it.
#[tokio::test]
async fn a_genesis_with_a_lock_share_is_kept() {
    use kob_protocol::issue::{build_creation, FundingUtxo, Holder, IssueSpec};
    let c = full(Ctx::new());
    let funding = FundingUtxo {
        outpoint: kaspa_consensus_core::tx::TransactionOutpoint::new(kaspa_consensus_core::Hash::from_bytes([0x5b; 32]), 0),
        amount: 1_000 * KAS,
        owner_pubkey: pk(TAKER),
    };
    let lock = [0x77; 32];
    let spec = IssueSpec::new(
        "Lock Token",
        "LOCK",
        8,
        1_000,
        vec![Holder::new(pk(MAKER_A), 0, 700), Holder::new(lock, 3, 300)],
        vec![funding],
    );
    let mut plan = build_creation(&spec).unwrap();
    plan.sign(&secp256k1::SecretKey::from_slice(&sk(TAKER)).unwrap()).unwrap();
    c.hs.node.push_block(vec![kcc23_wire(&plan.prep.tx, true), kcc23_wire(&plan.genesis.tx, true)]);
    c.hs.sync().await;
    let genesis = plan.genesis.txid().as_bytes();
    let share: i64 = c.hs.query("SELECT COUNT(*) FROM token_holdings_named WHERE txid = ?1 AND owner_kind = 3", [&genesis[..]]);
    assert_eq!(share, 1, "the lock's share is a holding");
    assert_eq!(check_rows(&c, genesis, &spks_of_raw(&plan.genesis.tx)), 2);
    // the preparation creates nothing tracked
    assert_eq!(lookup(&c, plan.prep.txid().as_bytes()), Lookup::Missing(Missing::Unknown));
}

/// A transaction that creates nothing tracked is not kept; neither is one the store never saw.
#[tokio::test]
async fn a_transaction_that_creates_nothing_tracked_is_not_kept() {
    let c = full(Ctx::new());
    let noise = noise_tx(7, true);
    c.hs.node.push_block(vec![noise.clone()]);
    c.hs.sync().await;
    assert_eq!(kept(&c), 0);
    assert_eq!(lookup(&c, noise.verbose_data.transaction_id.0), Lookup::Missing(Missing::Unknown));
    assert_eq!(lookup(&c, [0x42; 32]), Lookup::Missing(Missing::Unknown));
}

/// A transaction stays while an output it created is unspent, and while a spend of one is inside the reorg window; it goes
/// once the last spend is final.
#[tokio::test]
async fn a_transaction_goes_once_every_output_is_spent_and_final() {
    let window = 5;
    let hs = Harness::with_node(MockNode::new("testnet-10"), conn(), None, IngestConfig { reorg_window_daa: window, ..wide_window() });
    let c = full(Ctx::with(hs));
    let tok = c.w.token_for(Family::Kcc20, TAKER, 1_000);
    let (tx1, got, change) = send(&c, Family::Kcc20, tok, TAKER, MAKER_A, 300).await;
    let first = tx1.tx.id;
    send(&c, Family::Kcc20, got, MAKER_A, MAKER_B, 100).await;
    c.hs.node.push_empty(2 * window as usize);
    c.hs.sync().await;
    assert!(matches!(lookup(&c, first), Lookup::Kept(_)), "the change is unspent");
    // the last output is spent: kept while the spend can still be reverted
    send(&c, Family::Kcc20, change, TAKER, MAKER_B, 600).await;
    assert!(matches!(lookup(&c, first), Lookup::Kept(_)), "the spend is inside the window");
    c.hs.node.push_empty(2 * window as usize);
    c.hs.sync().await;
    assert_eq!(lookup(&c, first), Lookup::Missing(Missing::Spent));
    assert_eq!(kept(&c), 2, "the two later transfers, whose outputs are unspent");
    assert_eq!(prev_txs::totals(c.hs.ingest.lock().unwrap().conn()).unwrap().0, 2);
}

/// A reorg that reverts the block of the creating transaction takes it away with its rows; the same transaction accepted
/// again is kept again.
#[tokio::test]
async fn a_reorg_takes_the_transaction_back() {
    let c = full(Ctx::new());
    let r = resting(&c, SIDE_ASK, P250).await;
    let id = r.create.tx.id;
    assert!(matches!(lookup(&c, id), Lookup::Kept(_)));
    c.hs.node.reorg(1, vec![vec![]]);
    c.hs.sync().await;
    assert_eq!(lookup(&c, id), Lookup::Missing(Missing::Unknown));
    assert_eq!(kept(&c), 0);
    c.hs.node.push_block(vec![wire_tx(&r.create.tx)]);
    c.hs.sync().await;
    assert!(check_rows(&c, id, &spks_of(&r.create)) >= 3);
}

/// A transaction whose fields as the window carries them do not hash to its id is not kept and is counted. Its record is
/// applied like any other, so such a window cannot stop the store.
#[tokio::test]
async fn a_transaction_whose_id_does_not_recompute_is_not_kept() {
    let c = full(Ctx::new());
    let create = c.w.create_tx(AnyState::KobAsk(ask(MAKER_A, P250)), CARRIER, MAKER_A, 10 * WHOLE);
    let mut altered = wire_tx(&create.tx);
    altered.lock_time = Some(altered.lock_time.unwrap() + 1);
    let before = prev_txs::refused_total();
    // the processor applies its record without the transaction
    let conn = open_memory("testnet-10").unwrap();
    let header = kobd::rpc::types::ChainBlockHeader { hash: Hash32([9; 32]), daa_score: 10, ..Default::default() };
    let recs = processor().extract_and_apply_block(&conn, &header, &[altered.clone()], &mut Default::default()).unwrap();
    assert_eq!(recs.len(), 1);
    assert!(recs[0].prev_tx.is_none());
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM prev_txs", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    assert!(prev_txs::refused_total() > before);
    // and the follower applies its block and keeps nothing of it
    let before = prev_txs::refused_total();
    c.hs.node.push_block(vec![altered]);
    c.hs.sync().await;
    assert_eq!(c.hs.query::<i64>("SELECT COUNT(*) FROM orders", []), 1);
    assert_eq!(kept(&c), 0);
    assert!(prev_txs::refused_total() > before);
    assert_eq!(lookup(&c, create.tx.id), Lookup::Missing(Missing::NotKept));
}

/// A lean store (an executor's) keeps none.
#[tokio::test]
async fn a_lean_store_keeps_none() {
    let c = full(Ctx::with(Harness::lean(8)));
    let r = resting(&c, SIDE_ASK, P250).await;
    assert_eq!(c.hs.query::<i64>("SELECT COUNT(*) FROM orders", []), 1);
    assert_eq!(kept(&c), 0);
    assert_eq!(lookup(&c, r.create.tx.id), Lookup::Missing(Missing::NotKept));
    assert!(!IngestConfig { lean: Some(kobd::indexer::lean::LeanConfig::new(0, 0)), ..IngestConfig::default() }.keeps_prev_txs());
    assert!(IngestConfig::default().keeps_prev_txs());
}

/// The record log carries a kept transaction: a replay keeps the same ones.
#[tokio::test]
async fn a_replay_keeps_the_same_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let (log, _) = kobd::indexer::recordlog::RecordLog::open(dir.path(), 1 << 20, 0).unwrap();
    let c = full(Ctx::with(Harness::new(conn(), Some(log))));
    let r = resting(&c, SIDE_ASK, P250).await;
    let tok = c.w.token_for(Family::Kron, TAKER, 1_000);
    send(&c, Family::Kron, tok, TAKER, MAKER_A, 300).await;
    let live: Vec<(Vec<u8>, Vec<u8>)> = {
        let g = c.hs.ingest.lock().unwrap();
        let mut st = g.conn().prepare("SELECT txid, tx FROM prev_txs ORDER BY txid").unwrap();
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
        v
    };
    assert_eq!(live.len(), 2);
    drop(c);
    let logged = kobd::indexer::recordlog::read_all(dir.path()).unwrap();
    assert!(logged
        .records
        .iter()
        .flat_map(|(_, b)| &b.blocks)
        .flat_map(|b| &b.txs)
        .any(|t| t.txid.0 == r.create.tx.id && t.prev_tx.is_some()));
    let mut ing = kobd::indexer::ingest::Ingest::new(open_memory("testnet-10").unwrap(), processor(), None).with_config(wide_window());
    ing.init_cursor(&kobd::indexer::ingest::Cursor { hash: logged.records[0].1.start, daa: 0 }).unwrap();
    ing.replay(logged.records).unwrap();
    let mut st = ing.conn().prepare("SELECT txid, tx FROM prev_txs ORDER BY txid").unwrap();
    let replayed: Vec<(Vec<u8>, Vec<u8>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(replayed, live);
}

/// A logged transaction whose id does not recompute is not kept on a replay, and the replay goes on: the rest of the log is
/// applied and the others are kept.
#[tokio::test]
async fn a_replay_does_not_keep_a_logged_transaction_whose_id_does_not_recompute() {
    let dir = tempfile::tempdir().unwrap();
    let (log, _) = kobd::indexer::recordlog::RecordLog::open(dir.path(), 1 << 20, 0).unwrap();
    let c = full(Ctx::with(Harness::new(conn(), Some(log))));
    let r = resting(&c, SIDE_ASK, P250).await;
    let tok = c.w.token_for(Family::Kron, TAKER, 1_000);
    send(&c, Family::Kron, tok, TAKER, MAKER_A, 300).await;
    assert_eq!(kept(&c), 2);
    drop(c);
    let mut logged = kobd::indexer::recordlog::read_all(dir.path()).unwrap();
    let mut altered = 0;
    for t in logged.records.iter_mut().flat_map(|(_, b)| &mut b.blocks).flat_map(|b| &mut b.txs) {
        if t.txid.0 == r.create.tx.id {
            t.prev_tx.as_mut().unwrap().lock_time += 1;
            altered += 1;
        }
    }
    assert_eq!(altered, 1);
    let before = prev_txs::refused_total();
    let mut ing = kobd::indexer::ingest::Ingest::new(open_memory("testnet-10").unwrap(), processor(), None).with_config(wide_window());
    ing.init_cursor(&kobd::indexer::ingest::Cursor { hash: logged.records[0].1.start, daa: 0 }).unwrap();
    ing.replay(logged.records).unwrap();
    assert!(prev_txs::refused_total() > before);
    assert_eq!(ing.conn().query_row("SELECT COUNT(*) FROM orders", [], |r| r.get::<_, i64>(0)).unwrap(), 1, "its record is applied");
    assert_eq!(ing.conn().query_row("SELECT COUNT(*) FROM prev_txs", [], |r| r.get::<_, i64>(0)).unwrap(), 1, "the other one is kept");
    assert_eq!(prev_txs::get(ing.conn(), &Hash32(r.create.tx.id)).unwrap(), Lookup::Missing(Missing::NotKept));
}

/// A stored row that does not decode is answered as not kept, alone and in a batch, and the batch serves the others.
#[tokio::test]
async fn a_stored_row_that_does_not_decode_is_answered_as_not_kept() {
    let c = full(Ctx::new());
    let r = resting(&c, SIDE_ASK, P250).await;
    let tok = c.w.token_for(Family::Kron, TAKER, 1_000);
    let (sent, _, _) = send(&c, Family::Kron, tok, TAKER, MAKER_A, 300).await;
    let (bad, good) = (Hash32(r.create.tx.id), Hash32(sent.tx.id));
    let g = c.hs.ingest.lock().unwrap();
    g.conn().execute("UPDATE prev_txs SET tx = x'ff' WHERE txid = ?1", [&bad.0[..]]).unwrap();
    assert_eq!(prev_txs::get(g.conn(), &bad).unwrap(), Lookup::Missing(Missing::NotKept));
    let many = prev_txs::get_many(g.conn(), &[bad, good]).unwrap();
    assert_eq!(many[0], (bad, prev_txs::BatchItem::Missing(Missing::NotKept)));
    assert!(matches!(&many[1], (id, prev_txs::BatchItem::Kept(_)) if *id == good));
}

/// A store of a build that kept no transactions opens with the table empty: the outputs it already tracks are not kept, the
/// ones created from then on are.
#[tokio::test]
async fn a_store_from_before_serves_its_outputs_as_not_kept_and_keeps_new_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.sqlite3");
    let mut c = full(Ctx::with(Harness::new(db::open_writer(&path, "testnet-10").unwrap(), None)));
    let old = resting(&c, SIDE_ASK, P250).await;
    let node = c.hs.node.clone();
    // the store as the earlier build left it: no table, no triggers, no counters or marks of it
    c.hs = Harness::new(open_memory("testnet-10").unwrap(), None);
    {
        let w = rusqlite::Connection::open(&path).unwrap();
        w.execute_batch(
            "DROP TRIGGER counters_prev_txs_insert; DROP TRIGGER counters_prev_txs_delete; DROP TABLE prev_txs; \
             DELETE FROM counters WHERE name IN ('prev_txs', 'prev_tx_bytes'); DELETE FROM meta WHERE k LIKE 'prev_txs%';",
        )
        .unwrap();
    }
    let w = db::open_writer(&path, "testnet-10").unwrap();
    let since: u64 = db::meta_get(&w, "prev_txs_since_daa").unwrap().unwrap().parse().unwrap();
    assert!(since >= old.daa(&c), "kept from the cursor of the first open on");
    c.hs = Harness::with_node(node, w, None, wide_window());
    assert_eq!(lookup(&c, old.create.tx.id), Lookup::Missing(Missing::NotKept));
    let tok = c.w.token_for(Family::Kcc20, TAKER, 1_000);
    let (tx, _, _) = send(&c, Family::Kcc20, tok, TAKER, MAKER_A, 300).await;
    assert_eq!(check_rows(&c, tx.tx.id, &spks_of(&tx)), 2);
    assert_eq!(prev_txs::totals(c.hs.ingest.lock().unwrap().conn()).unwrap().0, 1);
    // the old order still reads as before
    assert_eq!(c.hs.status(&old.cov(&c)), "open");
}

/// What a kept transaction costs: its stored form, and what its section adds to the record log, raw and as the sealed segments
/// keep it (zstd at the segments' level), for a placement, a fill and a transfer of this test world.
#[tokio::test]
async fn the_cost_of_a_kept_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let (log, _) = kobd::indexer::recordlog::RecordLog::open(dir.path(), 1 << 20, 0).unwrap();
    let c = full(Ctx::with(Harness::new(conn(), Some(log))));
    let r = resting(&c, SIDE_ASK, P250).await;
    let mut b = batch(&c.w, c.daa(), vec![]);
    r.add_to(&c, &mut b, 4 * WHOLE);
    let fill = c.w.sign(&Action::Batch(b));
    c.push(&[&fill]).await;
    let tok = c.w.token_for(Family::Kcc20, TAKER, 1_000);
    let (transfer, _, _) = send(&c, Family::Kcc20, tok, TAKER, MAKER_A, 300).await;
    let stored: Vec<i64> = [r.create.tx.id, fill.tx.id, transfer.tx.id]
        .iter()
        .map(|id| c.hs.query("SELECT length(tx) FROM prev_txs WHERE txid = ?1", [&id[..]]))
        .collect();
    drop(c);
    let logged = kobd::indexer::recordlog::read_all(dir.path()).unwrap();
    let batches: Vec<_> = logged.records.into_iter().map(|(_, b)| b).collect();
    let without: Vec<_> = batches
        .iter()
        .cloned()
        .map(|mut b| {
            b.blocks.iter_mut().flat_map(|x| x.txs.iter_mut()).for_each(|t| t.prev_tx = None);
            b
        })
        .collect();
    let size = |bs: &[kobd::indexer::recordlog::LogBatch]| -> (usize, usize) {
        let raw: Vec<u8> = bs.iter().flat_map(|b| b.encode(0)).collect();
        (raw.len(), zstd::encode_all(&raw[..], 9).unwrap().len())
    };
    let (with, plain) = (size(&batches), size(&without));
    eprintln!("stored bytes: placement {}, fill {}, transfer {}", stored[0], stored[1], stored[2]);
    eprintln!("record log: {} B raw, {} B zstd without the sections; {} B raw, {} B zstd with them", plain.0, plain.1, with.0, with.1);
    assert!(stored.iter().all(|n| *n > 0 && (*n as usize) <= prev_txs::MAX_LOGGED_BYTES));
    assert!(with.0 > plain.0);
}
