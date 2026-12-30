use std::{collections::BTreeMap, fs, path::Path};

use argent::artifact::{Artifact, GeneratorArtifact, SilAbiArtifact, SilContractArtifact, TypeArtifact, to_pretty_json};

pub type Result<T> = std::result::Result<T, String>;

pub struct App {
    pub name: &'static str,
    source: &'static str,
    /// Actor to file name in contracts/artifacts, where they differ.
    renamed: &'static [(&'static str, &'static str)],
}

pub const APPS: [App; 3] = [
    App { name: "KOBOrders", source: "KOBOrders.ag", renamed: &[] },
    App { name: "KOBOrdersKron", source: "KOBOrdersKron.ag", renamed: &[] },
    App { name: "KOBToken", source: "kcc20_8x8.ag", renamed: &[("KCC20", "KCC20Ref_8x8")] },
];

pub fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

impl App {
    fn silverc(&self, actor: &str) -> String {
        let file = self.renamed.iter().find(|(from, _)| *from == actor).map_or(actor, |(_, to)| to);
        format!("contracts/artifacts/{file}.json")
    }

    pub fn path(&self) -> String {
        format!("contracts/argent/keyed/{}/artifact.json", self.name)
    }

    /// Compiles the interface and replaces every generated contract by the silverc one, as tools/sil2argent does.
    pub fn build(&self, root: &Path, scratch: &Path) -> Result<Artifact> {
        let source = root.join("contracts/argent").join(self.source);
        let mut art = argent::build_file(&source, scratch.join(self.name)).map_err(|e| e.to_string())?;
        let published: serde_json::Value = read(&root.join(format!("contracts/argent/{}/artifact.json", self.name)))?;
        let plan = &art.argent.template_plan;
        if !plan.witness_recipes.is_empty() || !plan.runtime_states.is_empty() || !art.dependencies.is_empty() {
            return Err(format!("{}: the interface has compiler-owned routes or dependencies", self.name));
        }

        art.modules.clear();
        for (actor, declared) in &art.argent.actors {
            if declared.entries.values().any(|e| !e.hidden_params.is_empty() || !e.observes.is_empty() || !e.spawns.is_empty()) {
                return Err(format!("{actor}: the interface has hidden parameters, observes or spawns"));
            }
            let label = self.silverc(actor);
            let abi: SilAbiArtifact = read(&root.join(&label))?;
            abi.check_consistency().map_err(|e| format!("{label}: {e}"))?;
            let contract = abi.contracts.get(actor).ok_or_else(|| format!("{label} has no contract `{actor}`"))?;
            let skeleton = &art.sil_abi.contracts[actor];
            if layout(contract) != layout(skeleton) || entries(contract) != entries(skeleton) {
                return Err(format!("{actor}: the interface does not match {label}"));
            }
            for (name, fields) in &abi.structs {
                if art.sil_abi.structs.entry(name.clone()).or_insert_with(|| fields.clone()) != fields {
                    return Err(format!("struct `{name}` differs from {label}"));
                }
            }

            let hash = contract.compiled.template_hash;
            let templates = &mut art.argent.template_plan.templates;
            let receipt = templates.values_mut().find(|t| t.actor == *actor).ok_or_else(|| format!("no template of `{actor}`"))?;
            let (prefix, _, suffix) =
                contract.compiled.script_parts(&contract.compiled.bytecode).ok_or_else(|| format!("{label}: state span"))?;
            receipt.sil_template_hash = hash;
            receipt.actor_type_handle.template.prefix = prefix.to_vec();
            receipt.actor_type_handle.template.suffix = suffix.to_vec();
            receipt.actor_type_handle.template.hash = hash;
            if published_handle(&published, actor) != Some(hash) {
                return Err(format!("{actor}: the handle differs from contracts/argent/{}", self.name));
            }

            art.sil_abi.compiler_version = abi.compiler_version.clone();
            art.sil_abi.contracts.insert(actor.clone(), contract.clone());
            art.modules.push(label);
        }
        art.argent.interfaces.exports = art.compute_exported_actor_interfaces().map_err(|e| e.to_string())?;
        art.generator = GeneratorArtifact { name: "argentc+kob-argent-keyed".into(), version: env!("CARGO_PKG_VERSION").into() };
        art.root.clear();
        art.id = art.computed_id_hex().map_err(|e| e.to_string())?;
        art.check_consistency().map_err(|e| format!("{}: {e}", self.name))?;
        Ok(art)
    }
}

pub fn render(art: &Artifact) -> Result<String> {
    to_pretty_json(art).map(|json| json + "\n").map_err(|e| e.to_string())
}

fn layout(contract: &SilContractArtifact) -> Vec<(&str, &TypeArtifact)> {
    contract.runtime_state.fields.iter().map(|f| (f.name.as_str(), &f.ty)).collect()
}

fn entries(contract: &SilContractArtifact) -> BTreeMap<&str, (String, Vec<&TypeArtifact>)> {
    contract
        .entries
        .iter()
        .map(|(name, e)| (name.as_str(), (e.dispatch_tag.to_hex(), e.params.iter().map(|p| &p.ty).collect())))
        .collect()
}

fn published_handle(artifact: &serde_json::Value, actor: &str) -> Option<[u8; 32]> {
    let templates = artifact.pointer("/argent/template_plan/templates")?.as_array()?;
    let receipt = templates.iter().find(|t| t["actor"] == actor)?;
    serde_json::from_value(receipt.pointer("/actor_type_handle/template/hash")?.clone()).ok()
}
