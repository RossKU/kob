//! Explicit metadata backfill. The peer supplies no token list and no chain state. What it sends about a token counts
//! only as far as the covenant id commits to it.

use crate::config::IndexerConfig;
use crate::hex::Hash32;
use crate::indexer::{self, db, kcc23, lock::WriterLock, processor::Processor, reads};
use crate::rpc::tls;
use anyhow::{bail, ensure, Context, Result};
use kob_protocol::kcc23::LaunchProof;
use rusqlite::Connection;
use std::time::Duration;

/// The most an answer may be, in bytes. A proof holds two transactions as hex. Those of a launch take a few KB, and a peer can
/// pad the genesis, which every read of the token decodes again.
const MAX_ANSWER: usize = 256 << 10;

/// The peer is given up after this many failures in a row.
const MAX_FAILURES: u32 = 3;

pub(super) fn run(cfg: &IndexerConfig, peer: &str, ids: Vec<Hash32>, replace: bool, genesis: &[Hash32]) -> Result<()> {
    let peer = peer.trim_end_matches('/');
    ensure!(peer.bytes().all(|b| b.is_ascii_graphic()) && !peer.contains(['@', '#', '?', '\\']), "expected an indexer origin");
    let target = tls::target(peer).map_err(anyhow::Error::msg)?;
    ensure!(
        target.path == "/" && (peer.starts_with("https://") || (peer.starts_with("http://") && target.host == "127.0.0.1")),
        "use an HTTPS origin or HTTP on 127.0.0.1"
    );
    let tokens = indexer::load_tokens(cfg)?;
    ensure!(
        !cfg.rules.require_allowlist || tokens.is_open() || !tokens.is_empty(),
        "no token list: name the one the indexer runs with (--config or --tokens), because the orders are listed again by it"
    );
    let _lock = WriterLock::acquire(cfg)?;
    let path = cfg.db_path();
    db::open_reader(&path, &cfg.network)?;
    let processor = indexer::processor(cfg, tokens);
    let mut conn = db::open_writer_with(&path, &cfg.network, cfg.lean)?;
    let r = fetch(&mut conn, &processor, &ids, replace, genesis, |id| ask(&format!("{peer}/v1/tokens/{id}/declaration")))?;
    println!(
        "KCC-23: {} verified and stored, {} already held, {} absent at peer; by the declared decimals {} open order(s) are now listed \
         and {} no longer",
        r.stored, r.held, r.missing, r.listed, r.unlisted
    );
    for (id, why) in &r.refused {
        println!("  refused {id}: {why}");
    }
    if let Some(why) = r.stopped {
        bail!("stopped early, run it again for the rest: {why}");
    }
    ensure!(r.refused.is_empty(), "{} token(s) without a usable answer of the peer", r.refused.len());
    Ok(())
}

/// The proof at `url`, or `None` when the peer holds none. A busy peer (429) is asked again, for about 15 s.
fn ask(url: &str) -> Result<Option<String>> {
    for wait in [0, 1, 2, 4, 8] {
        std::thread::sleep(Duration::from_secs(wait));
        let (status, body) = tls::http_get_up_to(url, Duration::from_secs(10), MAX_ANSWER).map_err(anyhow::Error::msg)?;
        match status {
            200 => return Ok(Some(body)),
            404 => return Ok(None),
            429 => continue,
            _ => bail!("HTTP {status} for {url}"),
        }
    }
    bail!("HTTP 429 for {url}")
}

/// What [`fetch`] did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Report {
    stored: usize,
    held: usize,
    missing: usize,
    /// Open orders that the declared decimals brought into the books, and out of them.
    listed: usize,
    unlisted: usize,
    /// The tokens without an answer that is a proof of them, with the reason. The others are not affected.
    refused: Vec<(Hash32, String)>,
    /// Why the peer was not asked for the rest.
    stopped: Option<String>,
}

/// Stores the proof of each token of `ids` that has none. Each is committed on its own, with the new listing of the
/// token's orders, so a later failure keeps what is done and a second run asks only for the rest.
fn fetch(
    conn: &mut Connection,
    processor: &Processor,
    ids: &[Hash32],
    replace: bool,
    genesis: &[Hash32],
    mut get: impl FnMut(Hash32) -> Result<Option<String>>,
) -> Result<Report> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    for id in &ids {
        ensure!(observed(conn, id)?, "token {id} is unknown locally");
    }
    let mut r = Report::default();
    let mut failures = 0;
    for id in ids {
        if failures == MAX_FAILURES {
            r.stopped = Some(format!("{failures} failures in a row"));
            break;
        }
        let held = if replace { kcc23::declared(conn, &id)? } else { kcc23::metadata_proof(conn, &id)?.is_some() };
        if held {
            r.held += 1;
            continue;
        }
        let answer = get(id);
        failures = if answer.is_ok() { 0 } else { failures + 1 };
        let checked = match answer {
            Ok(Some(body)) => check(&id, &body, genesis),
            Ok(None) => {
                r.missing += 1;
                continue;
            }
            Err(e) => Err(e),
        };
        match checked {
            Ok(proof) => {
                let tx = conn.transaction()?;
                db::meta_set(&tx, &kcc23::metadata_key(&id), &proof)?;
                let (listed, unlisted) = processor.relist_declared(&tx, &id)?;
                tx.commit()?;
                r.stored += 1;
                r.listed += listed;
                r.unlisted += unlisted;
            }
            Err(e) => r.refused.push((id, format!("{e:#}"))),
        }
    }
    Ok(r)
}

