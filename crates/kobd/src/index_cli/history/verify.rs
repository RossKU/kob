//! Optional publication checks. A log records accepted transactions that affect the index,
//! but not every block, a pending preparation or the reader's local row numbers.

use super::*;
use rusqlite::Connection;

pub(in crate::index_cli) async fn settled(cfg: &IndexerConfig, node: &impl ChainSource) -> Result<Hash32> {
    let (hash, daa) = {
        let c = db::open_reader(&cfg.db_path(), &cfg.network)?;
        let hash = Hash32::parse(&db::meta_get(&c, "cursor_hash")?.context("no cursor")?)?;
        let daa = db::meta_get(&c, "cursor_daa")?.context("no cursor DAA")?.parse::<u64>()?;
        (hash, daa)
    };
    let tip = check_cursor(node, &cfg.network, hash, daa).await?;
    ensure!(cfg.settle_depth_daa > 0 && tip.saturating_sub(daa) >= cfg.settle_depth_daa, "snapshot cursor has not settled");
    Ok(hash)
}

// Compare indexed facts, not SQLite row IDs, reorg windows or the distribution of rows across pages.
// Each SELECT has a deterministic order and streams through both readers one row at a time. Its first column is the id that
// an error names.
fn compare(source: &Connection, replay: &Connection, table: &str, sql: &str) -> Result<()> {
    fn id(row: &rusqlite::Row) -> Result<String> {
        Ok(crate::hex::encode(row.get_ref(0)?.as_blob()?))
    }
    let mut left = source.prepare(sql)?;
    let mut right = replay.prepare(sql)?;
    let mut a = left.query([])?;
    let mut b = right.query([])?;
    loop {
        match (a.next()?, b.next()?) {
            (None, None) => return Ok(()),
            (Some(x), Some(y)) => {
                for i in 0..x.as_ref().column_count() {
                    ensure!(
                        x.get_ref(i)? == y.get_ref(i)?,
                        "log replay differs in {table} at {}, column {}",
                        id(x)?,
                        x.as_ref().column_name(i)?
                    );
                }
            }
            (Some(x), None) => anyhow::bail!("log replay lacks {} in {table}", id(x)?),
            (None, Some(y)) => anyhow::bail!("only the log replay has {} in {table}", id(y)?),
        }
    }
}

