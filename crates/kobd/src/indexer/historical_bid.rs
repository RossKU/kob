//! Replay only. Before a163fa7, KobBid.fill had four arguments and a fixed refund slot.
//! Never add this template to the live extractor, order builders or matcher.

use super::db::{DbError, DbResult};
use super::record::{RecIn, TxRecord};
use crate::script::spk_bytes;
use kob_protocol::artifacts::TemplateId::KobBid;
use kob_protocol::payload::{self, Record, RecoveredOrder};
use kob_protocol::retired::{self, RetiredTemplate, Retirement};
use kob_protocol::state::AnyState;
use rusqlite::{params, Connection};
use std::borrow::Cow;

/// Dispatch tag of fill(nb, tokIn, t, form) in the RefundSlot retirement.
pub(super) const FILL: [u8; 4] = [0xda, 0xdd, 0x3d, 0xdb];

pub(super) fn template() -> &'static RetiredTemplate {
    retired::retired().iter().find(|t| t.kind == KobBid && t.retirement == Retirement::RefundSlot).expect("retired KobBid")
}

/// The compact ORDER already passed the payload decoder's family, numbers and delivery
/// checks. A plain bid has no custody. Verify its exact script and single-output genesis.
pub(super) fn recover(rec: &TxRecord, record: &Record) -> Option<RecoveredOrder> {
    let Record::Order { template: KobBid, output, state, custody: None, prefund: None, deadline, .. } = record else { return None };
    let spk = kob_protocol::tx::spk_to_string(&template().spk(state).ok()?);
    let tx = super::processor::tx_json(rec, Vec::new());
    let (covenant_id, value) = payload::verify_genesis(&tx, *output as usize, &spk).ok()?;
    Some(RecoveredOrder {
        transaction_id: tx.id,
        output: u32::from(*output),
        value,
        covenant_id,
        order: AnyState::decode(KobBid, state).ok()?,
        custody: None,
        prefund: None,
        deadline: *deadline,
    })
}

pub(super) fn is_fill(input: &RecIn) -> bool {
    input.reveal.as_ref().is_some_and(|r| r.template == KobBid && r.tag == FILL)
}

/// A partial bid keeps the old script. Only an accumulating bid changes its bought amount.
pub(super) fn continuation(before: Option<&AnyState>, n: i64, output: &[u8]) -> Option<AnyState> {
    let before = before?;
    let d = before.delivery()?;
    let after =
        if d.mode == kob_protocol::state::MODE_ACCUMULATE { before.with_bought(d.bought.checked_add(n)?)? } else { before.clone() };
    (spk_bytes(&template().spk(&after.encode()).ok()?) == output).then_some(after)
}

/// A signed snapshot must retain the original output, even for a fully filled bid.
/// Check the same binding when deriving rows from the log alone.
pub(crate) fn check(conn: &Connection, rec: &TxRecord) -> DbResult<()> {
    for input in rec.inputs.iter().filter(|input| is_fill(input)) {
        let r = input.reveal.as_ref().unwrap();
        let old = template();
        let spk = old.spk(&r.state).map_err(|e| DbError::Invalid(e.to_string()))?;
        let matches = conn
            .prepare_cached(
                "SELECT 1 FROM order_utxos u JOIN orders o ON o.id=u.order_id JOIN ids t ON t.id=o.template_id
                 WHERE u.txid=?1 AND u.idx=?2 AND o.covenant_id=?3 AND t.h=?4 AND u.spk=?5",
            )?
            .exists(params![&input.txid.0[..], input.index, input.cov.map(|h| h.0), &old.hash[..], spk_bytes(&spk)])?;
        if !matches {
            return Err(DbError::Invalid(format!("historical bid fill has no matching output in {}", rec.txid)));
        }
    }
    Ok(())
}

/// Project the old fill onto the processor's argument positions in memory only.
/// A partial fill may have no refund slot. The original record bytes stay untouched.
pub(super) fn for_replay<'a>(conn: &Connection, rec: &'a TxRecord) -> DbResult<Cow<'a, TxRecord>> {
    let mut tx = Cow::Borrowed(rec);
    for (i, input) in rec.inputs.iter().enumerate() {
        if is_fill(input) {
            if matches!(tx, Cow::Borrowed(_)) {
                check(conn, rec)?;
            }
            let r = tx.to_mut().inputs[i].reveal.as_mut().unwrap();
            r.tag = *kob_protocol::artifacts::template(KobBid).contract().entries["fill"].dispatch_tag.as_bytes();
            if let Some(slot) = rec.outputs.len().checked_sub(i + 1) {
                r.args.push((slot as i64).to_le_bytes().to_vec());
            }
        }
    }
    Ok(tx)
}
