//! Token families behind one abstraction.
//!
//! The planner is family-agnostic. It works on normalised candidates (quotes, base units, classes)
//! and on the per-transaction token limits that the program of a family imposes. A family adapter
//! supplies those limits and lowers a [`Plan`](super::planner::Plan) to a transaction with the
//! builders of that family.
//!
//! - **KCC-20** (`kob_protocol::build`): the slot limits of the pinned program (3/3 reference,
//!   which is the program KOB issues, and P2; the 4/5, 8/8 and 16/16 prototypes), and the
//!   covenants' `MAX_TOK_IN = 8`. A book that needs more custodies than the slots hold is cleared
//!   over several chained transactions of the tick (`super::engine`).
//! - **KRON** (`contracts/adapters/kron`): 4 token inputs and 5 outputs, every output amount at
//!   most 1e9 (`kob_protocol::registry::KRON_MAX_OUTPUT_AMOUNT`), and no extension commitment. The
//!   matcher plans KRON books with the same planner, enforcing the limits below, and lowers them
//!   with the KRON builders through [`KronAdapter`].

use kob_protocol::artifacts::token_template_by_hash;
use kob_protocol::tx::BuiltTx;

use super::lower::LowerCtx;
use super::planner::Plan;

pub use kob_protocol::registry::Family;

/// Default family of a listed order, used when the JSON field is omitted.
pub fn default_family() -> Family {
    Family::Kcc20
}

/// Per-transaction limits of one token program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenLimits {
    /// Token inputs per transaction, leader included, already capped by the limit of the orders.
    pub max_in: usize,
    /// Token outputs per transaction.
    pub max_out: usize,
    /// Largest amount a single token output may carry (KRON: 1e9).
    pub max_output_amount: Option<i64>,
}

/// KRON token program slots (inputs, outputs) (`contracts/orders/kron/README.md`).
pub const KRON_SLOTS: (usize, usize) = (4, 5);
/// Token inputs a KRON order accepts in one transaction.
pub const KRON_MAX_TOK_IN: usize = 4;

/// Limits of the token program with template hash `tpl` in `family`. None: not a supported program.
///
/// The limits are the slots of the program profile (`kob_protocol::profile`), the inputs capped by
/// the order templates of the family (`Family::max_tok_in`), and the output amount bound of the
/// family (KRON: 1e9).
pub fn token_limits(family: Family, tpl: &[u8; 32]) -> Option<TokenLimits> {
    let t = token_template_by_hash(tpl).filter(|t| t.family == family)?;
    Some(TokenLimits {
        max_in: t.slots.0.min(family.max_tok_in()),
        max_out: t.slots.1,
        max_output_amount: kob_protocol::profile::codec(family).max_output_amount,
    })
}

/// A lowered plan: the builder request (for logs and dry runs) and the unsigned transaction.
#[derive(Clone, Debug)]
pub struct Lowered {
    /// The family's builder request as JSON (KCC-20: a `kob_protocol::build::Action`).
    pub request: serde_json::Value,
    /// The unsigned transaction.
    pub built: BuiltTx,
    /// KAS on the operator's own token inputs. 0 means the matcher trades no tokens of its own.
    pub operator_token_kas_in: u64,
    /// KAS on the operator's own token outputs (the net tokens it receives), as the built transaction has them.
    pub operator_token_kas_out: u64,
}

/// Lowers plans of one family to unsigned transactions with that family's own builders.
pub trait FamilyAdapter: Send + Sync {
    /// The family this adapter lowers.
    fn family(&self) -> Family;
    /// Lowers `plan` to an unsigned transaction with the builders of the family.
    fn lower(&self, plan: &Plan, cx: &LowerCtx) -> Result<Lowered, String>;
}

