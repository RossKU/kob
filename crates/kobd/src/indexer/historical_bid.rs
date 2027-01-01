//! Before a163fa7, KobBid.fill had four arguments and a fixed refund slot. Only a replay reads its placements and fills.
//! Never add this template to the live extractor, order builders or matcher.

use super::db::DbResult;
use super::record::{RecIn, TxRecord};
use crate::hex::Hash32;
use crate::model;
use crate::script::spk_bytes;
use kob_protocol::artifacts::TemplateId::KobBid;
use kob_protocol::payload::{self, Record, RecoveredOrder};
use kob_protocol::retired::{self, RetiredTemplate, Retirement};
use kob_protocol::state::AnyState;
use rusqlite::Connection;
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

/// Whether a reveal under the retired hash calls one of its entries.
///
/// `cancel` and `refund` have today's tags and arguments. Only `fill` differs. The covenant reads `t` and `form` only in
/// some modes, so what a fill pushed there is no reason to drop it.
pub(super) fn is_call(state: &[u8], tag: [u8; 4], args: &[Vec<u8>]) -> bool {
    let fill = tag == FILL && args.len() == 4 && matches!(model::nb(&args[0]), Some(model::Nb::Fill(_)));
    (fill || matches!(model::entry_name(KobBid, tag), Some("cancel" | "refund"))) && AnyState::decode(KobBid, state).is_ok()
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

/// Whether the store holds the order `cov` as a bid of this template.
pub(super) fn holds(conn: &Connection, cov: &Hash32) -> DbResult<bool> {
    let sql = "SELECT 1 FROM orders WHERE covenant_id = ?1 AND template_id = (SELECT id FROM ids WHERE h = ?2)";
    Ok(conn.prepare_cached(sql)?.exists([&cov.0[..], &template().hash[..]])?)
}

/// `rec` with output `j` under today's template, where it continues a bid of this one ([`holds`]) by an amend, a sweep or a
/// claim.
///
/// The maker's `cancel` that continues a bid is checked by the script of the new state. That state has one script under each
/// template, so what today's checks say of the one holds for the other. In memory only: the store keeps the output as it was.
/// A bid of today's template that its maker moves under this one is not continued: no build fills it there.
pub(super) fn continued<'a>(
    rec: &'a TxRecord,
    j: usize,
    spent: usize,
    before: Option<&AnyState>,
    records: &[Record],
) -> Cow<'a, TxRecord> {
    let amended = records.iter().find_map(|r| match r {
        Record::Amend { output, input, template: KobBid, state, .. } if (usize::from(*output), usize::from(*input)) == (j, spent) => {
            AnyState::decode(KobBid, state).ok()
        }
        _ => None,
    });
    let claimed = before.and_then(|b| b.with_bought(0));
    for state in [amended, before.cloned(), claimed].into_iter().flatten().filter(|s| s.template_id() == KobBid) {
        if template().spk(&state.encode()).is_ok_and(|spk| spk_bytes(&spk) == rec.outputs[j].spk) {
            let mut tx = rec.clone();
            tx.outputs[j].spk = spk_bytes(&state.spk());
            return Cow::Owned(tx);
        }
    }
    Cow::Borrowed(rec)
}

/// The bids of this template that the store holds open.
///
/// A log holds no cancel or refund of a bid its store did not track, so a replay that rebuilds such a bid cannot end it.
pub(super) fn open_bids(conn: &Connection) -> DbResult<u64> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM order_state s CROSS JOIN orders o ON o.id = s.order_id \
         WHERE s.status IN ('open', 'partial') AND o.template_id = (SELECT id FROM ids WHERE h = ?1)",
        [&template().hash[..]],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

/// Project the old fill onto the processor's argument positions in memory only.
/// A partial fill may have no refund slot. The original record bytes stay untouched.
///
/// The store need not hold the spent bid. The extractor also records the fill of a bid it never saw placed, as trigger
/// evidence, after it checked the script against the spent output. Such a fill must not end the replay.
pub(super) fn for_replay(rec: &TxRecord) -> Cow<'_, TxRecord> {
    let mut tx = Cow::Borrowed(rec);
    for (i, _) in rec.inputs.iter().enumerate().filter(|(_, input)| is_fill(input)) {
        let Some(r) = tx.to_mut().inputs[i].reveal.as_mut() else { continue };
        r.tag = *kob_protocol::artifacts::template(KobBid).contract().entries["fill"].dispatch_tag.as_bytes();
        if let Some(slot) = rec.outputs.len().checked_sub(i + 1) {
            r.args.push((slot as i64).to_le_bytes().to_vec());
        }
    }
    tx
}