pub(super) fn replay(cfg: &IndexerConfig, root: &Path) -> Result<()> {
    // Next to the release, not in it. Nothing of it can be published, and the hard links stay on one file system.
    let beside = std::path::absolute(root)?;
    let scratch =
        tempfile::Builder::new().prefix(".kob-replay-").tempdir_in(beside.parent().context("the release needs a parent")?)?;
    let mut copy = cfg.clone();
    copy.data_dir = scratch.path().to_owned();
    copy.records.dir = None;
    fs::create_dir(copy.records_dir())?;
    // Use the staged immutable files. No writes or writer locks in the original records directory.
    for p in recordlog::segment_paths(&root.join("records"))? {
        fs::hard_link(&p, copy.records_dir().join(p.file_name().context("segment name")?))?;
    }
    let report = crate::indexer::replay_from_log(&copy)?;
    ensure!(report.skipped.is_empty() && report.dropped.dropped() == 0, "incomplete log replay");
    let src = db::open_reader(&root.join(DB), &cfg.network)?;
    let dst = db::open_reader(&copy.db_path(), &cfg.network)?;
    for c in [&src, &dst] {
        // The sorts below are of whole tables. They go to disk, not to memory.
        c.pragma_update(None, "temp_store", "FILE")?;
    }
    // Without `listed` and its reason: they follow the rules, the registry and the fetched declarations of the time.
    compare(
        &src,
        &dst,
        "orders",
        "SELECT o.covenant_id, t.h template_hash, o.contract, o.genesis_state, o.genesis_txid, o.genesis_out, o.genesis_daa,
                o.price, o.scale, o.initial_amount, o.min_fill, o.tip, o.tif, o.expiry_daa, o.in_book, m.h maker, k.h token,
                o.family, o.side, p.h token_template, x.h ext, q.h quote, o.active_from, o.deadline, o.budget_rate, o.reserve, o.parent, o.origin
         FROM orders o LEFT JOIN ids t ON t.id=o.template_id LEFT JOIN ids m ON m.id=o.maker_id
         LEFT JOIN ids k ON k.id=o.token_id LEFT JOIN ids p ON p.id=o.token_tpl_id LEFT JOIN ids x ON x.id=o.ext_id
         LEFT JOIN ids q ON q.id=o.quote_id ORDER BY o.covenant_id",
    )?;
    compare(
        &src,
        &dst,
        "order_state",
        "SELECT o.covenant_id, s.status, s.filled_amount, s.remaining_amount, s.amount_exact,
                s.cur_txid, s.cur_idx, s.cur_value, s.state_known, s.last_daa
         FROM order_state s JOIN orders o ON o.id=s.order_id ORDER BY o.covenant_id",
    )?;
    compare(
        &src,
        &dst,
        "order_utxos",
        "SELECT u.txid, u.idx, o.covenant_id, u.value, u.spk, u.state, u.created_daa,
                u.spent_block IS NULL, u.spent_txid, u.spent_entry, u.spent_amount
         FROM order_utxos u JOIN orders o ON o.id=u.order_id ORDER BY u.txid,u.idx",
    )?;
    compare(
        &src,
        &dst,
        "order_events",
        "SELECT o.covenant_id, e.txid, e.daa, e.ts, e.kind, e.side, e.amount, e.price,
                e.payout, e.closes, e.fee, e.priced
         FROM order_events e JOIN orders o ON o.id=e.order_id ORDER BY 1,2,3,4,5,6,7,8,9,10,11,12",
    )?;
    compare(
        &src,
        &dst,
        "pair_fills",
        "SELECT o.covenant_id, f.txid, f.daa, f.ts, a.h base, b.h quote, f.side, f.amount_a, f.amount_b, f.price, f.a_scale, f.tip_kas,
                f.counterparty
         FROM pair_fills f JOIN orders o ON o.id=f.order_id LEFT JOIN ids a ON a.id=f.base_id LEFT JOIN ids b ON b.id=f.quote_id
         ORDER BY 1,2,3,4,5,6,7,8,9,10,11,12,13",
    )?;
    compare(
        &src,
        &dst,
        "token_holdings",
        "SELECT t.h txid, h.idx, i.h token, h.amount, h.value, h.state, h.role_code, h.created_daa, h.spent_block IS NULL,
                p.name program, h.family, o.h owner, h.owner_kind, s.h spent_txid
         FROM token_holdings h JOIN txs t ON t.id=h.tx_id JOIN ids i ON i.id=h.token_id
         LEFT JOIN programs p ON p.id=h.program_id LEFT JOIN ids o ON o.id=h.owner_id
         LEFT JOIN txs s ON s.id=h.spent_tx_id ORDER BY t.h,h.idx",
    )?;
    compare(
        &src,
        &dst,
        "token_utxos",
        "SELECT u.txid, u.idx, o.covenant_id, i.h token, u.amount, u.value, u.role, u.created_daa, u.spent_block IS NULL, u.spent_txid
         FROM token_utxos u JOIN orders o ON o.id=u.order_id LEFT JOIN ids i ON i.id=u.token_id ORDER BY u.txid,u.idx",
    )?;
    compare(
        &src,
        &dst,
        "token_events",
        "SELECT token_cov_id, tpl_hash, ext_commit, kind, txid, daa FROM token_events ORDER BY 1,2,3,4,5,6",
    )?;
    compare(
        &src,
        &dst,
        "kcc23_declarations",
        "SELECT covenant_id, preparation_txid, genesis_txid, genesis_daa FROM kcc23_declarations ORDER BY covenant_id",
    )?;
    Ok(())
}
