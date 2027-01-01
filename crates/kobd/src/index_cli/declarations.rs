//! Explicit metadata backfill. The peer supplies no token list, chain state or listing decisions.

use crate::config::IndexerConfig;
use crate::hex::Hash32;
use crate::indexer::{db, kcc23, lock::WriterLock, reads};
use crate::rpc::tls;
use anyhow::{ensure, Context, Result};
use kob_protocol::kcc23::LaunchProof;
use rusqlite::Connection;
use std::time::Duration;

pub(super) fn run(cfg: &IndexerConfig, peer: &str, ids: Vec<Hash32>) -> Result<()> {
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
    let mut conn = db::open_writer(&path, &cfg.network)?;
    let (added, missing) = fetch(&mut conn, &ids, |id| {
        // The shared HTTP reader caps the entire response at 64 KiB and follows no redirects.
        let url = format!("{peer}/v1/tokens/{id}/declaration");
        let (status, body) = tls::http_get(&url, Duration::from_secs(10)).map_err(anyhow::Error::msg)?;
        match status {
            200 => Ok(Some(body)),
            404 => Ok(None),
            _ => anyhow::bail!("HTTP {status} for {id}"),
        }
    })?;
    println!("KCC-23: {added} verified and added, {missing} absent at peer");
    Ok(())
}

fn fetch(conn: &mut Connection, ids: &[Hash32], mut get: impl FnMut(Hash32) -> Result<Option<String>>) -> Result<(usize, usize)> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut proofs = Vec::new();
    let mut missing = 0;
    for id in ids {
        ensure!(reads::token_known(conn, &id)?, "token {id} is unknown locally");
        if kcc23::metadata_proof(conn, &id)?.is_some() {
            continue;
        }
        let Some(body) = get(id)? else {
            missing += 1;
            continue;
        };
        let proof: LaunchProof = serde_json::from_str(&body).with_context(|| format!("invalid proof for {id}"))?;
        let checked = proof.verify().map_err(anyhow::Error::msg)?;
        ensure!(checked.covenant_id == id.0, "proof belongs to a different token than {id}");
        proofs.push((id, serde_json::to_string(&proof)?));
    }
    let tx = conn.transaction()?;
    for (id, proof) in &proofs {
        db::meta_set(&tx, &kcc23::metadata_key(id), proof)?;
    }
    tx.commit()?;
    Ok((proofs.len(), missing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{kcc23_genesis, kcc23_prep, KCC23_EXAMPLE};

    fn fixture(c: &Connection, n: u8) -> (Hash32, String) {
        let prep = kcc23_prep(n.into(), kob_protocol::kcc23::encode(KCC23_EXAMPLE).unwrap());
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
    fn only_missing_known_tokens_and_no_listing_input() {
        let mut c = db::open_memory("testnet-10").unwrap();
        let (id, body) = fixture(&c, 1);
        let (other, _) = fixture(&c, 2);
        let mut calls = 0;
        assert_eq!(
            fetch(&mut c, &[id, id, other], |i| {
                calls += 1;
                Ok((i == id).then(|| body.clone()))
            })
            .unwrap(),
            (1, 1)
        );
        assert_eq!(calls, 2);
        assert_eq!(fetch(&mut c, &[id], |_| panic!()).unwrap(), (0, 0));
        assert!(fetch(&mut c, &[Hash32::ZERO], |_| panic!()).is_err());
        assert_eq!(kcc23::metadata_proof(&c, &id).unwrap(), Some(body));
        assert_eq!(kcc23::display_decimals(&c, &id).unwrap(), Some(Some(8)));
        assert_eq!(kcc23::declaration_decimals(&c, &id).unwrap(), None);
        assert!(!kcc23::declared(&c, &id).unwrap());
        assert!(reads::open_standard_scale(&c, &id, None).unwrap().is_none());
    }

    #[test]
    fn invalid_or_misaddressed_proof_cannot_partially_commit() {
        let mut c = db::open_memory("mainnet").unwrap();
        let mut pair = [fixture(&c, 1), fixture(&c, 2)];
        pair.sort();
        let [(a, first), (b, second)] = pair;
        let mut edited: serde_json::Value = serde_json::from_str(&second).unwrap();
        edited["preparation"]["payload"] = "00".into();
        for wrong in [first.clone(), edited.to_string(), "{".into()] {
            assert!(fetch(&mut c, &[a, b], |id| Ok(Some(if id == a { first.clone() } else { wrong.clone() }))).is_err());
            assert!(kcc23::metadata_proof(&c, &a).unwrap().is_none());
            assert!(kcc23::metadata_proof(&c, &b).unwrap().is_none());
        }
    }
}
