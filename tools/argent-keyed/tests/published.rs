use std::{collections::BTreeMap, path::PathBuf};

use argent::artifact::{Artifact, SilAbiArtifact, decode_runtime_state_script};
use argent_keyed::{APPS, read};
use argent_runtime::TxBuilder;
use kaspa_txscript::pay_to_script_hash_script;
use serde_json::Value;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

/// The lock KOB derives for a state, from the silverc artifact alone.
fn kob_script(actor: &str, state: &[u8]) -> (SilAbiArtifact, Vec<u8>) {
    let abi: SilAbiArtifact = read(&root().join(format!("contracts/artifacts/{actor}.json"))).unwrap();
    let compiled = &abi.contracts[actor].compiled;
    let (prefix, _, suffix) = compiled.script_parts(&compiled.bytecode).unwrap();
    let script = [prefix, state, suffix].concat();
    (abi, script)
}

#[test]
fn current_argent_derives_the_same_order_locks_as_kob() {
    let golden: Value = read(&root().join("crates/kob-protocol/vectors/golden.json")).unwrap();
    let mut checked = BTreeMap::new();
    for app in APPS.iter().filter(|app| app.name != "KOBToken") {
        let artifact: Artifact = read(&root().join(app.path())).unwrap();
        let builder = TxBuilder::new(&artifact).unwrap();
        for vector in golden["states"].as_array().unwrap() {
            let actor = vector["state"]["kind"].as_str().unwrap();
            if !artifact.argent.actors.contains_key(actor) {
                continue;
            }
            let encoded = unhex(vector["encoded"].as_str().unwrap());
            let (abi, script) = kob_script(actor, &encoded);
            let state = decode_runtime_state_script(&abi, &abi.contracts[actor].runtime_state, &encoded).unwrap();
            let lock = builder.script_public_key_for_actor(actor, state).unwrap();
            assert_eq!(lock, pay_to_script_hash_script(&script), "{}", vector["name"]);
            *checked.entry(actor.to_string()).or_insert(0) += 1;
        }
        for actor in artifact.argent.actors.keys() {
            assert!(checked.contains_key(actor), "no golden state for {actor}");
        }
    }
    assert_eq!(checked.len(), 11);
}

#[test]
fn a_changed_file_is_refused() {
    let text = std::fs::read_to_string(root().join(APPS[0].path())).unwrap();
    let mut artifact: Value = serde_json::from_str(&text).unwrap();
    let code = "/sil_abi/contracts/KobAsk/compiled/bytecode/700";
    let byte = artifact.pointer_mut(code).unwrap();
    *byte = (255 - byte.as_u64().unwrap()).into();
    let artifact: Artifact = serde_json::from_value(artifact).unwrap();
    assert!(TxBuilder::new(&artifact).is_err());
}