/// Whether the store holds an order, an event or a holding of the token. One that was never traded is in no token view, but
/// its holders see it in their wallets and look up its name.
fn observed(conn: &Connection, id: &Hash32) -> Result<bool> {
    Ok(reads::token_known(conn, id)?
        || conn
            .prepare_cached("SELECT 1 FROM holding_programs WHERE token_id = (SELECT id FROM ids WHERE h = ?1)")?
            .exists([&id.0[..]])?)
}

/// The proof to store for `id` from a peer's answer.
///
/// The covenant id commits to the declaration and to the token's genesis outputs. It does not commit to the rest of the
/// genesis: the payload, which names the states behind those outputs and so what a declared lock holds, and the lock's
/// coin, which opens an automatic one. A peer could leave them out or add them, so a declaration with a lock needs a
/// genesis transaction that the operator confirmed. Its id commits to all of it.
fn check(id: &Hash32, body: &str, genesis: &[Hash32]) -> Result<String> {
    let proof: LaunchProof = serde_json::from_str(body).context("not a launch proof")?;
    let v = proof.verify().map_err(anyhow::Error::msg)?;
    ensure!(v.covenant_id == id.0, "the proof belongs to another token");
    let txid = Hash32(v.genesis_txid);
    ensure!(
        v.token.lock.is_none() || genesis.contains(&txid),
        "it declares a creator lock, which depends on the genesis transaction, and the peer can send another one: confirm on an \
         explorer that transaction {txid} created this token, then add --genesis {txid}"
    );
    Ok(serde_json::to_string(&proof)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{kcc23_genesis, kcc23_prep, processor, KCC23_EXAMPLE};

    fn fixture(c: &Connection, n: u8) -> (Hash32, String) {
        fixture_of(c, n, KCC23_EXAMPLE)
    }

    fn fixture_of(c: &Connection, n: u8, declaration: &str) -> (Hash32, String) {
        let prep = kcc23_prep(n.into(), kob_protocol::kcc23::encode(declaration).unwrap());
        let (genesis, id) = kcc23_genesis(&prep, 0, 1);
        c.execute(
            "INSERT INTO token_events (token_cov_id,kind,txid,block_seq,daa) VALUES (?1,'seen',?2,1,1)",
            rusqlite::params![&id.0[..], &[n; 32][..]],
        )
        .unwrap();
        let proof = LaunchProof::of(&prep, &genesis, kaspa_consensus_core::Hash::from_bytes(id.0));
        (id, serde_json::to_string(&proof).unwrap())
    }

    #[test]
    fn only_missing_known_tokens_are_asked_for() {
        let mut c = db::open_memory("testnet-10").unwrap();
        let p = processor();
        let (id, body) = fixture(&c, 1);
        let (other, _) = fixture(&c, 2);
        let mut calls = 0;
        let r = fetch(&mut c, &p, &[id, id, other], false, &[], |i| {
            calls += 1;
            Ok((i == id).then(|| body.clone()))
        })
        .unwrap();
        assert_eq!(r, Report { stored: 1, missing: 1, ..Report::default() });
        assert_eq!(calls, 2);
        assert_eq!(fetch(&mut c, &p, &[id], false, &[], |_| panic!()).unwrap(), Report { held: 1, ..Report::default() });
        // An unknown id ends the run before the peer is asked for any.
        assert!(fetch(&mut c, &p, &[other, Hash32::ZERO], false, &[], |_| panic!()).is_err());
        // A holding alone makes a token known.
        let (held, proof) = fixture(&c, 3);
        c.execute("DELETE FROM token_events WHERE token_cov_id = ?1", [&held.0[..]]).unwrap();
        assert!(fetch(&mut c, &p, &[held], false, &[], |_| panic!()).is_err());
        c.execute("INSERT INTO ids (h) VALUES (?1)", [&held.0[..]]).unwrap();
        c.execute("INSERT INTO holding_programs SELECT id, 'KCC20', 1 FROM ids WHERE h = ?1", [&held.0[..]]).unwrap();
        assert_eq!(fetch(&mut c, &p, &[held], false, &[], |_| Ok(Some(proof.clone()))).unwrap().stored, 1);
        // `--replace` asks again for a fetched proof.
        let again = fetch(&mut c, &p, &[id], true, &[], |_| Ok(Some(body.clone()))).unwrap();
        assert_eq!(again, Report { stored: 1, ..Report::default() });
        assert_eq!(kcc23::metadata_proof(&c, &id).unwrap(), Some(body));
        assert!(!kcc23::declared(&c, &id).unwrap(), "it is no declaration captured from the chain");
        // A declaration captured from the chain is not asked for, and wins over the fetched one.
        c.execute("INSERT INTO kcc23_declarations VALUES (?1,'{}',zeroblob(32),zeroblob(32),1,1)", [&other.0[..]]).unwrap();
        assert_eq!(fetch(&mut c, &p, &[other], true, &[], |_| panic!()).unwrap(), Report { held: 1, ..Report::default() });
        db::meta_set(&c, &kcc23::metadata_key(&other), "fetched").unwrap();
        assert_eq!(kcc23::metadata_proof(&c, &other).unwrap().as_deref(), Some("{}"));
        // The views and the listing rule name the same decimals.
        assert_eq!(kcc23::declaration_decimals(&c, &id).unwrap(), Some(Some(8)));
        assert_eq!(reads::token_decimals(&c, &p.tokens, &id).unwrap(), Some(8));
        assert_eq!(reads::open_standard_scale(&c, &id, None).unwrap(), Some(100_000_000));
    }

    #[test]
    fn a_refused_answer_is_not_stored_and_stops_no_other_token() {
        let p = processor();
        let c = db::open_memory("mainnet").unwrap();
        let mut pair = [fixture(&c, 1), fixture(&c, 2)];
        pair.sort();
        let [(a, first), (b, second)] = pair;
        let mut edited: serde_json::Value = serde_json::from_str(&first).unwrap();
        edited["preparation"]["payload"] = "00".into();
        for wrong in [second.clone(), edited.to_string(), "{".into()] {
            let mut c = db::open_memory("mainnet").unwrap();
            fixture(&c, 1);
            fixture(&c, 2);
            let r =
                fetch(&mut c, &p, &[a, b], false, &[], |id| Ok(Some(if id == a { wrong.clone() } else { second.clone() }))).unwrap();
            assert_eq!((r.stored, r.refused.len(), r.refused[0].0), (1, 1, a));
            assert!(kcc23::metadata_proof(&c, &a).unwrap().is_none());
            assert_eq!(kcc23::metadata_proof(&c, &b).unwrap().as_ref(), Some(&second));
        }
        // One failure is the token's. A peer that keeps failing ends the run. What is stored stays.
        let mut c = c;
        let more: Vec<Hash32> = (3..8).map(|n| fixture(&c, n).0).collect();
        let r =
            fetch(&mut c, &p, &[a, b], false, &[], |id| if id == a { bail!("HTTP 500") } else { Ok(Some(second.clone())) }).unwrap();
        assert_eq!((r.stored, r.refused.len(), r.stopped), (1, 1, None));
        let mut calls = 0;
        let r = fetch(&mut c, &p, &more, false, &[], |_| {
            calls += 1;
            bail!("gone")
        })
        .unwrap();
        assert!(r.refused.len() == 3 && r.stopped.is_some(), "{r:?}");
        assert_eq!(calls, 3, "the rest is not asked for");
        assert!(kcc23::metadata_proof(&c, &b).unwrap().is_some());
    }

    /// The covenant id does not commit to the genesis payload and its other outputs, which a lock depends on.
    #[test]
    fn a_declared_lock_needs_a_confirmed_genesis() {
        let key = crate::testkit::pk(crate::testkit::MAKER_A);
        let lock = kob_protocol::creator_lock::CreatorLock::new(1_800_000_000_000, key).unwrap().script_hex();
        let mut c = db::open_memory("mainnet").unwrap();
        let (id, body) = fixture_of(&c, 1, &format!(r#"{{"name":"Locked","symbol":"LCK","decimals":8,"lock":"{lock}"}}"#));
        let v = serde_json::from_str::<LaunchProof>(&body).unwrap().verify().unwrap();
        assert!(v.token.lock.is_some() && v.lock.is_none(), "bound to the id, and the genesis shows no lock");
        let txid = Hash32(v.genesis_txid);
        for confirmed in [vec![], vec![Hash32::ZERO]] {
            let r = fetch(&mut c, &processor(), &[id], false, &confirmed, |_| Ok(Some(body.clone()))).unwrap();
            assert!(r.stored == 0 && r.refused[0].1.contains(&format!("--genesis {txid}")), "{r:?}");
            assert!(kcc23::metadata_proof(&c, &id).unwrap().is_none());
        }
        assert_eq!(fetch(&mut c, &processor(), &[id], false, &[txid], |_| Ok(Some(body.clone()))).unwrap().stored, 1);
    }
}
