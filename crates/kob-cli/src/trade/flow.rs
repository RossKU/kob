//! The common tail of every trading command.
//!
//! It shows the plan, which is the findings, what the order is and the decoded transaction. It
//! stops on `--dry-run`, asks for confirmation or takes `--yes`, signs with the wallet key,
//! validates in the script engine, submits, and reports.

use kob_protocol::json::to_hex;
use kob_protocol::tx::BuiltTx;
use serde_json::{json, Value};

use super::opts::{confirm, would_ask, Common};
use super::plan::{Issue, Severity};
use super::show::{self, Units};
use crate::common::{sign_validate_send, Signer};

/// A planned action ready to show.
pub struct Ready {
    /// What the action is, such as `place limit sell` or `cancel ...`.
    pub title: String,
    /// The plan lines, already formatted.
    pub lines: Vec<String>,
    /// Findings.
    pub issues: Vec<Issue>,
    /// The transaction.
    pub built: BuiltTx,
    /// File name under `--out-dir`.
    pub file: String,
    /// Extra JSON of the plan.
    pub json: Value,
}

fn sev(s: Severity) -> &'static str {
    match s {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Info => "info",
    }
}

/// Prints the findings to stderr and returns whether one of them is an error.
pub fn print_issues(issues: &[Issue], json: bool) -> bool {
    if !json {
        for i in issues {
            eprintln!("{}: {} [{}]", sev(i.severity), i.message, i.code);
        }
    }
    issues.iter().any(|i| i.severity == Severity::Error)
}

/// The findings as JSON.
pub fn issues_json(issues: &[Issue]) -> Value {
    json!(issues.iter().map(|i| json!({"code": i.code, "severity": sev(i.severity), "message": i.message})).collect::<Vec<_>>())
}

/// Checks that the node a signing command plans from runs the network the command names.
///
/// It runs before anything is read from the node for a plan. A node of another network has
/// another UTXO set, so a planning error such as "not enough KAS" would hide the cause. [`finish`]
/// checks again right before anything is shown as a plan of that network or signed.
pub fn check_network_first(c: &Common) -> Result<(), String> {
    crate::wrpc::check_node_network(c.need_node()?, &c.network, crate::common::NODE_TIMEOUT)
}

/// The node's fee estimate (`getFeeEstimate`, one request per node of the command), or none.
pub fn read_estimate(c: &Common) -> Option<Value> {
    c.need_node().ok().and_then(crate::congestion::answer)
}

/// The priority-bucket rate of a fee estimate, sompi per gram, rounded up (none: no usable
/// estimate).
pub fn priority_rate(estimate: Option<&Value>) -> Option<u64> {
    estimate.and_then(|a| kob_protocol::fee_estimate::FeeEstimate::parse(a).ok()).map(|e| e.priority.ceil() as u64)
}

/// Shows the plan, confirms, signs and submits, and returns the process exit code.
pub fn finish(c: &Common, signer: &Signer, r: Ready, units: &Units, argv_hint: &str) -> i32 {
    finish_with(c, signer, r, units, argv_hint, None)
}

