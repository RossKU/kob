//! One output of a previous transaction, read from the fields its id commits to.
//!
//! A wallet signature binds of an input it does not sign only the outpoint. The UTXO entry at that
//! outpoint copies its amount, script public key and covenant id from the output that created it.
//! The version 1 transaction id commits to every one of them. So a party that holds the creating
//! transaction can recompute its id, compare it with the outpoint, and read the entry as a fact.
//!
//! # What the id binds
//!
//! The id is `kaspa_consensus_core::hashing::tx::id`, the function consensus names every
//! transaction with. For version 1 it commits to:
//! - the version, and each input's outpoint and sequence;
//! - each output's value, script public key and covenant binding;
//! - the lock time, the subnetwork id and the gas;
//! - the payload, through its digest.
//!
//! It leaves out signature scripts, sig-op counts, compute budgets and the storage mass, which
//! [`ProofTx`] does not carry either. It does not commit to the DAA score of the block that
//! accepted the transaction, so the entry's `block_daa_score` is not a fact here.
//!
//! # Input
//!
//! The previous transaction is a [`ProofTx`] with its whole payload. Only version 1 is read. A
//! version 0 id does not commit to covenant bindings, and every output that carries one was made
//! by a version 1 transaction.

use crate::kcc23::ProofTx;
use kaspa_consensus_core::hashing::tx::id as tx_id;

/// Why a previous transaction was not read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrevTxError {
    /// The JSON is not a [`ProofTx`].
    #[error("previous transaction: {0}")]
    Malformed(String),
    /// The transaction is not version 1.
    #[error("previous transaction of version {0}, 1 expected")]
    Version(u16),
    /// The transaction has no output at the index.
    #[error("previous transaction {txid} has {outputs} outputs, no output {index}")]
    NoOutput {
        /// The recomputed transaction id, in hex.
        txid: String,
        /// The number of outputs.
        outputs: usize,
        /// The index asked for.
        index: u32,
    },
}

/// Output `index` of a previous transaction, with the transaction's recomputed id.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrevOutput {
    /// The transaction id, recomputed from the fields.
    #[serde(with = "crate::json::field")]
    pub transaction_id: [u8; 32],
    /// Sompi.
    #[serde(with = "crate::json::field")]
    pub value: u64,
    /// Script public key as a UTXO entry holds it: the version in two big-endian bytes, then the
    /// script.
    #[serde(with = "crate::json::field")]
    pub script_public_key: Vec<u8>,
    /// The covenant id the output binds, or `None`.
    #[serde(with = "crate::json::field")]
    pub covenant_id: Option<[u8; 32]>,
}

/// The id of `prev`, computed by consensus's own hashing.
///
/// Only version 1 is accepted.
pub fn prev_tx_id(prev: &ProofTx) -> Result<[u8; 32], PrevTxError> {
    if prev.version != 1 {
        return Err(PrevTxError::Version(prev.version));
    }
    let tx = prev.to_tx().map_err(PrevTxError::Malformed)?;
    Ok(tx_id(&tx).as_bytes())
}

/// Output `index` of `prev`, with the recomputed id of `prev`.
///
/// The caller compares the id with the outpoint it holds. The entry at that outpoint then has
/// exactly this value, script public key and covenant id.
pub fn prev_output(prev: &ProofTx, index: u32) -> Result<PrevOutput, PrevTxError> {
    let transaction_id = prev_tx_id(prev)?;
    let output = prev.outputs.get(index as usize).ok_or_else(|| PrevTxError::NoOutput {
        txid: crate::json::to_hex(&transaction_id),
        outputs: prev.outputs.len(),
        index,
    })?;
    let spk = &output.script_public_key;
    let mut script_public_key = Vec::with_capacity(2 + spk.script.len());
    script_public_key.extend_from_slice(&spk.version.to_be_bytes());
    script_public_key.extend_from_slice(&spk.script);
    Ok(PrevOutput {
        transaction_id,
        value: output.value,
        script_public_key,
        covenant_id: output.covenant.as_ref().map(|c| c.covenant_id),
    })
}

