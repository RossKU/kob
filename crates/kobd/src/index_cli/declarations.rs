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

/// The most an answer may be, in bytes. A proof holds two transactions as hex, and a transaction of the largest mass is
/// about 250 KB.
const MAX_ANSWER: usize = 1 << 20;

pub(super) fn run(cfg: &IndexerConfig, peer: &str, ids: Vec<Hash32>, replace: bool) -> Result<()> {
    let peer = peer.trim_end_matches('/');
    ensure!(peer.bytes().all(|b| b.is_ascii_graphic()) && !peer.contains(['@', '#', '?', '\\']), "expected an indexer origin");
    let target = tls::target(peer).map_err(anyhow::Error::msg)?;
    ensure!(
        target.path == "/" && (peer.starts_with("https://") || (peer.starts_with("http://") && target.host == "127.0.0.1")),
        "use an HTTPS origin or HTTP on 127.0.0.1"
    );
    let _lock = WriterLock::acquire(cfg)?;
    let path = cfg.db_path();
    db::open_reader(&path, &cfg.network)?;
    let processor = indexer::processor(cfg, indexer::load_tokens(cfg)?);
    let mut conn = db::open_writer_with(&path, &cfg.network, cfg.lean)?;
    let r = fetch(&mut conn, &processor, &ids, replace, |id| ask(&format!("{peer}/v1/tokens/{id}/declaration")))?;
    println!(
        "KCC-23: {} verified and stored, {} already held, {} absent at peer; {} open order(s) listed anew by the declared decimals",
        r.stored, r.held, r.missing, r.relisted
    );
    for (id, why) in &r.refused {
        println!("  refused {id}: {why}");
    }
    if let Some(why) = r.stopped {
        bail!("stopped early, run it again for the rest: {why}");
    }
    ensure!(r.refused.is_empty(), "{} proof(s) of the peer were refused", r.refused.len());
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
    relisted: usize,
    /// The tokens whose answer is no proof of them, with the reason. The others are not affected.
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
    mut get: impl FnMut(Hash32) -> Result<Option<String>>,
) -> Result<Report> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    for id in &ids {
        ensure!(reads::token_known(conn, id)?, "token {id} is unknown locally");
    }
    let mut r = Report::default();
    for id in ids {
        let held = if replace { kcc23::declared(conn, &id)? } else { kcc23::metadata_proof(conn, &id)?.is_some() };
        if held {
            r.held += 1;
            continue;
        }
        let body = match get(id) {
            Ok(Some(body)) => body,
            Ok(None) => {
                r.missing += 1;
                continue;
            }
            Err(e) => {
                r.stopped = Some(format!("{e:#}"));
                break;
            }
        };
        match check(&id, &body) {
            Ok(proof) => {
                let tx = conn.transaction()?;
                db::meta_set(&tx, &kcc23::metadata_key(&id), &proof)?;
                r.relisted += processor.relist_declared(&tx, &id)?;
                tx.commit()?;
                r.stored += 1;
            }
            Err(e) => r.refused.push((id, format!("{e:#}"))),
        }
    }
    Ok(r)
}

/// The proof to store for `id` from a peer's answer.
///
/// The covenant id commits to the declaration and to the token's genesis outputs. It does not commit to the payload of
/// the genesis, which names the states behind those outputs and so what a declared lock holds. A genesis that does not
/// show the declared lock is therefore refused: the peer may have left it out.
fn check(id: &Hash32, body: &str) -> Result<String> {
    let proof: LaunchProof = serde_json::from_str(body).context("not a launch proof")?;
    let v = proof.verify().map_err(anyhow::Error::msg)?;
    ensure!(v.covenant_id == id.0, "the proof belongs to another token");
    ensure!(v.token.lock.is_none() || v.lock.is_some(), "the genesis does not show the lock that the declaration names");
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
        let r = fetch(&mut c, &p, &[id, id, other], false, |i| {
            calls += 1;
            Ok((i == id).then(|| body.clone()))
        })
        .unwrap();
        assert_eq!(r, Report { stored: 1, missing: 1, ..Report::default() });
        assert_eq!(calls, 2);
        assert_eq!(fetch(&mut c, &p, &[id], false, |_| panic!()).unwrap(), Report { held: 1, ..Report::default() });
        // An unknown id ends the run before the peer is asked for any.
        assert!(fetch(&mut c, &p, &[other, Hash32::ZERO], false, |_| panic!()).is_err());
        // `--replace` asks again for a fetched proof.
        let again = fetch(&mut c, &p, &[id], true, |_| Ok(Some(body.clone()))).unwrap();
        assert_eq!(again, Report { stored: 1, ..Report::default() });
        assert_eq!(kcc23::metadata_proof(&c, &id).unwrap(), Some(body));
        assert!(!kcc23::declared(&c, &id).unwrap(), "it is no declaration captured from the chain");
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
            let r = fetch(&mut c, &p, &[a, b], false, |id| Ok(Some(if id == a { wrong.clone() } else { second.clone() }))).unwrap();
            assert_eq!((r.stored, r.refused.len(), r.refused[0].0), (1, 1, a));
            assert!(kcc23::metadata_proof(&c, &a).unwrap().is_none());
            assert_eq!(kcc23::metadata_proof(&c, &b).unwrap().as_ref(), Some(&second));
        }
        // A peer that stops answering ends the run. What is stored stays.
        let mut c = c;
        let r = fetch(&mut c, &p, &[a, b], false, |id| if id == a { Ok(Some(first.clone())) } else { bail!("gone") }).unwrap();
        assert_eq!(r, Report { stored: 1, stopped: Some("gone".into()), ..Report::default() });
        assert!(kcc23::metadata_proof(&c, &a).unwrap().is_some());
    }

    /// The covenant id does not commit to the genesis payload, which names what a lock holds.
    #[test]
    fn a_genesis_that_does_not_show_the_declared_lock_is_refused() {
        let key = crate::testkit::pk(crate::testkit::MAKER_A);
        let lock = kob_protocol::creator_lock::CreatorLock::new(1_800_000_000_000, key).unwrap().script_hex();
        let mut c = db::open_memory("mainnet").unwrap();
        let (id, body) = fixture_of(&c, 1, &format!(r#"{{"name":"Locked","symbol":"LCK","decimals":8,"lock":"{lock}"}}"#));
        assert!(serde_json::from_str::<LaunchProof>(&body).unwrap().verify().is_ok(), "the proof itself is bound to the id");
        let r = fetch(&mut c, &processor(), &[id], false, |_| Ok(Some(body.clone()))).unwrap();
        assert!(r.stored == 0 && r.refused[0].1.contains("lock"), "{r:?}");
        assert!(kcc23::metadata_proof(&c, &id).unwrap().is_none());
    }
}