/// Lowers a plan with the `kob_protocol::build` batch builder.
///
/// The builders follow the token program of each leg, so one lowering serves both families. What
/// differs is enforced there: the slot limits, the KRON output amount range, and the address
/// presence authorisation of key-owned KRON tokens (the funding input of the operator is the P2PK
/// input that authorises its own tokens).
fn lower_with(plan: &Plan, cx: &LowerCtx, family: Family) -> Result<Lowered, String> {
    // A global batch may trade both families. The adapter of its first book lowers it, because the
    // builders follow the token program of every leg. The engine only plans families it has
    // adapters for.
    if plan.book.family != family {
        return Err(format!("a plan led by a {} book reached the {} adapter", plan.book.family.as_str(), family.as_str()));
    }
    let batch = super::lower::lower_batch(plan, cx)?;
    let action = kob_protocol::build::Action::Batch(batch);
    let floor = &cx.budget_floor;
    let budgets = move |role: &str| super::lower::budgets(role).map(|b| floor.get(role).map_or(b, |m| b.max(*m)));
    let built = kob_protocol::build::build_with(&action, &budgets).map_err(|e| e.to_string())?;
    // the operator's own token KAS as the signed transaction has it, not as the plan predicts it (R9FD2-2)
    let kob_protocol::build::Action::Batch(batch) = &action else { unreachable!("built from a batch") };
    let (kin, kout) = super::lower::operator_token_kas_built(batch, &built);
    Ok(Lowered {
        request: serde_json::to_value(&action).map_err(|e| e.to_string())?,
        built,
        operator_token_kas_in: kin,
        operator_token_kas_out: kout,
    })
}

/// The KCC-20 adapter (`kob_protocol::build`).
pub struct Kcc20Adapter;

impl FamilyAdapter for Kcc20Adapter {
    fn family(&self) -> Family {
        Family::Kcc20
    }
    fn lower(&self, plan: &Plan, cx: &LowerCtx) -> Result<Lowered, String> {
        lower_with(plan, cx, Family::Kcc20)
    }
}

/// The KRON adapter (`kob_protocol::build`, the KRON order kinds and token programs).
pub struct KronAdapter;

impl FamilyAdapter for KronAdapter {
    fn family(&self) -> Family {
        Family::Kron
    }
    fn lower(&self, plan: &Plan, cx: &LowerCtx) -> Result<Lowered, String> {
        lower_with(plan, cx, Family::Kron)
    }
}

/// Registered family adapters (both families in this build).
pub struct Families {
    adapters: Vec<Box<dyn FamilyAdapter>>,
}

impl Default for Families {
    fn default() -> Self {
        Families { adapters: vec![Box::new(Kcc20Adapter), Box::new(KronAdapter)] }
    }
}

impl Families {
    /// Registers an adapter, replacing one of the same family.
    pub fn register(&mut self, a: Box<dyn FamilyAdapter>) {
        self.adapters.retain(|x| x.family() != a.family());
        self.adapters.push(a);
    }
    /// The adapter of family `f`, if one is registered.
    pub fn get(&self, f: Family) -> Option<&dyn FamilyAdapter> {
        self.adapters.iter().find(|a| a.family() == f).map(|a| a.as_ref())
    }
    /// Whether an adapter of family `f` is registered.
    pub fn supports(&self, f: Family) -> bool {
        self.get(f).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kob_protocol::artifacts::{template, TemplateId};

    #[test]
    fn limits_follow_the_programs() {
        let l = |id: TemplateId| token_limits(Family::Kcc20, &template(id).hash).unwrap();
        assert_eq!((l(TemplateId::Kcc20Ref).max_in, l(TemplateId::Kcc20Ref).max_out), (3, 3));
        assert_eq!((l(TemplateId::Kcc20Ref4x5).max_in, l(TemplateId::Kcc20Ref4x5).max_out), (4, 5));
        assert_eq!((l(TemplateId::Kcc20Ref8x8).max_in, l(TemplateId::Kcc20Ref8x8).max_out), (8, 8));
        // 16/16 is capped by the orders' MAX_TOK_IN.
        assert_eq!((l(TemplateId::Kcc20Ref16x16).max_in, l(TemplateId::Kcc20Ref16x16).max_out), (8, 16));
        assert!(token_limits(Family::Kcc20, &template(TemplateId::KobAsk).hash).is_none());
        for id in [TemplateId::KronToken2433, TemplateId::KronToken2732] {
            let k = token_limits(Family::Kron, &kob_protocol::artifacts::token_template(id).hash).unwrap();
            assert_eq!((k.max_in, k.max_out, k.max_output_amount), (4, 5, Some(1_000_000_000)));
            assert!(token_limits(Family::Kcc20, &kob_protocol::artifacts::token_template(id).hash).is_none());
        }
        assert!(token_limits(Family::Kron, &[0; 32]).is_none());
        assert!(Families::default().supports(Family::Kcc20));
        assert!(Families::default().supports(Family::Kron));
    }
}