/// [`finish`] with the node's fee estimate the command read already while planning (`Some`; its
/// inner `None`: the node gave none). With `None` it is read here.
pub fn finish_with(c: &Common, signer: &Signer, mut r: Ready, units: &Units, argv_hint: &str, read: Option<Option<Value>>) -> i32 {
    // The plan was read from this node, so it must run the network the command names before
    // anything is shown as a plan of that network or signed.
    if let Err(e) = c.need_node().and_then(|n| crate::wrpc::check_node_network(n, &c.network, crate::common::NODE_TIMEOUT)) {
        eprintln!("error: {e}");
        return 1;
    }
    // With contended blocks and no --fee-rate or --priority-fee, one line goes to stderr, never
    // into the --json document. The fee stays the relay minimum.
    // One estimate serves the note, the fee ceiling and the refund tip of an IOC / FOK order.
    let estimate = read.unwrap_or_else(|| read_estimate(c));
    if let Some(n) = crate::congestion::note_from(estimate.as_ref(), c.fee_rate, c.priority_fee) {
        eprintln!("{n}");
    }
    // The fee ceiling: a plan that pays more than 4 times the estimate is an error, so nothing is signed.
    if let Some(m) = crate::feecap::Ceiling::from_answer(estimate.as_ref(), c.allow_high_fee).violation_of(&r.built) {
        r.issues.push(super::plan::error(crate::feecap::CODE, m));
    }
    // Token facts from a registry file replace the build's (its review status, decimals, class, genesis check): said on
    // every signing screen, and on mainnet signed only with --ack-registry-file.
    if let Some(f) = &c.registry {
        let name = crate::text::clean_long(&f.display().to_string(), 200);
        if c.network == "mainnet" && !c.ack_registry_file {
            r.issues.push(super::plan::error(
                "REGISTRY_FILE_UNACKNOWLEDGED",
                format!("token data from {name}, not the built-in registry: on mainnet pass --ack-registry-file to sign with it"),
            ));
        } else {
            r.issues.push(super::plan::issue(
                "REGISTRY_FILE",
                super::plan::Severity::Warning,
                format!("token data from {name}, not the built-in registry"),
            ));
        }
    }
    // A holdings list cut by its length (an outsider can lengthen it with dust): the plan used what was read, and says so (finding R9T-1).
    for (cov, why) in super::data::take_cut_lists() {
        r.issues.push(super::plan::issue(
            "TOKEN_LIST_INCOMPLETE",
            super::plan::Severity::Warning,
            format!(
                "your token UTXOs of {} were read only in part ({why}): the plan uses the ones read, each confirmed on the node",
                to_hex(&cov)
            ),
        ));
    }
    // The custody rules, checked on the transaction itself, independent of the builder.
    for m in show::custody_issues(&r.built) {
        r.issues.push(super::plan::error("CUSTODY_RULE", m));
    }
    let decoded = show::decode(&r.built, &signer.pubkey, units);
    let failed = print_issues(&r.issues, c.json);
    let new_ids: Vec<String> = r.built.covenants.iter().map(|x| to_hex(&x.covenant_id)).collect();
    // `result` is null until the transaction is submitted.
    let mut plan_json = json!({
        "action": r.title,
        "network": c.network,
        "plan": r.json,
        "issues": issues_json(&r.issues),
        "transaction": show::json_of(&decoded, &r.built),
        "new_covenant_ids": new_ids,
        "result": Value::Null,
    });
    // --json prints exactly one document on stdout, once the outcome is known. It is the plan,
    // with the result in it when the transaction was submitted. A person at a terminal who is
    // going to be asked reads the plan as text on stderr meanwhile.
    let print_json = |doc: &Value| println!("{}", crate::text::json(doc));
    let text_plan = |to_stderr: bool| {
        let mut out = vec![r.title.clone(), format!("  network: {}", c.network)];
        out.extend(r.lines.iter().map(|l| format!("  {l}")));
        out.extend(show::lines(&decoded, units, &r.built.tx.id));
        for l in out {
            if to_stderr {
                eprintln!("{l}");
            } else {
                println!("{l}");
            }
        }
    };
    if !c.json {
        text_plan(false);
    }
    if failed {
        if c.json {
            print_json(&plan_json);
        }
        eprintln!("error: the plan has errors: nothing signed");
        return 1;
    }
    if decoded.foreign_signatures > 0 {
        if c.json {
            print_json(&plan_json);
        }
        eprintln!("error: the transaction needs signatures of other keys: nothing signed");
        return 1;
    }
    if c.dry_run {
        if c.json {
            print_json(&plan_json);
        }
        eprintln!("dry run: nothing signed or submitted");
        return 0;
    }
    if c.json && would_ask(c.yes) {
        text_plan(true);
    }
    if let Err(e) = confirm(c, argv_hint) {
        if c.json {
            print_json(&plan_json);
        }
        eprintln!("{e}");
        return 1;
    }
    let node = match c.need_node() {
        Ok(n) => n.to_string(),
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    match sign_validate_send(&r.built, signer, c.out_dir.as_deref(), &r.file, plan_json.clone(), false, &node, &c.network) {
        Ok(sent) => {
            let out = json!({
                "status": "submitted",
                "txid": sent.txid,
                "fee": sent.fee.to_string(),
                "covenant_ids": new_ids,
                "file": sent.file.map(|p| p.display().to_string()),
                "engine_validated": true,
            });
            if c.json {
                plan_json["result"] = out;
                print_json(&plan_json);
            } else {
                println!("submitted: txid {}", sent.txid);
                for id in out["covenant_ids"].as_array().into_iter().flatten() {
                    println!("order covenant id: {}", id.as_str().unwrap_or(""));
                }
            }
            0
        }
        Err(e) => {
            if c.json {
                print_json(&plan_json);
            }
            eprintln!("error: {e}");
            1
        }
    }
}