/// [`prev_output`] of a JSON [`ProofTx`].
pub fn prev_output_json(prev: &str, index: u32) -> Result<PrevOutput, PrevTxError> {
    let prev: ProofTx = serde_json::from_str(prev).map_err(|e| PrevTxError::Malformed(e.to_string()))?;
    prev_output(&prev, index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{from_hex, to_hex};
    use crate::kcc23::{ProofCovenant, ProofInput, ProofOutput, ProofSpk};
    use kaspa_consensus_core::subnets::SubnetworkId;
    use kaspa_consensus_core::tx::{
        CovenantBinding, ScriptPublicKey, Transaction, TransactionInput, TransactionOutpoint, TransactionOutput,
    };
    use kaspa_consensus_core::Hash;
    use serde_json::Value;

    /// A named change of a value under test.
    type Edit<T> = Box<dyn Fn(&mut T)>;

    const PROOF_TN10: &str = include_str!("../../kobd/src/rpc/testdata/proof_tn10.json");
    const PROOF_MAINNET: &str = include_str!("../../kobd/src/rpc/testdata/proof_mainnet.json");
    const GENESIS_CHAIN: &str = include_str!("../../../web/src/testing/genesis-chain.json");
    const GOLDEN: &str = include_str!("../vectors/golden.json");

    fn hex32(v: &Value) -> [u8; 32] {
        crate::json::hex32(v.as_str().expect("hex string")).expect("32 bytes")
    }
    fn uint(v: &Value) -> u64 {
        match v {
            Value::Number(n) => n.as_u64().expect("unsigned"),
            Value::String(s) => s.parse().expect("decimal"),
            other => panic!("not an integer: {other}"),
        }
    }
    /// A script public key from its UTXO-entry form: two big-endian version bytes, then the script.
    fn spk_of(hex: &str) -> ProofSpk {
        let b = from_hex(hex).expect("hex");
        ProofSpk { version: u16::from_be_bytes([b[0], b[1]]), script: b[2..].to_vec() }
    }

    /// A transaction of a node's `Full` answer, with its node-reported id.
    fn node_tx(t: &Value) -> (ProofTx, [u8; 32]) {
        let proof = ProofTx {
            version: t["version"].as_u64().expect("version") as u16,
            inputs: t["inputs"]
                .as_array()
                .expect("inputs")
                .iter()
                .map(|i| ProofInput {
                    transaction_id: hex32(&i["previousOutpoint"]["transactionId"]),
                    index: i["previousOutpoint"]["index"].as_u64().expect("index") as u32,
                    sequence: uint(&i["sequence"]),
                })
                .collect(),
            outputs: t["outputs"]
                .as_array()
                .expect("outputs")
                .iter()
                .map(|o| ProofOutput {
                    value: uint(&o["value"]),
                    script_public_key: spk_of(o["scriptPublicKey"].as_str().expect("spk")),
                    covenant: match &o["covenant"] {
                        Value::Null => None,
                        c => Some(ProofCovenant {
                            authorizing_input: c["authorizingInput"].as_u64().expect("authorizing input") as u16,
                            covenant_id: hex32(&c["covenantId"]),
                        }),
                    },
                })
                .collect(),
            lock_time: uint(&t["lockTime"]),
            subnetwork_id: from_hex(t["subnetworkId"].as_str().expect("subnetwork")).expect("hex"),
            gas: uint(&t["gas"]),
            payload: from_hex(t["payload"].as_str().expect("payload")).expect("hex"),
        };
        (proof, hex32(&t["verboseData"]["transactionId"]))
    }

    fn node_txs(text: &str) -> Vec<Value> {
        let v: Value = serde_json::from_str(text).expect("json");
        v["vspc"]["chainBlockAcceptedTransactions"]
            .as_array()
            .expect("blocks")
            .iter()
            .flat_map(|b| b["acceptedTransactions"].as_array().expect("transactions").clone())
            .collect()
    }

    /// A version 1 transaction of TN10 with inputs and a covenant output, and its id.
    fn covenant_tx() -> (ProofTx, [u8; 32]) {
        node_txs(PROOF_TN10)
            .iter()
            .map(node_tx)
            .find(|(p, _)| p.version == 1 && !p.inputs.is_empty() && p.outputs.iter().any(|o| o.covenant.is_some()))
            .expect("a TN10 covenant transaction")
    }

    #[test]
    fn node_ids_of_every_recorded_transaction() {
        let mut checked = 0;
        let mut covenant_outputs = 0;
        for text in [PROOF_TN10, PROOF_MAINNET] {
            for t in node_txs(text) {
                let (proof, id) = node_tx(&t);
                if proof.version != 1 {
                    // read by consensus's id alone: the fields are right, the version is refused
                    assert_eq!(tx_id(&proof.to_tx().expect("tx")).as_bytes(), id);
                    assert_eq!(prev_output(&proof, 0), Err(PrevTxError::Version(proof.version)));
                    continue;
                }
                for (index, output) in proof.outputs.iter().enumerate() {
                    let o = prev_output(&proof, index as u32).expect("read");
                    assert_eq!(o.transaction_id, id, "{}", to_hex(&id));
                    assert_eq!(o.value, output.value);
                    let want = t["outputs"][index]["scriptPublicKey"].as_str().expect("spk");
                    assert_eq!(to_hex(&o.script_public_key), want);
                    let cov = t["outputs"][index]["covenant"]["covenantId"].as_str().map(|s| crate::json::hex32(s).expect("32 bytes"));
                    assert_eq!(o.covenant_id, cov);
                    covenant_outputs += usize::from(cov.is_some());
                }
                checked += 1;
            }
        }
        assert!(checked >= 40, "{checked} transactions");
        assert!(covenant_outputs >= 3, "{covenant_outputs} covenant outputs");
    }

    #[test]
    fn the_id_is_the_one_of_the_whole_transaction_with_its_signature_scripts() {
        for t in
            node_txs(PROOF_TN10).iter().filter(|t| t["version"] == 1 && !t["inputs"].as_array().expect("inputs").is_empty()).take(8)
        {
            let (proof, id) = node_tx(t);
            let mut whole = proof.to_tx().expect("tx");
            for (input, raw) in whole.inputs.iter_mut().zip(t["inputs"].as_array().expect("inputs")) {
                let sig = from_hex(raw["signatureScript"].as_str().expect("signature script")).expect("hex");
                let budget = raw["computeBudget"].as_u64().unwrap_or(0) as u16;
                *input = TransactionInput::new_with_compute_budget(input.previous_outpoint, sig, input.sequence, budget);
            }
            let whole = Transaction::new(
                whole.version,
                whole.inputs,
                whole.outputs,
                whole.lock_time,
                whole.subnetwork_id,
                whole.gas,
                whole.payload,
            );
            assert_eq!(tx_id(&whole).as_bytes(), id);
            assert_eq!(prev_tx_id(&proof).expect("id"), id);
        }
    }

    #[test]
    fn explorer_ids_of_the_recorded_geneses() {
        let v: Value = serde_json::from_str(GENESIS_CHAIN).expect("json");
        let mut checked = 0;
        for case in v["cases"].as_array().expect("cases") {
            let t = &case["explorerTx"];
            if t.is_null() {
                continue;
            }
            // The explorer gives no sequence, lock time or gas: these geneses use the defaults.
            let proof = ProofTx {
                version: t["version"].as_u64().expect("version") as u16,
                inputs: t["inputs"]
                    .as_array()
                    .expect("inputs")
                    .iter()
                    .map(|i| ProofInput {
                        transaction_id: hex32(&i["previous_outpoint_hash"]),
                        index: uint(&i["previous_outpoint_index"]) as u32,
                        sequence: 0,
                    })
                    .collect(),
                outputs: t["outputs"]
                    .as_array()
                    .expect("outputs")
                    .iter()
                    .map(|o| ProofOutput {
                        value: uint(&o["amount"]),
                        script_public_key: ProofSpk {
                            version: 0,
                            script: from_hex(o["script_public_key"].as_str().expect("spk")).expect("hex"),
                        },
                        covenant: match &o["covenant_id"] {
                            Value::Null => None,
                            c => Some(ProofCovenant {
                                authorizing_input: o["covenant_authorizing_input"].as_u64().expect("authorizing input") as u16,
                                covenant_id: hex32(c),
                            }),
                        },
                    })
                    .collect(),
                lock_time: 0,
                subnetwork_id: from_hex(t["subnetwork_id"].as_str().expect("subnetwork")).expect("hex"),
                gas: 0,
                payload: t["payload"].as_str().map(|p| from_hex(p).expect("hex")).unwrap_or_default(),
            };
            let id = hex32(&t["transaction_id"]);
            let genesis = prev_output(&proof, 0).expect("read");
            if case["name"] == "brw" {
                // The explorer's record of this genesis leaves out a field its id commits to. A
                // record short of a field gives another id, so it is refused, never read.
                assert_ne!(genesis.transaction_id, id);
                continue;
            }
            assert_eq!(genesis.transaction_id, id, "{}", case["name"]);
            assert_eq!(genesis.covenant_id, Some(hex32(&case["covenantId"])), "{}", case["name"]);
            checked += 1;
        }
        assert_eq!(checked, 6, "{checked} geneses");
    }

    /// The JSON of a transaction of `kob-protocol` (`TxJson`) in the fields its id commits to.
    fn proof_of_tx_json(tx: &Value) -> ProofTx {
        ProofTx {
            version: tx["version"].as_u64().expect("version") as u16,
            inputs: tx["inputs"]
                .as_array()
                .expect("inputs")
                .iter()
                .map(|i| ProofInput {
                    transaction_id: hex32(&i["transactionId"]),
                    index: i["index"].as_u64().expect("index") as u32,
                    sequence: uint(&i["sequence"]),
                })
                .collect(),
            outputs: tx["outputs"]
                .as_array()
                .expect("outputs")
                .iter()
                .map(|o| ProofOutput {
                    value: uint(&o["value"]),
                    script_public_key: spk_of(o["scriptPublicKey"].as_str().expect("spk")),
                    covenant: match &o["covenant"] {
                        Value::Null => None,
                        c => Some(ProofCovenant {
                            authorizing_input: c["authorizingInput"].as_u64().expect("authorizing input") as u16,
                            covenant_id: hex32(&c["covenantId"]),
                        }),
                    },
                })
                .collect(),
            lock_time: uint(&tx["lockTime"]),
            subnetwork_id: from_hex(tx["subnetworkId"].as_str().expect("subnetwork")).expect("hex"),
            gas: uint(&tx["gas"]),
            payload: from_hex(tx["payload"].as_str().expect("payload")).expect("hex"),
        }
    }

    #[test]
    fn engine_ids_of_the_golden_transactions() {
        let v: Value = serde_json::from_str(GOLDEN).expect("json");
        let mut checked = 0;
        for g in v["transactions"].as_array().expect("transactions") {
            let tx = &g["signed"]["tx"];
            let proof = proof_of_tx_json(tx);
            assert_eq!(to_hex(&prev_tx_id(&proof).expect("id")), tx["id"].as_str().expect("id"), "{}", g["name"]);
            checked += 1;
        }
        assert!(checked > 100, "{checked} golden transactions");
    }

    #[test]
    fn every_field_under_the_id_changes_it() {
        let (base, id) = covenant_tx();
        assert_eq!(prev_tx_id(&base).expect("id"), id);
        let out = base.outputs.iter().position(|o| o.covenant.is_some()).expect("a covenant output");
        let flips: Vec<(&str, Edit<ProofTx>)> = vec![
            ("output value", Box::new(move |p| p.outputs[out].value += 1)),
            ("output script", Box::new(move |p| p.outputs[out].script_public_key.script[3] ^= 1)),
            ("output script version", Box::new(move |p| p.outputs[out].script_public_key.version += 1)),
            ("covenant id", Box::new(move |p| p.outputs[out].covenant.as_mut().expect("binding").covenant_id[0] ^= 1)),
            ("authorizing input", Box::new(move |p| p.outputs[out].covenant.as_mut().expect("binding").authorizing_input += 1)),
            ("covenant binding dropped", Box::new(move |p| p.outputs[out].covenant = None)),
            (
                "covenant binding added",
                Box::new(|p| {
                    let plain = p.outputs.iter().position(|o| o.covenant.is_none()).expect("a plain output");
                    p.outputs[plain].covenant = Some(ProofCovenant { authorizing_input: 0, covenant_id: [7; 32] });
                }),
            ),
            (
                "output dropped",
                Box::new(|p| {
                    p.outputs.pop();
                }),
            ),
            ("input transaction id", Box::new(|p| p.inputs[0].transaction_id[31] ^= 1)),
            ("input index", Box::new(|p| p.inputs[0].index += 1)),
            ("input sequence", Box::new(|p| p.inputs[0].sequence += 1)),
            ("lock time", Box::new(|p| p.lock_time += 1)),
            ("subnetwork", Box::new(|p| p.subnetwork_id[19] ^= 1)),
            ("gas", Box::new(|p| p.gas += 1)),
            ("payload byte added", Box::new(|p| p.payload.push(0))),
        ];
        for (name, flip) in flips {
            let mut p = base.clone();
            flip(&mut p);
            assert_ne!(prev_tx_id(&p).expect("id"), id, "{name}");
        }
        // A payload changes the id byte for byte, not only by its length.
        let mut a = base.clone();
        a.payload = vec![1, 2, 3];
        let mut b = base.clone();
        b.payload = vec![1, 2, 4];
        assert_ne!(prev_tx_id(&a).expect("id"), prev_tx_id(&b).expect("id"));
    }

    #[test]
    fn signature_scripts_and_compute_budgets_leave_the_id_unchanged() {
        let (base, id) = covenant_tx();
        let tx = base.to_tx().expect("tx");
        let inputs = tx
            .inputs
            .iter()
            .map(|i| TransactionInput::new_with_compute_budget(i.previous_outpoint, vec![0x51; 40], i.sequence, 77))
            .collect();
        let signed =
            Transaction::new(tx.version, inputs, tx.outputs.clone(), tx.lock_time, tx.subnetwork_id, tx.gas, tx.payload.clone());
        assert_eq!(tx_id(&signed).as_bytes(), id);
    }

    #[test]
    fn the_output_read_is_the_one_at_the_index() {
        let (base, id) = covenant_tx();
        let out = base.outputs.iter().position(|o| o.covenant.is_some()).expect("a covenant output");
        let o = prev_output(&base, out as u32).expect("read");
        assert_eq!(o.transaction_id, id);
        assert_eq!(o.value, base.outputs[out].value);
        assert_eq!(o.covenant_id, Some(base.outputs[out].covenant.as_ref().expect("binding").covenant_id));
        assert_eq!(&o.script_public_key[..2], &base.outputs[out].script_public_key.version.to_be_bytes());
        assert_eq!(&o.script_public_key[2..], &base.outputs[out].script_public_key.script[..]);
        // the JSON form a caller sees
        let json: Value = serde_json::to_value(&o).expect("json");
        assert_eq!(json["transactionId"], to_hex(&id));
        assert_eq!(json["value"], base.outputs[out].value.to_string());
        assert_eq!(json["covenantId"], to_hex(&base.outputs[out].covenant.as_ref().expect("binding").covenant_id));
        let plain = base.outputs.iter().position(|o| o.covenant.is_none()).expect("a plain output");
        assert_eq!(serde_json::to_value(prev_output(&base, plain as u32).expect("read")).expect("json")["covenantId"], Value::Null);
    }

    #[test]
    fn a_missing_output_or_another_version_is_refused() {
        let (base, _) = covenant_tx();
        let n = base.outputs.len() as u32;
        assert!(matches!(prev_output(&base, n), Err(PrevTxError::NoOutput { index, .. }) if index == n));
        for version in [0, 2] {
            let mut p = base.clone();
            p.version = version;
            assert_eq!(prev_output(&p, 0), Err(PrevTxError::Version(version)));
        }
    }

    #[test]
    fn malformed_json_is_refused() {
        let (base, id) = covenant_tx();
        let good = serde_json::to_value(&base).expect("json");
        assert_eq!(prev_output_json(&good.to_string(), 0).expect("read").transaction_id, id);
        let edits: Vec<(&str, Edit<Value>)> = vec![
            ("not an object", Box::new(|v| *v = Value::from(3))),
            ("unknown field", Box::new(|v| v["mass"] = Value::from(1))),
            (
                "missing payload",
                Box::new(|v| {
                    v.as_object_mut().expect("object").remove("payload");
                }),
            ),
            ("odd hex", Box::new(|v| v["payload"] = Value::from("abc"))),
            ("short transaction id", Box::new(|v| v["inputs"][0]["transactionId"] = Value::from("00"))),
            (
                "short covenant id",
                Box::new(|v| {
                    let out =
                        v["outputs"].as_array().expect("outputs").iter().position(|o| !o["covenant"].is_null()).expect("binding");
                    v["outputs"][out]["covenant"]["covenantId"] = Value::from("00");
                }),
            ),
            ("subnetwork of 19 bytes", Box::new(|v| v["subnetworkId"] = Value::from("00".repeat(19)))),
            ("negative value", Box::new(|v| v["outputs"][0]["value"] = Value::from(-1))),
            ("value over u64", Box::new(|v| v["outputs"][0]["value"] = Value::from("18446744073709551616"))),
            ("signature script", Box::new(|v| v["inputs"][0]["signatureScript"] = Value::from(""))),
        ];
        for (name, edit) in edits {
            let mut v = good.clone();
            edit(&mut v);
            assert!(matches!(prev_output_json(&v.to_string(), 0), Err(PrevTxError::Malformed(_))), "{name}");
        }
    }

    #[test]
    fn the_id_is_the_one_consensus_gives_a_built_transaction() {
        // a transaction built here, with every field set
        let tx = Transaction::new(
            1,
            vec![TransactionInput::new_with_compute_budget(TransactionOutpoint::new(Hash::from_bytes([3; 32]), 5), vec![1, 2], 9, 4)],
            vec![
                TransactionOutput::new(1_000, ScriptPublicKey::from_vec(0, vec![0x51])),
                TransactionOutput::with_covenant(
                    2_000,
                    ScriptPublicKey::from_vec(0, vec![0xaa, 0x20]),
                    Some(CovenantBinding::new(0, Hash::from_bytes([8; 32]))),
                ),
            ],
            12,
            SubnetworkId::from_bytes([0; 20]),
            0,
            vec![0xde, 0xad],
        );
        let proof = ProofTx::of(&tx);
        let o = prev_output(&proof, 1).expect("read");
        assert_eq!(o.transaction_id, tx.id().as_bytes());
        assert_eq!(o.covenant_id, Some([8; 32]));
        assert_eq!(o.script_public_key, vec![0, 0, 0xaa, 0x20]);
    }
}
