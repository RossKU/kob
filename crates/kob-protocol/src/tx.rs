//! Transaction model, the fee pass and the wallet-signing split.
//!
//! # Built transactions
//!
//! Every builder produces a [`BuiltTx`] with three parts:
//! 1. An unsigned version-1 transaction in the kaspa-wasm "safe JSON" layout. Every input carries
//!    its UTXO entry, the signature scripts are empty, and the compute budgets come from the budget
//!    table. The storage-mass commitment, the fee and the change are final.
//! 2. One [`SigPlan`] per input, which describes how its signature script is assembled.
//! 3. The [`SignRequest`]s. They name the inputs that need a Schnorr signature, the key, and the
//!    SIGHASH_ALL digest each wallet must sign.
//!
//! # Signing
//!
//! Wallets (KasWare, Kaspire, Kastle) sign the unsigned transaction and return signatures only.
//! [`finalize`] checks each signature against its digest and key, assembles every signature script
//! from its plan and returns the signed transaction. It can also re-measure the exact compute
//! budget of every input in the script engine. A v1 sighash commits neither to the budget nor to
//! the storage mass, so neither change invalidates the signatures.

use std::collections::{BTreeMap, BTreeSet};

use kaspa_consensus_core::config::params::{Params, MAINNET_PARAMS};
use kaspa_consensus_core::constants::MAX_SOMPI;
use kaspa_consensus_core::hashing::covenant_id::covenant_id;
use kaspa_consensus_core::hashing::sighash::{calc_schnorr_signature_hash, SigHashReusedValuesUnsync};
use kaspa_consensus_core::hashing::sighash_type::SigHashType;
use kaspa_consensus_core::mass::{transaction_estimated_serialized_size, BlockMassLimits, MassCalculator};
use kaspa_consensus_core::subnets::SUBNETWORK_ID_NATIVE;
use kaspa_consensus_core::tx::{
    CovenantBinding, MutableTransaction, PopulatedTransaction, ScriptPublicKey, Transaction, TransactionId, TransactionInput,
    TransactionOutpoint, TransactionOutput, UtxoEntry,
};
use kaspa_consensus_core::Hash;
use serde::{Deserialize, Serialize};
use silverscript_abi::ArtifactValue;

use crate::artifacts::{template, token_template, try_template, try_token_template, TemplateId};
use crate::error::{invalid, Error, Result};
use crate::family::Family;
use crate::json::{from_hex, to_hex};
use crate::registry::KRON_MAX_OUTPUT_AMOUNT;
use crate::script::{entry_sigscript, kcc20_state_value, kron_columns_sigscript, leader_witness, p2pk_spk, push_data, SIGHASH_ALL};
use crate::state::{Kcc20State, KronState, TokenState};

/// Minimum relay fee rate in sompi per gram, i.e. 100,000 sompi per kilogram.
///
/// This is rusty-kaspa v2.1.0 `DEFAULT_MINIMUM_RELAY_TRANSACTION_FEE`.
pub const MIN_FEE_RATE: u64 = 100;
/// Mass per transaction byte (rusty-kaspa v2.1.0 mainnet).
pub const MASS_PER_TX_BYTE: u64 = 1;
/// Mass per script-public-key byte (rusty-kaspa v2.1.0 mainnet).
pub const MASS_PER_SPK_BYTE: u64 = 10;
/// KIP-9 storage mass parameter `C` (rusty-kaspa v2.1.0 mainnet).
pub const STORAGE_MASS_PARAMETER: u64 = 1_000_000_000_000;
/// Block compute mass limit.
pub const BLOCK_COMPUTE_LIMIT: u64 = 500_000;
/// Block storage mass limit.
pub const BLOCK_STORAGE_LIMIT: u64 = 500_000;
/// Block transient mass limit.
pub const BLOCK_TRANSIENT_LIMIT: u64 = 1_000_000;
/// Smallest output value whose KIP-9 storage mass alone fits the block storage limit (0.02 KAS).
///
/// The storage mass of a plain output is `storage_mass_parameter / value`. A payout or carrier
/// below this bound makes the transaction unminable unless the inputs' own term offsets it, which
/// only tiny inputs do. Order terms and builders therefore refuse it as dust. The mempool has no
/// separate dust threshold.
pub const DUST_OUTPUT_MIN: u64 = 2_000_000;
/// Smallest value (0.08 KAS) of an output with a covenant id whose KIP-9 storage mass alone fits
/// the block limit.
///
/// Such outputs are order UTXOs, their continuations and token outputs, each with a 35-byte P2SH
/// script public key. The stored UTXO (63 bytes, the script and the 32-byte covenant id) takes two
/// 100-byte units (rusty-kaspa v2.1.0 `utxo_plurality`). Its storage mass is therefore
/// `4 × storage_mass_parameter / value`, four times that of a plain output of the same value
/// ([`DUST_OUTPUT_MIN`]). Consensus refuses a fill that would leave such an output smaller.
pub const COVENANT_OUTPUT_MIN: u64 = 4 * STORAGE_MASS_PARAMETER / BLOCK_STORAGE_LIMIT;
/// Smallest remainder that a terminal bid fill returns to the bid's maker in an output of its own
/// (1 KAS).
///
/// The remainder is the KAS beyond the delivery carrier, and the bids are KobBid, KobCondBid and
/// their KRON twins. This is the contracts' `REFUND_MIN`. A plain output of v sompi has KIP-9
/// storage mass `storage_mass_parameter / v`, so a smaller remainder stays on the delivery. The
/// refund sits at output `M - 1 - i`, where M is the number of outputs and i the bid's input index,
/// see [`Draft::add_refund`].
pub const REFUND_MIN: u64 = 100_000_000;

/// The KIP-9 storage mass an output alone commits, or `u64::MAX` for a zero value.
///
/// It is `storage_mass_parameter × plurality² / value`, as rusty-kaspa v2.1.0 `calc_storage_mass`
/// computes it before the inputs are credited.
pub fn output_storage_mass(o: &TransactionOutput) -> u64 {
    if o.value == 0 {
        return u64::MAX;
    }
    let plurality = kaspa_consensus_core::mass::utxo_plurality(&o.script_public_key, o.covenant.is_some());
    STORAGE_MASS_PARAMETER.saturating_mul(plurality).saturating_mul(plurality) / o.value
}
/// Input sequence that keeps lock time enforced (non-final) with no relative lock.
pub const SEQUENCE_NONFINAL: u64 = 0;

// ---------------------------------------------------------------- request-side types

/// An unspent output, as supplied by the indexer or wallet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Utxo {
    #[serde(with = "crate::json::field")]
    pub transaction_id: [u8; 32],
    pub index: u32,
    #[serde(with = "crate::json::field")]
    pub amount: u64,
    #[serde(with = "crate::json::field", default)]
    pub block_daa_score: u64,
    #[serde(with = "crate::json::field", default)]
    pub covenant_id: Option<[u8; 32]>,
}

impl Utxo {
    /// The outpoint of this UTXO.
    pub fn outpoint(&self) -> TransactionOutpoint {
        TransactionOutpoint { transaction_id: TransactionId::from_bytes(self.transaction_id), index: self.index }
    }
    pub(crate) fn entry(&self, spk: ScriptPublicKey) -> UtxoEntry {
        UtxoEntry::new(self.amount, spk, self.block_daa_score, false, self.covenant_id.map(Hash::from_bytes))
    }
}

/// A P2PK-owned KAS UTXO and its (x-only) key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyUtxo {
    #[serde(flatten)]
    pub utxo: Utxo,
    #[serde(with = "crate::json::field")]
    pub pubkey: [u8; 32],
}

/// A token UTXO (either family) with its decoded state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUtxo {
    #[serde(flatten)]
    pub utxo: Utxo,
    pub state: TokenState,
}

/// An order or receipt UTXO with its decoded state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderUtxo<S> {
    #[serde(flatten)]
    pub utxo: Utxo,
    pub state: S,
}

/// Fee options shared by every request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeeOptions {
    /// Sompi per gram (at least [`MIN_FEE_RATE`]; default 100).
    #[serde(with = "crate::json::field", default)]
    pub fee_rate: Option<u64>,
    /// [`FeeMode::Relay`] (default, the node's relay floor) or [`FeeMode::Priority`]
    /// (storage-inclusive).
    #[serde(default)]
    pub fee_mode: FeeMode,
}

impl FeeOptions {
    /// `rate` sompi per gram in the default [`FeeMode::Relay`].
    pub fn rate(rate: u64) -> Self {
        FeeOptions { fee_rate: Some(rate), fee_mode: FeeMode::Relay }
    }
}

// ---------------------------------------------------------------- signature plans

/// An entry argument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum Arg {
    /// `int` argument.
    Int(#[serde(with = "crate::json::field")] i64),
    /// `byte[N]`, `byte[]` or `pubkey` argument.
    Bytes(#[serde(with = "crate::json::field")] Vec<u8>),
    /// `sig` argument: a SIGHASH_ALL Schnorr signature by this key.
    Sig(#[serde(with = "crate::json::field")] [u8; 32]),
}

/// How a token input is authorised by its owner.
///
/// In KCC-20, `CovenantId` (owner scheme 0x04) needs the owning covenant spent in the same
/// transaction. `P2pk` (scheme 0x00) carries a SIGHASH_ALL Schnorr signature by the key inside the
/// token input.
///
/// In KRON, `CovenantId` (`id_type` 2) and `P2pk` of an `id_type` 3 state (address presence) name
/// another input of the transaction, resolved when the transaction is sealed. That is the input
/// carrying the owner covenant id, or a P2PK input of the owner key. `P2pk` of an `id_type` 0 state
/// carries a SIGHASH_ALL Schnorr signature by the key in the input's signature column. Such states
/// belong to a program whose holders are id_type 0, e.g. KForge.
///
/// `Borrow` is the KCC-20 borrow path of an amount-threshold receive UTXO (borrow scheme 0x01): the
/// leader's witness is the path byte 0x01 alone and nobody signs. The token program then requires
/// the leader's first output to keep its state with a gain above the threshold. Only a KCC-20
/// leader takes it (a top-up, `docs/design/bid-delivery-spec.md` §6.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum Witness {
    /// The owning covenant is spent in the same transaction.
    CovenantId,
    /// The owner key: a SIGHASH_ALL Schnorr signature (KCC-20) or a P2PK input of the key (KRON).
    P2pk(#[serde(with = "crate::json::field")] [u8; 32]),
    /// The KCC-20 borrow path (leader only, no signature).
    Borrow,
    /// A `p2sh/v1` owner (scheme 0x03): the index of the input whose script public key is the P2SH
    /// of the owner (a creator lock's coin, `crate::creator_lock`). Nobody signs the token input.
    P2sh(u8),
}

/// How one input's signature script is assembled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SigPlan {
    /// P2PK: `push(sig65)`.
    P2pk {
        #[serde(with = "crate::json::field")]
        pubkey: [u8; 32],
    },
    /// Template entry call.
    #[serde(rename_all = "camelCase")]
    Entry {
        template: TemplateId,
        #[serde(with = "crate::json::field")]
        state: Vec<u8>,
        entry: String,
        args: Vec<Arg>,
    },
    /// KCC-20 leader (`transfer`): authorises every token output of the transaction.
    #[serde(rename_all = "camelCase")]
    TokenLeader { template: TemplateId, state: Kcc20State, next_states: Vec<Kcc20State>, witness: Witness },
    /// KCC-20 delegator (`transfer_delegator`).
    #[serde(rename_all = "camelCase")]
    TokenDelegator { template: TemplateId, state: Kcc20State, witness: Witness },
    /// KRON token input, which has no leader.
    ///
    /// Every token input of the token carries the next states of the whole covenant group
    /// (`next_states`, in output order). It also carries one witness byte per token input of the
    /// token (`witnesses`, in input order), each the index of the input that authorises it.
    ///
    /// An input of `id_type` 2 or 3 needs no signature of its own, since address presence is a P2PK
    /// input of the owner elsewhere in the transaction. An `id_type` 0 input, a token-level
    /// signature, carries the SIGHASH_ALL signature of `signer`, its owner, in the signature
    /// column. Its witness byte names the input itself.
    #[serde(rename_all = "camelCase")]
    KronToken {
        template: TemplateId,
        state: KronState,
        next_states: Vec<KronState>,
        #[serde(with = "crate::json::field")]
        witnesses: Vec<u8>,
        #[serde(with = "crate::json::field", default, skip_serializing_if = "Option::is_none")]
        signer: Option<[u8; 32]>,
    },
    /// The coin of a creator lock (`crate::creator_lock`): `push(sig65) push(script)`, a
    /// SIGHASH_ALL signature of `key`; the transaction's lock time is at least `until`.
    #[serde(rename_all = "camelCase")]
    CreatorLock {
        #[serde(with = "crate::json::field")]
        until: u64,
        #[serde(with = "crate::json::field")]
        key: [u8; 32],
    },
    /// The coin of an automatic creator lock (`crate::lock_auto`): `release()` and the redeem
    /// script of the `KobLockAuto` template for (`until`, `key`) and the lengths of `program`, the
    /// token program of the locked tokens. Nobody signs it; the transaction's lock time is at least
    /// `until`.
    #[serde(rename_all = "camelCase")]
    CreatorLockAuto {
        #[serde(with = "crate::json::field")]
        until: u64,
        #[serde(with = "crate::json::field")]
        key: [u8; 32],
        program: TemplateId,
    },
    /// The maker's `cancel(sig)` of an order under a retired template.
    ///
    /// Retired templates are in the cancel-only table (`crate::retired`). The redeem script is the
    /// retired template's `prefix ‖ state ‖ suffix`, and `template` is the current kind whose state
    /// layout and cancel entry it shares. No other entry of a retired template is ever built, so
    /// this plan names no entry.
    #[serde(rename_all = "camelCase")]
    RetiredCancel {
        template: TemplateId,
        /// The retired template hash.
        #[serde(with = "crate::json::field")]
        retired: [u8; 32],
        #[serde(with = "crate::json::field")]
        state: Vec<u8>,
        /// The order's maker: the key whose SIGHASH_ALL signature `cancel` checks.
        #[serde(with = "crate::json::field")]
        maker: [u8; 32],
    },
    /// Entry call of a KOB router intent (`crate::router`): the actor by name and its state span.
    #[serde(rename_all = "camelCase")]
    Router {
        actor: String,
        #[serde(with = "crate::json::field")]
        state: Vec<u8>,
        entry: String,
        args: Vec<Arg>,
    },
}

fn router_actor(name: &str) -> Result<&'static crate::router::Actor> {
    crate::router::Actor::by_name(name).ok_or_else(|| Error::Invalid(format!("{name} is not a router actor")))
}

impl SigPlan {
    /// Key that must sign this input, if any.
    pub fn signer(&self) -> Option<[u8; 32]> {
        match self {
            SigPlan::P2pk { pubkey } => Some(*pubkey),
            SigPlan::Entry { args, .. } | SigPlan::Router { args, .. } => {
                args.iter().find_map(|a| if let Arg::Sig(k) = a { Some(*k) } else { None })
            }
            SigPlan::TokenLeader { witness, .. } | SigPlan::TokenDelegator { witness, .. } => match witness {
                Witness::P2pk(k) => Some(*k),
                Witness::CovenantId | Witness::Borrow | Witness::P2sh(_) => None,
            },
            SigPlan::KronToken { signer, .. } => *signer,
            SigPlan::RetiredCancel { maker, .. } => Some(*maker),
            SigPlan::CreatorLock { key, .. } => Some(*key),
            SigPlan::CreatorLockAuto { .. } => None,
        }
    }

    /// Redeem script of a P2SH input (None for P2PK).
    pub fn redeem(&self) -> Option<Vec<u8>> {
        match self {
            SigPlan::P2pk { .. } => None,
            SigPlan::Entry { template: t, state, .. } => Some(template(*t).redeem(state)),
            SigPlan::TokenLeader { template: t, state, .. } | SigPlan::TokenDelegator { template: t, state, .. } => {
                Some(state.redeem_with(template(*t)))
            }
            SigPlan::KronToken { template: t, state, .. } => Some(state.redeem_with(token_template(*t))),
            SigPlan::Router { actor, state, .. } => router_actor(actor).ok()?.template().redeem(state).ok(),
            SigPlan::RetiredCancel { template: t, retired, state, .. } => {
                crate::retired::retired_for(retired, *t).ok()?.redeem(state).ok()
            }
            SigPlan::CreatorLock { until, key } => Some(crate::creator_lock::CreatorLock { until: *until, key: *key }.script()),
            SigPlan::CreatorLockAuto { .. } => self.auto_lock().ok().map(|a| a.script()),
        }
    }

    /// Checks that the plan names embedded templates of the right kind.
    ///
    /// A hostile `BuiltTx` could name a raw token program as an artifact template, which the
    /// accessors below would panic on.
    pub fn check(&self) -> Result<()> {
        let artifact = |t: TemplateId| {
            try_template(t).map(|_| ()).ok_or_else(|| Error::Invalid(format!("{} is not an artifact-backed template", t.name())))
        };
        match self {
            SigPlan::P2pk { .. } => Ok(()),
            SigPlan::Entry { template: t, .. }
            | SigPlan::TokenLeader { template: t, .. }
            | SigPlan::TokenDelegator { template: t, .. } => artifact(*t),
            SigPlan::KronToken { template: t, .. } => {
                try_token_template(*t).map(|_| ()).ok_or_else(|| Error::Invalid(format!("{} is not a token program", t.name())))
            }
            SigPlan::Router { actor, state, entry, .. } => {
                let a = router_actor(actor)?;
                if entry != a.entry && entry != "cancel" && entry != "expire" {
                    return invalid(format!("{actor} has no entry {entry}"));
                }
                a.template().redeem(state).map(|_| ())
            }
            SigPlan::RetiredCancel { template: t, retired, state, .. } => {
                crate::retired::retired_for(retired, *t)?.redeem(state).map(|_| ())
            }
            SigPlan::CreatorLock { until, key } => crate::creator_lock::CreatorLock::new(*until, *key).map(|_| ()),
            SigPlan::CreatorLockAuto { .. } => self.auto_lock().map(|_| ()),
        }
    }

    /// Script public key of the UTXO this plan spends.
    pub fn spk(&self) -> ScriptPublicKey {
        match self {
            SigPlan::P2pk { pubkey } => p2pk_spk(pubkey),
            SigPlan::Entry { template: t, state, .. } => template(*t).spk(state),
            SigPlan::TokenLeader { template: t, state, .. } | SigPlan::TokenDelegator { template: t, state, .. } => {
                state.spk_with(template(*t))
            }
            SigPlan::KronToken { template: t, state, .. } => state.spk_with(token_template(*t)),
            // An unknown actor or a malformed state gives an unspendable empty script, and `check`
            // refuses such a plan.
            SigPlan::Router { .. } | SigPlan::RetiredCancel { .. } | SigPlan::CreatorLock { .. } | SigPlan::CreatorLockAuto { .. } => {
                self.redeem()
                    .map(|r| kaspa_txscript::pay_to_script_hash_script(&r))
                    .unwrap_or_else(|| ScriptPublicKey::new(0, Default::default()))
            }
        }
    }

    /// The signature script, given the input's signature if it needs one.
    ///
    /// The signature is 65 bytes, including the sighash type.
    pub fn sigscript(&self, sig: Option<&[u8]>) -> Result<Vec<u8>> {
        let need = |what: &str| -> Result<&[u8]> { sig.ok_or_else(|| Error::Invalid(format!("{what}: signature missing"))) };
        match self {
            SigPlan::P2pk { .. } => Ok(push_data(need("p2pk")?)),
            SigPlan::Entry { template: t, state, entry, args } => {
                let tpl = template(*t);
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(match a {
                        Arg::Int(i) => ArtifactValue::Int(*i),
                        Arg::Bytes(b) => ArtifactValue::Bytes(b.clone()),
                        Arg::Sig(_) => ArtifactValue::Bytes(need(entry)?.to_vec()),
                    });
                }
                entry_sigscript(tpl, &tpl.redeem(state), entry, &vals).map_err(Error::Invalid)
            }
            SigPlan::TokenLeader { template: t, state, next_states, witness } => {
                let tpl = template(*t);
                let w = match witness {
                    Witness::CovenantId => leader_witness(None),
                    Witness::P2pk(_) => leader_witness(Some(need("kcc20 leader")?)),
                    Witness::Borrow => crate::script::borrow_witness(),
                    Witness::P2sh(at) => vec![0x00, *at],
                };
                let next = ArtifactValue::Array(next_states.iter().map(kcc20_state_value).collect());
                entry_sigscript(tpl, &state.redeem_with(tpl), "transfer", &[next, ArtifactValue::Bytes(w)]).map_err(Error::Invalid)
            }
            SigPlan::TokenDelegator { template: t, state, witness } => {
                let tpl = template(*t);
                let w = match witness {
                    Witness::CovenantId => vec![],
                    Witness::P2pk(_) => need("kcc20 delegator")?.to_vec(),
                    Witness::Borrow => return invalid("the KCC-20 borrow path is the leader's only (a delegate needs its owner)"),
                    Witness::P2sh(at) => vec![*at],
                };
                entry_sigscript(tpl, &state.redeem_with(tpl), "transfer_delegator", &[ArtifactValue::Bytes(w)]).map_err(Error::Invalid)
            }
            SigPlan::KronToken { template: t, state, next_states, witnesses, signer } => {
                let sigs = match signer {
                    Some(_) => need("kron id_type 0 token")?,
                    None => &[][..],
                };
                Ok(kron_columns_sigscript(&state.redeem_with(token_template(*t)), next_states, sigs, witnesses, &t.witness_trailing()))
            }
            SigPlan::Router { actor, state, entry, args } => {
                let a = router_actor(actor)?;
                let mut vals = Vec::with_capacity(args.len());
                for x in args {
                    vals.push(match x {
                        Arg::Int(i) => ArtifactValue::Int(*i),
                        Arg::Bytes(b) => ArtifactValue::Bytes(b.clone()),
                        Arg::Sig(_) => ArtifactValue::Bytes(need(entry)?.to_vec()),
                    });
                }
                crate::router::entry_sigscript(a, state, entry, &vals)
            }
            SigPlan::RetiredCancel { template: t, retired, state, .. } => {
                crate::retired::retired_for(retired, *t)?.cancel_sigscript(state, need("retired cancel")?)
            }
            SigPlan::CreatorLock { until, key } => {
                Ok(crate::creator_lock::CreatorLock { until: *until, key: *key }.sig_script(need("creator lock")?))
            }
            SigPlan::CreatorLockAuto { .. } => self.auto_lock()?.sig_script(),
        }
    }

    /// The lock of a [`SigPlan::CreatorLockAuto`] (an error for any other plan, a time or key
    /// that is no lock, or a program that is not a KCC-20 token program).
    pub fn auto_lock(&self) -> Result<crate::lock_auto::AutoLock> {
        match self {
            SigPlan::CreatorLockAuto { until, key, program } => {
                crate::lock_auto::AutoLock::new(crate::creator_lock::CreatorLock { until: *until, key: *key }, *program)
            }
            _ => invalid("not an automatic creator lock's coin"),
        }
    }
}

/// One signature a wallet must produce.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignRequest {
    pub input_index: usize,
    #[serde(with = "crate::json::field")]
    pub pubkey: [u8; 32],
    pub sighash_type: u8,
    /// The Schnorr SIGHASH_ALL digest of this input.
    #[serde(with = "crate::json::field")]
    pub sighash: [u8; 32],
    /// Redeem script of a P2SH input, `None` for P2PK inputs.
    ///
    /// Kastle needs it in its `scripts` option, and wallets that display scripts show it.
    #[serde(with = "crate::json::field")]
    pub redeem_script: Option<Vec<u8>>,
}

/// A signature returned by a wallet.
///
/// It is 64 bytes, 65 bytes with the 0x01 type byte, or the 66-byte `push(sig65)` script that
/// KasWare returns for P2SH inputs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputSignature {
    pub input_index: usize,
    #[serde(with = "crate::json::field")]
    pub signature: Vec<u8>,
}

// ---------------------------------------------------------------- kaspa-wasm safe JSON

/// UTXO entry of an input (kaspa-wasm `ISerializableUtxoEntry`, safe JSON).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UtxoJson {
    pub address: Option<String>,
    #[serde(with = "crate::json::field")]
    pub amount: u64,
    pub script_public_key: String,
    #[serde(with = "crate::json::field")]
    pub block_daa_score: u64,
    pub is_coinbase: bool,
    #[serde(with = "crate::json::field")]
    pub covenant_id: Option<[u8; 32]>,
}

/// Transaction input (kaspa-wasm safe JSON).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TxInputJson {
    #[serde(with = "crate::json::field")]
    pub transaction_id: [u8; 32],
    pub index: u32,
    #[serde(with = "crate::json::field")]
    pub sequence: u64,
    pub sig_op_count: u8,
    pub compute_budget: u16,
    #[serde(with = "crate::json::field")]
    pub signature_script: Vec<u8>,
    pub utxo: UtxoJson,
}

/// Covenant binding of an output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CovenantJson {
    pub authorizing_input: u16,
    #[serde(with = "crate::json::field")]
    pub covenant_id: [u8; 32],
}

/// Transaction output (kaspa-wasm safe JSON).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TxOutputJson {
    #[serde(with = "crate::json::field")]
    pub value: u64,
    pub script_public_key: String,
    pub covenant: Option<CovenantJson>,
}

/// A transaction in kaspa-wasm's "safe JSON" layout (`Transaction.deserializeFromSafeJSON`).
///
/// 64-bit values are strings, bytes are hex, and every input carries its UTXO entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TxJson {
    #[serde(with = "crate::json::field")]
    pub id: [u8; 32],
    pub version: u16,
    pub inputs: Vec<TxInputJson>,
    pub outputs: Vec<TxOutputJson>,
    #[serde(with = "crate::json::field")]
    pub subnetwork_id: Vec<u8>,
    #[serde(with = "crate::json::field")]
    pub lock_time: u64,
    #[serde(with = "crate::json::field")]
    pub gas: u64,
    #[serde(with = "crate::json::field")]
    pub storage_mass: u64,
    #[serde(with = "crate::json::field")]
    pub payload: Vec<u8>,
}

/// Script public key as kaspa's human-readable form: `version (u16 BE hex) ‖ script hex`.
pub fn spk_to_string(spk: &ScriptPublicKey) -> String {
    format!("{}{}", to_hex(&spk.version().to_be_bytes()), to_hex(spk.script()))
}

/// Inverse of [`spk_to_string`].
pub fn spk_from_string(s: &str) -> Result<ScriptPublicKey> {
    let b = from_hex(s).map_err(Error::Invalid)?;
    if b.len() < 2 {
        return invalid("script public key shorter than its version");
    }
    Ok(ScriptPublicKey::new(u16::from_be_bytes([b[0], b[1]]), b[2..].to_vec().into()))
}

impl TxJson {
    /// Serialises a consensus transaction with its UTXO entries.
    pub fn from_tx(tx: &Transaction, entries: &[UtxoEntry]) -> TxJson {
        TxJson {
            id: tx.id().as_bytes(),
            version: tx.version,
            inputs: tx
                .inputs
                .iter()
                .zip(entries)
                .map(|(i, e)| TxInputJson {
                    transaction_id: i.previous_outpoint.transaction_id.as_bytes(),
                    index: i.previous_outpoint.index,
                    sequence: i.sequence,
                    sig_op_count: i.compute_commit.sig_op_count().unwrap_or(0),
                    compute_budget: i.compute_commit.compute_budget().unwrap_or(0),
                    signature_script: i.signature_script.clone(),
                    utxo: UtxoJson {
                        address: None,
                        amount: e.amount,
                        script_public_key: spk_to_string(&e.script_public_key),
                        block_daa_score: e.block_daa_score,
                        is_coinbase: e.is_coinbase,
                        covenant_id: e.covenant_id.map(|h| h.as_bytes()),
                    },
                })
                .collect(),
            outputs: tx
                .outputs
                .iter()
                .map(|o| TxOutputJson {
                    value: o.value,
                    script_public_key: spk_to_string(&o.script_public_key),
                    covenant: o
                        .covenant
                        .map(|c| CovenantJson { authorizing_input: c.authorizing_input, covenant_id: c.covenant_id.as_bytes() }),
                })
                .collect(),
            subnetwork_id: AsRef::<[u8]>::as_ref(&tx.subnetwork_id).to_vec(),
            lock_time: tx.lock_time,
            gas: tx.gas,
            storage_mass: tx.storage_mass(),
            payload: tx.payload.clone(),
        }
    }

    /// Rebuilds the consensus transaction and its UTXO entries.
    pub fn to_tx(&self) -> Result<(Transaction, Vec<UtxoEntry>)> {
        if self.version != 1 {
            return invalid(format!("only version-1 transactions are supported (got {})", self.version));
        }
        let mut inputs = Vec::with_capacity(self.inputs.len());
        let mut entries = Vec::with_capacity(self.inputs.len());
        for i in &self.inputs {
            inputs.push(TransactionInput::new_with_compute_budget(
                TransactionOutpoint { transaction_id: TransactionId::from_bytes(i.transaction_id), index: i.index },
                i.signature_script.clone(),
                i.sequence,
                i.compute_budget,
            ));
            entries.push(UtxoEntry::new(
                i.utxo.amount,
                spk_from_string(&i.utxo.script_public_key)?,
                i.utxo.block_daa_score,
                i.utxo.is_coinbase,
                i.utxo.covenant_id.map(Hash::from_bytes),
            ));
        }
        let mut outputs = Vec::with_capacity(self.outputs.len());
        for o in &self.outputs {
            outputs.push(TransactionOutput {
                value: o.value,
                script_public_key: spk_from_string(&o.script_public_key)?,
                covenant: o
                    .covenant
                    .as_ref()
                    .map(|c| CovenantBinding { authorizing_input: c.authorizing_input, covenant_id: Hash::from_bytes(c.covenant_id) }),
            });
        }
        if self.subnetwork_id.as_slice() != AsRef::<[u8]>::as_ref(&SUBNETWORK_ID_NATIVE) {
            return invalid("only native-subnetwork transactions are supported");
        }
        let tx = Transaction::new(1, inputs, outputs, self.lock_time, SUBNETWORK_ID_NATIVE, self.gas, self.payload.clone());
        tx.set_storage_mass(self.storage_mass);
        Ok((tx, entries))
    }
}

// ---------------------------------------------------------------- mass and fee

/// How a builder sizes the fee.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FeeMode {
    /// The node's relay floor: `rate × max(compute, normalized transient)`
    /// ([`MassReport::fee_mass`]).
    ///
    /// A rusty-kaspa v2.1.0 node accepts and relays the transaction at exactly this fee
    /// (`mining/src/mempool/check_transaction_standard.rs`). Storage mass needs no relay fee.
    #[default]
    Relay,
    /// Storage-inclusive: `rate × max(compute, normalized transient, storage)`
    /// ([`MassReport::priority_mass`]).
    ///
    /// Block templates rank transactions by fee over their normalized mass including storage. Under
    /// contention this fee therefore keeps the requested fee rate over every mass dimension. It is
    /// never below the relay floor.
    Priority,
}

/// Masses of a (signed or placeholder-signed) transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MassReport {
    /// Estimated serialized size in bytes.
    pub size: u64,
    /// Compute mass (size + 10 × script-public-key bytes + 100 × Σ compute budget).
    pub compute: u64,
    /// Transient mass (4 × size).
    ///
    /// [`MassReport::fee_mass`] uses its value normalized to the compute scale with the node's
    /// mempool mass cofactors, `ceil(transient × compute limit / transient limit)`, which is 2 ×
    /// size.
    pub transient: u64,
    pub transient_normalized: u64,
    /// Persistent storage mass (KIP-9), committed in the transaction.
    pub storage: u64,
    /// max(compute, normalized transient), the mass the node's relay floor is charged on.
    ///
    /// Storage mass is not part of it.
    pub fee_mass: u64,
    /// max(compute, normalized transient, storage), the mass of the [`FeeMode::Priority`] fee.
    #[serde(default)]
    pub priority_mass: u64,
}

impl MassReport {
    /// Whether every mass dimension is within the block mass limits.
    pub fn within_block_limits(&self) -> bool {
        self.compute <= BLOCK_COMPUTE_LIMIT && self.storage <= BLOCK_STORAGE_LIMIT && self.transient <= BLOCK_TRANSIENT_LIMIT
    }

    /// Checks each dimension against [`tx_mass_budget`]`(percent)`. The error names the first
    /// dimension over.
    pub fn check_tx_limits(&self, percent: u8) -> std::result::Result<(), String> {
        let b = tx_mass_budget(percent);
        let p = percent.min(100);
        for (name, mass, budget, limit) in [
            ("compute", self.compute, b.compute, TX_MASS_LIMITS.compute),
            ("transient", self.transient, b.transient, TX_MASS_LIMITS.transient),
            ("storage", self.storage, b.storage, TX_MASS_LIMITS.storage),
        ] {
            if mass > budget {
                return Err(format!("{name} mass {mass} exceeds {budget} ({p}% of the per-transaction {name} limit {limit})"));
            }
        }
        Ok(())
    }
}

/// The consensus parameters masses are computed with, those of rusty-kaspa v2.1.0 mainnet.
///
/// Testnet-10 has the same mass parameters and block mass limits, and `tests/fee_floor.rs` checks
/// both.
pub fn mass_params() -> &'static Params {
    &MAINNET_PARAMS
}

/// The block mass limits the constants above state (also the node's mempool limits).
pub const BLOCK_MASS_LIMITS: BlockMassLimits =
    BlockMassLimits { compute: BLOCK_COMPUTE_LIMIT, storage: BLOCK_STORAGE_LIMIT, transient: BLOCK_TRANSIENT_LIMIT };

/// Per-transaction mass limits of the node's relay and mempool: the block limits
/// (rusty-kaspa v2.1.0 `mining/src/mempool/check_transaction_limits.rs`). v2.1.0 has no separate
/// standard mass cap.
pub const TX_MASS_LIMITS: BlockMassLimits = BLOCK_MASS_LIMITS;

/// Default share of each per-transaction limit that KOB's issuance fills, in percent, so that a
/// transaction never sits at the edge.
pub const DEFAULT_MASS_MARGIN_PERCENT: u8 = 90;

/// [`TX_MASS_LIMITS`] scaled to `percent` (at most 100).
pub const fn tx_mass_budget(percent: u8) -> BlockMassLimits {
    let p = if percent > 100 { 100 } else { percent as u64 };
    BlockMassLimits {
        compute: TX_MASS_LIMITS.compute * p / 100,
        storage: TX_MASS_LIMITS.storage * p / 100,
        transient: TX_MASS_LIMITS.transient * p / 100,
    }
}

/// Computes every mass dimension of a transaction with its entries.
///
/// It uses rusty-kaspa's own mass calculator and the node's mempool mass cofactors.
pub fn masses(tx: &Transaction, entries: &[UtxoEntry]) -> MassReport {
    let params = mass_params();
    let mass_calc = MassCalculator::new_with_consensus_params(params);
    let non_contextual = mass_calc.calc_non_contextual_masses(tx);
    // KIP-9 storage mass exists only for a transaction consensus can take. rusty-kaspa's calculator
    // divides by every output's value and by the input count, and `PopulatedTransaction` asserts
    // one entry per input. Consensus refuses a transaction without inputs or with a zero-value
    // output before computing masses. A hostile one handed to this library must be refused too, not
    // panic, and its storage mass is beyond every limit. Such transactions come from kob-wasm
    // `masses` or `validate`, an x402 payload, or a builder fed hostile order values.
    let storage = if tx.inputs.is_empty() || entries.len() != tx.inputs.len() || tx.outputs.iter().any(|o| o.value == 0) {
        u64::MAX
    } else {
        let populated = PopulatedTransaction::new(tx, entries.to_vec());
        mass_calc.calc_contextual_masses(&populated).map(|c| c.storage_mass).unwrap_or(u64::MAX)
    };
    let size = transaction_estimated_serialized_size(tx);
    // The mempool normalizes the transient mass with the cofactors of its block mass limits, which
    // are the consensus block mass limits (mining/src/mempool/check_transaction_standard.rs:71-75).
    let transient_normalized = non_contextual.normalized_transient(&params.block_mass_cofactors());
    let fee_mass = non_contextual.compute_mass.max(transient_normalized);
    MassReport {
        size,
        compute: non_contextual.compute_mass,
        transient: non_contextual.transient_mass,
        transient_normalized,
        storage,
        fee_mass,
        priority_mass: fee_mass.max(storage),
    }
}

/// The node's minimum relay fee for `mass` grams at `rate` sompi per gram.
///
/// It is computed as rusty-kaspa v2.1.0 does it, in
/// `Mempool::minimum_required_transaction_relay_fee`, whose rate is in sompi per kilogram.
pub fn relay_fee_for_mass(mass: u64, rate: u64) -> u64 {
    let per_kg = rate.saturating_mul(1000);
    let mut fee = mass.saturating_mul(per_kg) / 1000;
    if fee == 0 {
        fee = per_kg;
    }
    fee.min(MAX_SOMPI)
}

/// Minimum fee, the node's relay floor: `rate × max(compute, normalized transient)`.
///
/// At [`MIN_FEE_RATE`] a rusty-kaspa v2.1.0 node relays a transaction paying at least this and
/// rejects one paying less (`RejectInsufficientComputeFee` or `RejectInsufficientTransientFee`).
pub fn min_fee(report: &MassReport, rate: u64) -> u64 {
    relay_fee_for_mass(report.fee_mass, rate)
}

/// The storage-inclusive fee `rate × max(compute, normalized transient, storage)`.
///
/// This is the fee of [`FeeMode::Priority`].
pub fn priority_fee(report: &MassReport, rate: u64) -> u64 {
    relay_fee_for_mass(report.priority_mass, rate)
}

/// The fee a builder targets in `mode` (never below the relay floor).
pub fn target_fee(report: &MassReport, rate: u64, mode: FeeMode) -> u64 {
    match mode {
        FeeMode::Relay => min_fee(report, rate),
        FeeMode::Priority => priority_fee(report, rate).max(min_fee(report, rate)),
    }
}

/// Fee summary of a built transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeeReport {
    /// Fee paid (Σ inputs − Σ outputs).
    #[serde(with = "crate::json::field")]
    pub fee: u64,
    /// Fee the builder targeted at the requested rate and mode.
    ///
    /// In [`FeeMode::Relay`] it is the node's relay floor.
    #[serde(with = "crate::json::field")]
    pub min_fee: u64,
    #[serde(with = "crate::json::field")]
    pub fee_rate: u64,
    #[serde(default)]
    pub fee_mode: FeeMode,
    pub mass: MassReport,
    /// Index and value of the change output, if one was added.
    pub change_output: Option<u32>,
}

// ---------------------------------------------------------------- built and signed transactions

/// A covenant created by the transaction (genesis).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewCovenant {
    pub outputs: Vec<u32>,
    pub authorizing_input: u16,
    #[serde(with = "crate::json::field")]
    pub covenant_id: [u8; 32],
    pub template: Option<TemplateId>,
}

/// An unsigned transaction with its signing plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltTx {
    /// Unsigned transaction (signature scripts empty).
    pub tx: TxJson,
    /// How to assemble each input's signature script.
    pub plans: Vec<SigPlan>,
    /// Compute-budget role of each input (key into the budget table).
    pub roles: Vec<String>,
    /// Signatures the wallet(s) must produce.
    pub sign: Vec<SignRequest>,
    pub fee: FeeReport,
    /// Covenants created by this transaction.
    pub covenants: Vec<NewCovenant>,
    /// The token outputs a batch builder made for the taker (the operator of an executor): one per token of which it
    /// receives a net amount, as indices into `tx.outputs`. A caller that accounts for its own token carriers reads
    /// them here, from the transaction that is signed, instead of predicting them (R9FD2-2). In-process only: not
    /// part of the JSON.
    #[serde(skip)]
    pub taker_token_outputs: Vec<u32>,
}

/// Finalisation options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinalizeOptions {
    /// Re-run every input in the script engine and commit its exact minimal compute budget.
    #[serde(default)]
    pub tighten_budgets: bool,
}

/// A signed transaction, ready for `submitTransaction` over node RPC.
///
/// Never submit it over REST, which drops the compute budget.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedTx {
    pub tx: TxJson,
    pub fee: FeeReport,
}

/// Normalises a wallet signature to 65 bytes (64-byte Schnorr + SIGHASH_ALL).
pub fn normalize_signature(input: usize, sig: &[u8]) -> Result<Vec<u8>> {
    let bad = |reason: String| Err(Error::Signature { input, reason });
    match sig.len() {
        64 => Ok([sig, &[SIGHASH_ALL]].concat()),
        65 if sig[64] == SIGHASH_ALL => Ok(sig.to_vec()),
        65 => bad(format!("sighash type {:#04x} is not SIGHASH_ALL", sig[64])),
        66 if sig[0] == 0x41 && sig[65] == SIGHASH_ALL => Ok(sig[1..].to_vec()),
        n => bad(format!("unexpected signature length {n}")),
    }
}

/// Schnorr SIGHASH_ALL digest of input `idx`.
pub fn sighash(tx: &Transaction, entries: &[UtxoEntry], idx: usize) -> [u8; 32] {
    sighash_typed(tx, entries, idx, SIGHASH_ALL).expect("sighash all")
}

/// Schnorr digest of input `idx` under an explicit hash type byte.
///
/// Returns `None` when the byte is not a Kaspa hash type. Every payer builder signs SIGHASH_ALL
/// ([`sighash`]). This function exists for the verifiers' negative tests and for tools that must
/// forge a deliberately non-ALL signature.
pub fn sighash_typed(tx: &Transaction, entries: &[UtxoEntry], idx: usize, hash_type: u8) -> Option<[u8; 32]> {
    let mutable_tx = MutableTransaction::with_entries(tx.clone(), entries.to_vec());
    let reused = SigHashReusedValuesUnsync::new();
    let sighash_type = SigHashType::from_u8(hash_type).ok()?;
    let hash = calc_schnorr_signature_hash(&mutable_tx.as_verifiable(), idx, sighash_type, &reused);
    Some(hash.as_bytes())
}

/// Verifies a 65-byte signature against a digest and x-only key.
pub fn verify_signature(input: usize, sig65: &[u8], digest: &[u8; 32], pubkey: &[u8; 32]) -> Result<()> {
    let bad = |reason: String| Error::Signature { input, reason };
    let secp = secp256k1::Secp256k1::verification_only();
    let sig = secp256k1::schnorr::Signature::from_slice(&sig65[..64]).map_err(|e| bad(e.to_string()))?;
    let key = secp256k1::XOnlyPublicKey::from_slice(pubkey).map_err(|e| bad(e.to_string()))?;
    let msg = secp256k1::Message::from_digest_slice(digest).map_err(|e| bad(e.to_string()))?;
    secp.verify_schnorr(&sig, &msg, &key).map_err(|_| bad("signature does not verify for this input's digest and key".into()))
}

/// Deterministic local signing (no auxiliary randomness) for executors, the CLI and tests.
pub fn sign_digest(secret_key: &[u8; 32], digest: &[u8; 32]) -> Result<Vec<u8>> {
    sign_digest_typed(secret_key, digest, SIGHASH_ALL)
}

/// [`sign_digest`] with an explicit trailing hash type byte.
///
/// The digest must be the matching [`sighash_typed`].
pub fn sign_digest_typed(secret_key: &[u8; 32], digest: &[u8; 32], hash_type: u8) -> Result<Vec<u8>> {
    let secp = secp256k1::Secp256k1::new();
    let keypair = secp256k1::Keypair::from_seckey_slice(&secp, secret_key).map_err(|e| Error::Invalid(format!("secret key: {e}")))?;
    let msg = secp256k1::Message::from_digest_slice(digest).expect("32-byte digest");
    let mut signature = secp.sign_schnorr_no_aux_rand(&msg, &keypair).as_ref().to_vec();
    signature.push(hash_type);
    Ok(signature)
}

/// x-only public key of a secret key.
pub fn pubkey_of(secret_key: &[u8; 32]) -> Result<[u8; 32]> {
    let secp = secp256k1::Secp256k1::new();
    let keypair = secp256k1::Keypair::from_seckey_slice(&secp, secret_key).map_err(|e| Error::Invalid(format!("secret key: {e}")))?;
    Ok(keypair.x_only_public_key().0.serialize())
}

/// Signs every request of a built transaction with local keys (x-only pubkey -> secret key).
pub fn sign_locally(built: &BuiltTx, keys: &BTreeMap<[u8; 32], [u8; 32]>) -> Result<Vec<InputSignature>> {
    // The digest is recomputed from the transaction it signs, never taken from the request on trust
    // (R8F1c-4): a request whose stored digest is another transaction's is refused before a
    // signature exists.
    let (tx, entries) = built.tx.to_tx()?;
    built
        .sign
        .iter()
        .map(|r| {
            let sk = keys.get(&r.pubkey).ok_or_else(|| Error::Invalid(format!("no local key for {}", to_hex(&r.pubkey))))?;
            if r.input_index >= tx.inputs.len() {
                return invalid(format!(
                    "sign request for input {} but the transaction has {} inputs",
                    r.input_index,
                    tx.inputs.len()
                ));
            }
            if sighash(&tx, &entries, r.input_index) != r.sighash {
                return Err(Error::Signature {
                    input: r.input_index,
                    reason: "the stored digest is not this transaction's: nothing signed".into(),
                });
            }
            Ok(InputSignature { input_index: r.input_index, signature: sign_digest(sk, &r.sighash)? })
        })
        .collect()
}

/// Checks the wallet signatures and assembles every signature script (no fee or budget pass).
pub fn assemble(built: &BuiltTx, signatures: &[InputSignature]) -> Result<(Transaction, Vec<UtxoEntry>)> {
    let (mut tx, entries) = built.tx.to_tx()?;
    if built.plans.len() != tx.inputs.len() {
        return invalid("plan count differs from input count");
    }
    let mut sigs: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    for s in signatures {
        let sig = normalize_signature(s.input_index, &s.signature)?;
        if sigs.insert(s.input_index, sig).is_some() {
            return Err(Error::Signature { input: s.input_index, reason: "duplicate signature".into() });
        }
    }
    for p in &built.plans {
        p.check()?;
    }
    for r in &built.sign {
        if r.input_index >= tx.inputs.len() {
            return invalid(format!("sign request for input {} but the transaction has {} inputs", r.input_index, tx.inputs.len()));
        }
        let digest = sighash(&tx, &entries, r.input_index);
        if digest != r.sighash {
            return invalid(format!("input {}: sign request digest does not match the transaction", r.input_index));
        }
        let sig = sigs.get(&r.input_index).ok_or(Error::Signature { input: r.input_index, reason: "missing".into() })?;
        verify_signature(r.input_index, sig, &digest, &r.pubkey)?;
    }
    for (i, plan) in built.plans.iter().enumerate() {
        if plan.signer().is_none() && sigs.contains_key(&i) {
            return Err(Error::Signature { input: i, reason: "input takes no signature".into() });
        }
        tx.inputs[i].signature_script = plan.sigscript(sigs.get(&i).map(|v| v.as_slice()))?;
    }
    Ok((tx, entries))
}

/// Sets every input's compute budget to the exact minimum measured by the script engine.
#[cfg(feature = "engine")]
pub fn tighten_budgets(tx: &mut Transaction, entries: &[UtxoEntry]) -> Result<()> {
    let units = crate::verify::measure_units(tx, entries)?;
    for (i, u) in units.iter().enumerate() {
        let budget = crate::budget::budget_for_units(*u);
        tx.inputs[i].compute_commit = kaspa_consensus_core::mass::ComputeBudget::from(budget).into();
    }
    Ok(())
}

/// Without the script engine, budgets stay at the table values.
#[cfg(not(feature = "engine"))]
pub fn tighten_budgets(_tx: &mut Transaction, _entries: &[UtxoEntry]) -> Result<()> {
    Err(Error::Engine("tightenBudgets needs the script engine (feature `engine`)".into()))
}

/// Assembles the signed transaction from a [`BuiltTx`] and the wallet signatures.
pub fn finalize(built: &BuiltTx, signatures: &[InputSignature], opts: FinalizeOptions) -> Result<SignedTx> {
    let (mut tx, entries) = assemble(built, signatures)?;
    let total_in = entries.iter().try_fold(0u64, |a, e| a.checked_add(e.amount));
    let total_out = tx.outputs.iter().try_fold(0u64, |a, o| a.checked_add(o.value));
    let fee = match (total_in, total_out) {
        (Some(i), Some(o)) if o <= i => i - o,
        _ => return invalid("the outputs exceed the inputs (or the sums overflow)"),
    };
    if opts.tighten_budgets {
        tighten_budgets(&mut tx, &entries)?;
    }
    let (rate, mode) = (built.fee.fee_rate, built.fee.fee_mode);
    let mut report = masses(&tx, &entries);
    tx.set_storage_mass(report.storage);
    report = masses(&tx, &entries);
    let min = target_fee(&report, rate, mode);
    if fee < min {
        return Err(Error::InsufficientFunds { need: min, have: fee });
    }
    let fee_report =
        FeeReport { fee, min_fee: min, fee_rate: rate, fee_mode: mode, mass: report, change_output: built.fee.change_output };
    Ok(SignedTx { tx: TxJson::from_tx(&tx, &entries), fee: fee_report })
}

// ---------------------------------------------------------------- the draft (builders' workspace)

pub(crate) struct DInput {
    pub utxo: Utxo,
    pub plan: DPlan,
    pub sequence: u64,
    pub role: String,
}

/// A plan whose KCC-20 leader `next_states` are filled in at seal time.
pub(crate) enum DPlan {
    Plain(SigPlan),
    Token { cov: [u8; 32], template: TemplateId, state: TokenState, witness: Witness },
}

pub(crate) struct DOutput {
    pub value: u64,
    pub spk: ScriptPublicKey,
    pub cov: Option<(u16, [u8; 32])>,
    /// Token covenant id and state (token outputs are bound to their token's leader at seal time).
    pub token: Option<([u8; 32], TokenState)>,
}

/// Builders' mutable transaction under construction.
pub(crate) struct Draft {
    pub inputs: Vec<DInput>,
    pub outputs: Vec<DOutput>,
    pub lock_time: u64,
    pub payload: Vec<u8>,
    pub change: Option<[u8; 32]>,
    pub fee_rate: u64,
    pub fee_mode: FeeMode,
    pub covenants: Vec<NewCovenant>,
    /// Tokens of the transaction (covenant id, program), in first-use order.
    ///
    /// Each token has its own KCC-20 leader, its first token input, and its own slot limits.
    pub tokens: Vec<([u8; 32], TemplateId)>,
    /// Output indices reserved for a positional output filled later. Appended outputs skip them.
    ///
    /// For example, an IOC ask's return sits at its custody input's index.
    pub pinned: BTreeSet<usize>,
    /// The order output that takes the change instead of a change output ([`Absorber`]).
    pub absorber: Option<Absorber>,
    /// Refund outputs of terminal bid fills: (bid input index, value, maker key, token).
    ///
    /// Each is a plain P2PK output of the maker at output `M - 1 - i`, where M is the number of
    /// outputs of the sealed transaction. The refunds therefore close the transaction in the
    /// reverse order of their inputs, which must be inputs 0..k, and `seal` refuses anything else.
    /// The covenants pin exactly this slot (contracts/orders/KobBid.sil `refundTo`).
    pub refunds: Vec<(usize, u64, [u8; 32], [u8; 32])>,
    /// Outputs a batch builder made for the taker (its net token receipts, `build::add_taker_tokens`): named in
    /// [`BuiltTx::taker_token_outputs`].
    pub taker_outputs: Vec<usize>,
}

/// An order output of the transaction that takes what would otherwise be a change output.
///
/// This is the change rule of `docs/spec/kob1-payload.md`, "Change".
/// - With `pays`, a maker's in-place amend without funding, the output pays the fee itself. Its
///   value becomes `value − fee` and never falls below `pays`.
/// - Otherwise it takes only a tiny change, one whose own storage mass (KIP-9: 10^12 / value) would
///   exceed the transaction's fee mass. That is a change below 10^12 / feeMass sompi, e.g. 0.55 KAS
///   on an 8/8 cancel-replace or 2.2 KAS on an in-place amend. Such a change costs no relay fee,
///   but it makes storage the transaction's largest mass. A storage-inclusive fee pays for it, and
///   a block holds few such transactions. The maker gets it back with the order instead. It takes
///   at most `max_add` sompi, and a bid takes no more than keeps its buying power, the amount its
///   escrow funds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Absorber {
    pub output: usize,
    pub max_add: u64,
    pub pays: Option<u64>,
}

/// Checks that a 32-byte x-only key written into an output is a curve point.
///
/// The key is a maker, recipient, holder or change key. Otherwise the output is unspendable and the
/// funds are burnt.
pub fn check_key(key: &[u8; 32], what: &str) -> Result<()> {
    secp256k1::XOnlyPublicKey::from_slice(key).map(|_| ()).map_err(|_| {
        Error::Invalid(format!("{what} {} is not a valid x-only public key: the output would be unspendable", to_hex(key)))
    })
}

impl Draft {
    /// A new draft with lock time `lock_time`, the fee options and the change key.
    pub fn new(lock_time: u64, fee: &FeeOptions, change: Option<[u8; 32]>) -> Result<Draft> {
        if let Some(c) = &change {
            check_key(c, "change key")?;
        }
        let fee_rate = fee.fee_rate.unwrap_or(MIN_FEE_RATE);
        if fee_rate < MIN_FEE_RATE {
            return invalid(format!("fee rate {fee_rate} is below the relay minimum {MIN_FEE_RATE}"));
        }
        Ok(Draft {
            inputs: vec![],
            outputs: vec![],
            lock_time,
            payload: vec![],
            change,
            fee_rate,
            fee_mode: fee.fee_mode,
            covenants: vec![],
            tokens: vec![],
            pinned: BTreeSet::new(),
            absorber: None,
            refunds: vec![],
            taker_outputs: vec![],
        })
    }

    /// Adds an input spent by `plan`, with its budget role and sequence.
    pub fn add_input(&mut self, utxo: &Utxo, plan: SigPlan, role: impl Into<String>, sequence: u64) -> usize {
        self.inputs.push(DInput { utxo: utxo.clone(), plan: DPlan::Plain(plan), sequence, role: role.into() });
        self.inputs.len() - 1
    }

    /// Adds a P2PK funding input.
    pub fn add_p2pk(&mut self, k: &KeyUtxo) -> usize {
        self.add_input(&k.utxo, SigPlan::P2pk { pubkey: k.pubkey }, "p2pk", SEQUENCE_NONFINAL)
    }

    /// Adds a token input; the first token input of each token is its KCC-20 leader.
    pub fn add_token_input(&mut self, tok: &TokenUtxo, token: ([u8; 32], TemplateId), witness: Witness) -> Result<usize> {
        self.set_token(token)?;
        if tok.utxo.covenant_id != Some(token.0) {
            return invalid("token UTXO does not carry the token's covenant id");
        }
        if tok.state.family() != token.1.family() {
            return invalid(format!("a {:?} token state under the {} program", tok.state.family(), token.1.name()));
        }
        if self.inputs.iter().any(|i| i.utxo.outpoint() == tok.utxo.outpoint()) {
            return invalid("a UTXO is spent twice");
        }
        self.inputs.push(DInput {
            utxo: tok.utxo.clone(),
            plan: DPlan::Token { cov: token.0, template: token.1, state: tok.state.clone(), witness },
            sequence: SEQUENCE_NONFINAL,
            role: String::new(),
        });
        Ok(self.inputs.len() - 1)
    }

    fn set_token(&mut self, token: ([u8; 32], TemplateId)) -> Result<()> {
        if !token.1.is_token() {
            return invalid(format!("{} is not a token program", token.1.name()));
        }
        match self.tokens.iter().find(|t| t.0 == token.0) {
            None => self.tokens.push(token),
            Some(t) if *t == token => {}
            Some(_) => return invalid("one token covenant id with two different programs"),
        }
        Ok(())
    }

    /// Reserves output slot `idx` for an output filled later: outputs appended from now on skip it.
    pub fn pin_output(&mut self, idx: usize) {
        self.pinned.insert(idx);
    }

    /// Appends empty reserved slots until the next output would not land on a pinned index.
    fn skip_pinned(&mut self) {
        while self.pinned.contains(&self.outputs.len()) {
            self.outputs.push(DOutput { value: 0, spk: ScriptPublicKey::new(0, Default::default()), cov: None, token: None });
        }
    }

    /// Makes slot `idx` exist (reserving empty slots up to it); it must then be filled.
    pub fn ensure_output(&mut self, idx: usize) {
        while self.outputs.len() <= idx {
            self.outputs.push(DOutput { value: 0, spk: ScriptPublicKey::new(0, Default::default()), cov: None, token: None });
        }
    }

    /// Appends a plain output, skipping the pinned slots.
    pub fn add_output(&mut self, value: u64, spk: ScriptPublicKey, cov: Option<(u16, [u8; 32])>) -> usize {
        self.skip_pinned();
        self.outputs.push(DOutput { value, spk, cov, token: None });
        self.outputs.len() - 1
    }

    /// A terminal bid fill's refund of `value` sompi to `maker` (P2PK), for the bid at input
    /// `input`.
    ///
    /// `seal` places it at the end of the outputs (see [`Draft::refunds`]).
    pub fn add_refund(&mut self, input: usize, value: u64, maker: [u8; 32], token: [u8; 32]) {
        self.refunds.push((input, value, maker, token));
    }

    /// Reserves an output slot (positional outputs are filled after the extras are laid out).
    pub fn reserve_output(&mut self) -> usize {
        self.add_output(0, ScriptPublicKey::new(0, Default::default()), None)
    }

    /// Fills a reserved slot with a plain output.
    pub fn fill_output(&mut self, idx: usize, value: u64, spk: ScriptPublicKey, cov: Option<(u16, [u8; 32])>) {
        self.outputs[idx] = DOutput { value, spk, cov, token: None };
    }

    /// Checks a token output state against its program (family, KRON output amount range).
    fn check_token_output(token: ([u8; 32], TemplateId), state: &TokenState) -> Result<()> {
        if state.family() != token.1.family() {
            return invalid(format!("a {:?} token state under the {} program", state.family(), token.1.name()));
        }
        if state.is_covenant_owned() && state.owner() == token.0 {
            // A token UTXO owned by the token's own covenant id is unlocked by any input of the
            // token, i.e. by anyone. Never deliver there.
            return invalid("a token output owned by the token's own covenant id is spendable by anyone: refused");
        }
        if state.family() == Family::Kron && !(1..=KRON_MAX_OUTPUT_AMOUNT).contains(&state.amount()) {
            return invalid(format!(
                "KRON token outputs hold 1..={KRON_MAX_OUTPUT_AMOUNT} units (this output would hold {}): the token program rejects it",
                state.amount()
            ));
        }
        Ok(())
    }

    /// Fills a reserved slot with a token output.
    pub fn fill_token_output(&mut self, idx: usize, token: ([u8; 32], TemplateId), state: TokenState, value: u64) -> Result<()> {
        self.set_token(token)?;
        Self::check_token_output(token, &state)?;
        let spk = state.spk_with(token_template(token.1));
        self.outputs[idx] = DOutput { value, spk, cov: None, token: Some((token.0, state)) };
        Ok(())
    }

    /// Fills a reserved slot with a single-output genesis authorised by input `auth`.
    pub fn fill_genesis(
        &mut self,
        idx: usize,
        auth: usize,
        value: u64,
        spk: ScriptPublicKey,
        template: Option<TemplateId>,
    ) -> Result<[u8; 32]> {
        let outpoint =
            self.inputs.get(auth).ok_or_else(|| Error::Invalid("genesis authorising input missing".into()))?.utxo.outpoint();
        let output = TransactionOutput { value, script_public_key: spk.clone(), covenant: None };
        let id = covenant_id(outpoint, std::iter::once((idx as u32, &output))).as_bytes();
        self.outputs[idx] = DOutput { value, spk, cov: Some((auth as u16, id)), token: None };
        self.covenants.push(NewCovenant { outputs: vec![idx as u32], authorizing_input: auth as u16, covenant_id: id, template });
        Ok(id)
    }

    /// Changes the value of the single-output genesis at `idx`, and re-derives what hangs on its
    /// covenant id.
    ///
    /// The id is keyed by the output's value. The binding, the covenant record and every token
    /// output owned by the old id (the new order's custody) change, and those token states name the
    /// new id.
    fn set_genesis_value(&mut self, idx: usize, value: u64) -> Result<()> {
        let Some((auth, old)) = self.outputs[idx].cov else { return invalid("not a genesis output") };
        let outpoint = self.inputs[auth as usize].utxo.outpoint();
        let output = TransactionOutput { value, script_public_key: self.outputs[idx].spk.clone(), covenant: None };
        let id = covenant_id(outpoint, std::iter::once((idx as u32, &output))).as_bytes();
        self.outputs[idx].value = value;
        self.outputs[idx].cov = Some((auth, id));
        for c in self.covenants.iter_mut().filter(|c| c.covenant_id == old) {
            c.covenant_id = id;
        }
        let tokens = self.tokens.clone();
        for out in self.outputs.iter_mut() {
            if let Some((tok, st)) = &mut out.token {
                if st.is_covenant_owned() && st.owner() == old {
                    *st = TokenState::custody(st.family(), st.amount(), id, st.extension());
                    let program = tokens.iter().find(|t| t.0 == *tok).expect("token of an output").1;
                    out.spk = st.spk_with(token_template(program));
                }
            }
        }
        Ok(())
    }

    /// Adds a token output; it is bound to its token's leader at seal time.
    pub fn add_token_output(&mut self, token: ([u8; 32], TemplateId), state: TokenState, value: u64) -> Result<usize> {
        self.set_token(token)?;
        Self::check_token_output(token, &state)?;
        self.skip_pinned();
        let spk = state.spk_with(token_template(token.1));
        self.outputs.push(DOutput { value, spk, cov: None, token: Some((token.0, state)) });
        Ok(self.outputs.len() - 1)
    }

    /// Adds genesis outputs authorised by input `auth` as one group; returns the new covenant id.
    pub fn add_genesis(
        &mut self,
        auth: usize,
        outs: Vec<(u64, ScriptPublicKey)>,
        template: Option<TemplateId>,
    ) -> Result<(Vec<usize>, [u8; 32])> {
        self.skip_pinned();
        let first = self.outputs.len();
        let tx_outs: Vec<TransactionOutput> =
            outs.iter().map(|(v, s)| TransactionOutput { value: *v, script_public_key: s.clone(), covenant: None }).collect();
        let outpoint =
            self.inputs.get(auth).ok_or_else(|| Error::Invalid("genesis authorising input missing".into()))?.utxo.outpoint();
        let id = covenant_id(outpoint, tx_outs.iter().enumerate().map(|(k, o)| ((first + k) as u32, o))).as_bytes();
        let mut idx = vec![];
        for (v, s) in outs {
            idx.push(self.add_output(v, s, Some((auth as u16, id))));
        }
        self.covenants.push(NewCovenant {
            outputs: idx.iter().map(|i| *i as u32).collect(),
            authorizing_input: auth as u16,
            covenant_id: id,
            template,
        });
        Ok((idx, id))
    }

    /// Leader (first token input) of a token.
    fn token_leader(&self, cov: [u8; 32]) -> Option<usize> {
        self.inputs.iter().position(|i| matches!(i.plan, DPlan::Token { cov: c, .. } if c == cov))
    }

    /// Index of the input that authorises the KRON token input `own` with owner witness `w`.
    ///
    /// It is the input carrying the owner covenant id, or a P2PK input of the owner key. For an
    /// `id_type` 0 state it is the token input itself, whose signature column carries the owner's
    /// signature.
    fn kron_witness_index(&self, own: usize, state: &KronState, w: &Witness) -> Result<u8> {
        let found = match w {
            Witness::CovenantId => {
                self.inputs.iter().position(|i| matches!(i.plan, DPlan::Plain(_)) && i.utxo.covenant_id == Some(state.owner))
            }
            Witness::P2pk(_) if state.id_type == crate::family::KRON_TYPE_PUBKEY => Some(own),
            Witness::P2pk(k) => {
                self.inputs.iter().position(|i| matches!(&i.plan, DPlan::Plain(SigPlan::P2pk { pubkey }) if pubkey == k))
            }
            Witness::Borrow => return invalid("KRON tokens have no borrow path"),
            Witness::P2sh(_) => return invalid("KRON tokens have no p2sh owner"),
        };
        let idx = found.ok_or_else(|| match w {
            Witness::CovenantId => Error::Invalid(format!(
                "KRON custody token owned by {}: the owning order input is not in the transaction",
                to_hex(&state.owner)
            )),
            Witness::P2pk(k) => Error::Invalid(format!(
                "KRON tokens of {} are held by address presence: the transaction needs a P2PK input of that key (add a funding input)",
                to_hex(k)
            )),
            Witness::Borrow | Witness::P2sh(_) => Error::Invalid("KRON tokens have no borrow path".into()),
        })?;
        // The witness is one script-number byte. Indices above 127 read as negative and can never
        // authorise.
        u8::try_from(idx).ok().filter(|i| *i <= 127).ok_or_else(|| Error::Invalid(format!("KRON witness index {idx} exceeds 127")))
    }

    fn plans(&self) -> Result<Vec<SigPlan>> {
        let mut out = Vec::with_capacity(self.inputs.len());
        for (i, inp) in self.inputs.iter().enumerate() {
            out.push(match &inp.plan {
                DPlan::Plain(p) => p.clone(),
                DPlan::Token { cov, template, state: TokenState::Kcc20(state), witness } => {
                    if Some(i) == self.token_leader(*cov) {
                        let next: Vec<Kcc20State> = self
                            .outputs
                            .iter()
                            .filter_map(|o| match o.token.as_ref() {
                                Some((c, TokenState::Kcc20(st))) if c == cov => Some(st.clone()),
                                _ => None,
                            })
                            .collect();
                        SigPlan::TokenLeader { template: *template, state: state.clone(), next_states: next, witness: witness.clone() }
                    } else {
                        if *witness == Witness::Borrow {
                            return invalid(
                                "a token input on the KCC-20 borrow path must be its token's first input (the leader): a receive UTXO that is not the leader needs its owner",
                            );
                        }
                        SigPlan::TokenDelegator { template: *template, state: state.clone(), witness: witness.clone() }
                    }
                }
                DPlan::Token { cov, template, state: TokenState::Kron(state), witness } => {
                    let next: Vec<KronState> = self
                        .outputs
                        .iter()
                        .filter_map(|o| match o.token.as_ref() {
                            Some((c, TokenState::Kron(st))) if c == cov => Some(st.clone()),
                            _ => None,
                        })
                        .collect();
                    // One witness byte per token input of this token, in input order.
                    let mut witnesses = vec![];
                    let mut signed = 0;
                    for (k, j) in self.inputs.iter().enumerate() {
                        if let DPlan::Token { cov: c, state: TokenState::Kron(st), witness, .. } = &j.plan {
                            if c == cov {
                                witnesses.push(self.kron_witness_index(k, st, witness)?);
                                signed += usize::from(st.id_type == crate::family::KRON_TYPE_PUBKEY);
                            }
                        }
                    }
                    // An id_type 0 input reads its signature from the signature column. How a
                    // program indexes that column with several such inputs is not established, so
                    // an id_type 0 input is its token's only input.
                    if signed > 0 && witnesses.len() > 1 {
                        return invalid(
                            "a KRON token input of id_type 0 (a token-level signature) must be the only input of its token in the \
                             transaction",
                        );
                    }
                    let signer = match (state.id_type, witness) {
                        (crate::family::KRON_TYPE_PUBKEY, Witness::P2pk(k)) if *k == state.owner => Some(*k),
                        (crate::family::KRON_TYPE_PUBKEY, _) => {
                            return invalid("a KRON token input of id_type 0 is authorised by its owner's signature only")
                        }
                        _ => None,
                    };
                    SigPlan::KronToken { template: *template, state: state.clone(), next_states: next, witnesses, signer }
                }
            });
        }
        Ok(out)
    }

    /// Token input / output counts of one token (leader included).
    fn token_counts(&self, cov: [u8; 32]) -> (usize, usize) {
        (
            self.inputs.iter().filter(|i| matches!(i.plan, DPlan::Token { cov: c, .. } if c == cov)).count(),
            self.outputs.iter().filter(|o| o.token.as_ref().is_some_and(|t| t.0 == cov)).count(),
        )
    }

    /// Runs the fee pass and produces the unsigned transaction with its signing plan.
    ///
    /// **The change contract.** A change that would put the transaction over a block mass limit is
    /// left out and becomes fee: the builder does not refuse it. So a caller MUST bound the fee it
    /// accepts before anything is signed; every in-tree caller does (R8F1c-1, an accepted Low):
    ///
    /// | Caller | Bound |
    /// |---|---|
    /// | `kob`, every signing command | `kob-cli/src/feecap.rs` `Ceiling::violation`: an absolute ceiling no node can raise (`FEE_ABSOLUTE_MAX`, 0.5 KAS, or `--max-fee`), and 4x the lower of the two nodes' estimates (R9FC-2); applied by `violation_of` in `trade/flow.rs:80`, `recover.rs:980`, `trade/merge.rs:336`, `token.rs:783`, `token_lock.rs:381`, `:561` |
    /// | web app, through kob-wasm | `web/src/kob/decode.ts:89` `FEE_ABSOLUTE_MAX` (0.5 KAS), enforced at `:2058` |
    /// | kobd matcher | its profit gate `kobd/src/matcher/batch.rs:1032`, `:2330` (`min_profit`) and the inventory fee cap `matcher/planner.rs:361` (`max_fee`); and `check_fee_bound` in `matcher/engine.rs` (the cap also holds at the floor rate) |
    /// | kobd keepers (refund, kill, close, sweep, replace-by-fee) | `kobd/src/fee.rs` `check_fee_bound`, called before signing in `keepers/mod.rs` (every job, at every fee rate; R8FX2-1) |
    /// | kobd maintenance, lock release, withdraw | the same `check_fee_bound` in `maintenance.rs`, `keepers/lock_release.rs`, `withdraw.rs` |
    ///
    /// The matcher relies on this: a batch whose change is left out is seen as over the storage
    /// limit and retried with fewer fills.
    pub fn seal(self, budgets: &dyn Fn(&str) -> Result<u16>) -> Result<BuiltTx> {
        if self.inputs.is_empty() {
            return invalid("a transaction needs at least one input");
        }
        // An empty reserved slot, e.g. a positional slot below an IOC return, takes the change
        // output when there is one. Any other empty slot is a builder error.
        let empty = |o: &DOutput| o.token.is_none() && o.cov.is_none() && o.value == 0 && o.spk.script().is_empty();
        let gaps: Vec<usize> = self.outputs.iter().enumerate().filter(|(_, o)| empty(o)).map(|(k, _)| k).collect();
        if gaps.len() > 1 || (gaps.len() == 1 && self.change.is_none()) {
            return invalid(format!("output slot {} was reserved but never filled", gaps[0]));
        }
        let gap = gaps.first().copied();
        let mut seen = std::collections::BTreeSet::new();
        for i in &self.inputs {
            if !seen.insert((i.utxo.transaction_id, i.utxo.index)) {
                return invalid("a UTXO is spent twice");
            }
        }
        for (cov, tpl) in &self.tokens {
            let (token_ins, token_outs) = self.token_counts(*cov);
            let (max_in, max_out) = tpl.token_slots().expect("token program");
            if token_ins > max_in || token_outs > max_out {
                return invalid(format!(
                    "{} allows {max_in} token inputs / {max_out} token outputs per transaction; this needs {token_ins} / {token_outs}",
                    tpl.name()
                ));
            }
            if token_ins == 0 && token_outs > 0 {
                return invalid("token outputs without a token input");
            }
            if token_ins > 0 && token_outs == 0 {
                return invalid("KCC-20 transfers need at least one token output");
            }
        }
        // Every token output carries at least what its token program accepts, e.g. 0.5 KAS for
        // KaspaCom 0.2.5.
        for (k, o) in self.outputs.iter().enumerate() {
            let Some((cov, _)) = &o.token else { continue };
            let Some(tpl) = self.tokens.iter().find(|(c, _)| c == cov).map(|(_, t)| *t) else { continue };
            let floor = tpl.min_token_output().unwrap_or(0);
            if o.value < floor {
                return invalid(format!(
                    "token output {k} carries {} sompi; the {} token program refuses a token output below {floor} sompi",
                    o.value,
                    tpl.name()
                ));
            }
        }
        let plans = self.plans()?;

        // Roles and budgets.
        let mut roles = Vec::with_capacity(self.inputs.len());
        for (i, inp) in self.inputs.iter().enumerate() {
            let counts = match &inp.plan {
                DPlan::Token { cov, .. } => self.token_counts(*cov),
                DPlan::Plain(_) => (0, 0),
            };
            roles.push(match &plans[i] {
                SigPlan::TokenLeader { template, witness, next_states, .. } => {
                    format!("{}.leader.{}.i{}.o{}", template.name(), witness_tag(witness), counts.0, next_states.len())
                }
                SigPlan::TokenDelegator { template, witness, .. } => {
                    format!("{}.delegator.{}.i{}.o{}", template.name(), witness_tag(witness), counts.0, counts.1)
                }
                SigPlan::KronToken { template, signer, .. } => {
                    let DPlan::Token { witness, .. } = &inp.plan else { unreachable!("KRON plans come from token inputs") };
                    format!(
                        "{}.token.{}.i{}.o{}",
                        template.name(),
                        match (witness, signer) {
                            (Witness::CovenantId, _) => "covid",
                            (Witness::P2pk(_), Some(_)) => "sig",
                            (Witness::P2pk(_), None) => "addr",
                            (Witness::Borrow, _) => "borrow",
                            (Witness::P2sh(_), _) => "p2sh",
                        },
                        counts.0,
                        counts.1
                    )
                }
                _ => inp.role.clone(),
            });
        }
        let mut budget_values = Vec::with_capacity(roles.len());
        for r in &roles {
            budget_values.push(budgets(r)?);
        }

        // Transaction with placeholder signatures (identical sizes).
        let entries: Vec<UtxoEntry> = self.inputs.iter().zip(&plans).map(|(i, p)| i.utxo.entry(p.spk())).collect();
        let token_binding = |o: &DOutput| -> Option<CovenantBinding> {
            if let Some((cov, _)) = &o.token {
                let leader = self.token_leader(*cov).expect("checked: every token output has a token input");
                Some(CovenantBinding { authorizing_input: leader as u16, covenant_id: Hash::from_bytes(*cov) })
            } else {
                o.cov.map(|(a, c)| CovenantBinding { authorizing_input: a, covenant_id: Hash::from_bytes(c) })
            }
        };
        let mut outputs: Vec<TransactionOutput> = self
            .outputs
            .iter()
            .filter(|o| !empty(o))
            .map(|o| TransactionOutput { value: o.value, script_public_key: o.spk.clone(), covenant: token_binding(o) })
            .collect();
        // Refund outputs close the transaction, at output M - 1 - i for the bid at input i. The
        // bids are inputs 0..k, so the refund of input 0 is the last output. The covenants also
        // refuse a slot that is the positional output of another order input, i.e. a covenant input
        // that is not a token input. Spare outputs to the change key move the slots up until none
        // is.
        let mut sorted_refunds = self.refunds.clone();
        sorted_refunds.sort_by_key(|r| std::cmp::Reverse(r.0));
        let tail_n = sorted_refunds.len();
        if sorted_refunds.iter().enumerate().any(|(k, r)| r.0 != tail_n - 1 - k) {
            return invalid("terminal bid fills with a refund must be the first inputs of the transaction");
        }
        // The covenants let a refund slot sit only on a plain key input or an input of the bid's
        // own token.
        let claimed = |at: usize, token: &[u8; 32]| -> bool {
            self.inputs.get(at).is_some_and(|i| i.utxo.covenant_id.is_some_and(|c| c != *token))
        };
        let refund_slot_taken = |m: usize| sorted_refunds.iter().any(|(i, _, _, token)| claimed(m - 1 - i, token));
        if tail_n > 0 {
            let spare = self.change.ok_or_else(|| Error::Invalid("refunds need a change key".into()))?;
            let mut m_est = outputs.len() + tail_n + usize::from(self.change.is_some());
            let mut spares = 0;
            while refund_slot_taken(m_est) {
                if spares == 8 {
                    return invalid("no layout puts the bids' refund outputs clear of the other orders' positional outputs");
                }
                outputs.insert(
                    outputs.len(),
                    TransactionOutput { value: REFUND_MIN, script_public_key: p2pk_spk(&spare), covenant: None },
                );
                spares += 1;
                m_est += 1;
            }
            for (_, value, maker, _) in &sorted_refunds {
                outputs.push(TransactionOutput { value: *value, script_public_key: p2pk_spk(maker), covenant: None });
            }
        }
        // The change output goes in the empty slot if there is one, else before the refunds.
        let with_change = |outs: &mut Vec<TransactionOutput>, o: TransactionOutput| -> usize {
            match gap {
                Some(k) => {
                    outs.insert(k, o);
                    k
                }
                None => {
                    let at = outs.len() - tail_n;
                    outs.insert(at, o);
                    at
                }
            }
        };
        let dummy_sig = [[0u8; 64].as_slice(), &[SIGHASH_ALL]].concat();
        let mut inputs = Vec::with_capacity(self.inputs.len());
        for ((inp, plan), budget_value) in self.inputs.iter().zip(&plans).zip(&budget_values) {
            let sigscript = plan.sigscript(plan.signer().map(|_| dummy_sig.as_slice()))?;
            inputs.push(TransactionInput::new_with_compute_budget(inp.utxo.outpoint(), sigscript, inp.sequence, *budget_value));
        }
        // checked: input amounts are the node's and the counterparties' (R8F1c-3)
        let total_in = entries
            .iter()
            .try_fold(0u64, |a, e| a.checked_add(e.amount))
            .ok_or_else(|| Error::Invalid("the input amounts overflow".into()))?;
        let fixed_out = outputs
            .iter()
            .try_fold(0u64, |a, o| a.checked_add(o.value))
            .ok_or_else(|| Error::Invalid("the output values overflow".into()))?;
        if fixed_out > total_in {
            return Err(Error::InsufficientFunds { need: fixed_out, have: total_in });
        }
        let slack = total_in - fixed_out;
        let build_tx = |outs: Vec<TransactionOutput>| {
            Transaction::new(1, inputs.clone(), outs, self.lock_time, SUBNETWORK_ID_NATIVE, 0, self.payload.clone())
        };
        let fee_of = |tx: &Transaction| target_fee(&masses(tx, &entries), self.fee_rate, self.fee_mode);
        let fee_without = fee_of(&build_tx(outputs.clone()));
        let mut change_output = None;
        // The absorber's position among the final outputs, where empty reserved slots are not
        // outputs. A transaction with a reserved gap needs its change output there, and then has no
        // absorber.
        let absorber = match (self.absorber, gap) {
            (Some(a), None) => Some((a, a.output - self.outputs[..a.output].iter().filter(|o| empty(o)).count())),
            _ => None,
        };
        // Fixed point of the absorber's value, `base + slack − fee`, from the upper bound. Storage
        // mass moves with the value.
        let absorbed = |outs: &[TransactionOutput], at: usize, slack: u64, floor: u64| -> Option<Vec<TransactionOutput>> {
            let base = outs[at].value;
            let mut v = (base + slack).checked_sub(fee_of(&build_tx(outs.to_vec())))?;
            for _ in 0..32 {
                let mut o = outs.to_vec();
                o[at].value = v;
                let next = (base + slack).checked_sub(fee_of(&build_tx(o.clone())))?;
                if next >= v {
                    return (v >= floor).then_some(o);
                }
                v = next;
            }
            None
        };
        if let Some((a, at)) = absorber.filter(|(a, _)| a.pays.is_some()) {
            // The order pays the fee out of its own value, with no funding and no change.
            let floor = a.pays.expect("pays");
            match absorbed(&outputs, at, slack, floor) {
                Some(o) => outputs = o,
                None => {
                    let need = fixed_out + fee_without - outputs[at].value + floor;
                    return Err(Error::InsufficientFunds { need, have: total_in });
                }
            }
        } else if let Some(pk) = self.change {
            // Fixed point c = slack − fee(c). fee(c) falls as c grows (storage mass ∝ 1/c), so
            // iterating from the upper bound converges from above or goes negative.
            let spk = p2pk_spk(&pk);
            let mut c = slack.saturating_sub(fee_without);
            let mut ok = false;
            for _ in 0..32 {
                if c == 0 {
                    break;
                }
                let mut outs = outputs.clone();
                with_change(&mut outs, TransactionOutput { value: c, script_public_key: spk.clone(), covenant: None });
                let fee = fee_of(&build_tx(outs));
                let next = slack.saturating_sub(fee);
                if next == c {
                    ok = true;
                    break;
                }
                if next > c {
                    // This cannot happen with a monotone fee. Keep the smaller, safe value.
                    ok = true;
                    break;
                }
                c = next;
            }
            if !ok {
                // R9FA-I5: near the double root of c = slack − fee(c) the iteration above converges too slowly to finish
                // in 32 steps (with fee ~ b / c it needs about c / n steps at the double root), and the whole slack would
                // go to the fee although a change fits. The changes that fit (c + fee(c) <= slack) form an interval
                // around half of `slack − fee_without` (the roots' midpoint), so when that midpoint fits, the largest
                // change that fits is found by bisection; when it does not, no change fits.
                let fits = |c: u64| {
                    let mut outs = outputs.clone();
                    with_change(&mut outs, TransactionOutput { value: c, script_public_key: spk.clone(), covenant: None });
                    c.checked_add(fee_of(&build_tx(outs))).is_some_and(|t| t <= slack)
                };
                let top = slack.saturating_sub(fee_without);
                let mid = top / 2;
                if mid > 0 && fits(mid) {
                    let (mut lo, mut hi) = (mid, top + 1);
                    while hi - lo > 1 {
                        let m = lo + (hi - lo) / 2;
                        if fits(m) {
                            lo = m;
                        } else {
                            hi = m;
                        }
                    }
                    c = lo;
                    ok = true;
                }
            }
            if ok && c > 0 {
                // The relay floor does not price storage mass, so nothing else keeps a small change
                // output (storage mass ~ 10^12 / value) from pushing the transaction over the block
                // storage limit. Such a change is folded into the fee instead.
                let mut outs = outputs.clone();
                with_change(&mut outs, TransactionOutput { value: c, script_public_key: spk.clone(), covenant: None });
                let mass_report = masses(&build_tx(outs), &entries);
                // A tiny change, whose own storage mass (KIP-9 C / value) would exceed the fee
                // mass, goes into the absorber instead if it fits.
                let tiny = mass_params().storage_mass_parameter / c > mass_report.fee_mass;
                let folded = absorber
                    .filter(|_| tiny)
                    .and_then(|(a, at)| absorbed(&outputs, at, slack, 0).filter(|o| o[at].value - outputs[at].value <= a.max_add));
                if let Some(o) = folded {
                    let (a, at) = absorber.expect("folded");
                    if self.covenants.iter().any(|c| c.outputs == [a.output as u32]) {
                        // A genesis output's value is part of its covenant id, and the id owns the
                        // order's custody. Re-derive both with the new value and seal again without
                        // a change output. The fixed point left nothing over, and any rounding goes
                        // to the fee.
                        let value = o[at].value;
                        let mut draft = self;
                        draft.set_genesis_value(a.output, value)?;
                        draft.absorber = None;
                        draft.change = None;
                        return draft.seal(budgets);
                    }
                    outputs = o;
                } else if mass_report.within_block_limits() {
                    let at = with_change(&mut outputs, TransactionOutput { value: c, script_public_key: spk, covenant: None });
                    change_output = Some(at as u32);
                }
            }
        }
        if let (Some(k), None) = (gap, change_output) {
            return invalid(format!("output slot {k} was reserved but never filled (no change output to put there)"));
        }
        let paid_by_absorber = absorber.is_some_and(|(a, _)| a.pays.is_some());
        if change_output.is_none() && !paid_by_absorber && slack < fee_without {
            return Err(Error::InsufficientFunds { need: fixed_out + fee_without, have: total_in });
        }
        if tail_n > 0 && refund_slot_taken(outputs.len()) {
            return invalid("a refund output of a bid fill would sit at the positional output of another order input");
        }
        let tx = build_tx(outputs);
        let report = masses(&tx, &entries);
        tx.set_storage_mass(report.storage);
        let report = masses(&tx, &entries);
        if report.storage > BLOCK_STORAGE_LIMIT {
            // KIP-9: a small output's storage mass is ~ storage_mass_parameter × plurality² /
            // value. Name the outputs whose own storage mass exceeds the limit: a plain output
            // below DUST_OUTPUT_MIN, or one with a covenant id below COVENANT_OUTPUT_MIN.
            let dust: Vec<String> = tx
                .outputs
                .iter()
                .enumerate()
                .filter(|(_, o)| output_storage_mass(o) > BLOCK_STORAGE_LIMIT)
                .map(|(k, o)| format!("output {k} ({} sompi)", o.value))
                .collect();
            if dust.is_empty() {
                // No output is dust on its own, but the many small covenant outputs (each
                // `4 × 10^12 / value`) add up.
                return invalid(format!(
                    "the transaction's storage mass {} exceeds the block limit {BLOCK_STORAGE_LIMIT} (KIP-9): its covenant outputs are too small in total, so it could never be mined; fill fewer orders in one transaction or use a larger carrier",
                    report.storage
                ));
            }
            return invalid(format!(
                "dust payout: {} below {DUST_OUTPUT_MIN} sompi ({COVENANT_OUTPUT_MIN} with a covenant id); the transaction's storage mass {} exceeds the block limit {BLOCK_STORAGE_LIMIT} (KIP-9), so it could never be mined",
                dust.join(", "),
                report.storage
            ));
        }
        let fee = total_in - tx.outputs.iter().map(|o| o.value).sum::<u64>();
        let min = target_fee(&report, self.fee_rate, self.fee_mode);
        if fee < min {
            return Err(Error::InsufficientFunds { need: total_in - fee + min, have: total_in });
        }

        // Unsigned transaction and sign requests.
        let mut unsigned = tx.clone();
        for i in unsigned.inputs.iter_mut() {
            i.signature_script.clear();
        }
        let mut sign = vec![];
        for (i, p) in plans.iter().enumerate() {
            if let Some(pk) = p.signer() {
                sign.push(SignRequest {
                    input_index: i,
                    pubkey: pk,
                    sighash_type: SIGHASH_ALL,
                    sighash: sighash(&unsigned, &entries, i),
                    redeem_script: p.redeem(),
                });
            }
        }
        // The taker's token outputs where the sealed transaction has them: the draft's outputs keep their order (the
        // change takes a reserved slot or comes after them, spares and refunds close the transaction), so each is found
        // by its value and script public key, which holds its token state, from where the previous one was.
        let mut taker_token_outputs = Vec::with_capacity(self.taker_outputs.len());
        let mut from = 0usize;
        for d in &self.taker_outputs {
            let Some(want) = self.outputs.get(*d) else { continue };
            if let Some(j) = (from..unsigned.outputs.len())
                .find(|j| unsigned.outputs[*j].value == want.value && unsigned.outputs[*j].script_public_key == want.spk)
            {
                taker_token_outputs.push(j as u32);
                from = j + 1;
            }
        }
        let tx = TxJson::from_tx(&unsigned, &entries);
        // R9FB2-1: a bound output that is not a genesis this draft creates continues its authorising input's covenant
        // id. When that id (the node's word) is the genesis id of the output's group, the output would start a new
        // covenant on chain and end the order: refused, for every builder.
        let created: std::collections::BTreeSet<u32> = self.covenants.iter().flat_map(|c| c.outputs.iter().copied()).collect();
        for (o, out) in tx.outputs.iter().enumerate() {
            if let Some(c) = out.covenant.as_ref().filter(|_| !created.contains(&(o as u32))) {
                crate::payload::check_continues(&tx, o, c.covenant_id).map_err(|e| Error::Invalid(e.to_string()))?;
            }
        }
        Ok(BuiltTx {
            tx,
            plans,
            roles,
            sign,
            fee: FeeReport { fee, min_fee: min, fee_rate: self.fee_rate, fee_mode: self.fee_mode, mass: report, change_output },
            covenants: self.covenants,
            taker_token_outputs,
        })
    }
}

fn witness_tag(w: &Witness) -> &'static str {
    match w {
        Witness::CovenantId => "covid",
        Witness::P2pk(_) => "p2pk",
        Witness::Borrow => "borrow",
        Witness::P2sh(_) => "p2sh",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TokenState;

    /// R9FA-I5: in priority mode at the floor rate the change fixed point c = slack − fee(c), fee ~ 100 x 10^12 / c,
    /// has a double root at a slack of 0.2 KAS. Just above it the 32 iterations did not converge and the whole slack went
    /// to the fee (a slack of 0.20 to 0.2025 KAS lost about 0.1 KAS). Now a change is kept from the first slack where one
    /// fits, the fee is the change's own fee to within a sompi or so, and below it no change fits.
    #[test]
    fn the_priority_fixed_point_keeps_a_change_near_its_double_root() {
        let fee = FeeOptions { fee_rate: Some(100), fee_mode: FeeMode::Priority };
        let pk = pubkey_of(&[0x11; 32]).unwrap();
        for s in (19_950_000u64..20_300_000).step_by(25_000) {
            let mut d = Draft::new(0, &fee, Some(pk)).unwrap();
            let u = Utxo { transaction_id: [7; 32], index: 0, amount: 100 * 100_000_000, block_daa_score: 0, covenant_id: None };
            d.add_input(&u, SigPlan::P2pk { pubkey: pk }, "in", 0);
            d.add_output(100 * 100_000_000 - s, crate::script::p2pk_spk(&pk), None);
            let b = d.seal(&|_| Ok(0)).unwrap();
            if s < 20_000_000 {
                assert_eq!((b.fee.change_output, b.fee.fee), (None, s), "{s}: no change fits");
                continue;
            }
            let c = b.tx.outputs[b.fee.change_output.expect("a change fits") as usize].value;
            assert_eq!(c + b.fee.fee, s, "{s}");
            // the fee is what that change costs (100 sompi per gram on its storage mass, 10^12 / c), to within a few sompi
            let own = 100 * (1_000_000_000_000 / c);
            assert!(b.fee.fee >= own && b.fee.fee <= own + 2_000, "{s}: fee {} for a change of {c}", b.fee.fee);
        }
    }

    /// A token UTXO owned by the token's own covenant id is unlocked by any input of the token.
    ///
    /// The owner is owner_scheme 4 or KRON id_type 2. Anyone can therefore spend it, and no builder
    /// may create one.
    #[test]
    fn no_token_output_owned_by_its_own_covenant_id() {
        let fee = FeeOptions::default();
        for (tpl, fam) in [(TemplateId::Kcc20Ref8x8, Family::Kcc20), (TemplateId::KronToken2433, Family::Kron)] {
            let tok = [0x70; 32];
            let mut d = Draft::new(0, &fee, None).unwrap();
            let own = TokenState::custody(fam, 5, tok, [0; 32]);
            let e = d.add_token_output((tok, tpl), own.clone(), 1_000).unwrap_err();
            assert!(e.to_string().contains("own covenant id"), "{e}");
            let at = d.reserve_output();
            assert!(d.fill_token_output(at, (tok, tpl), own, 1_000).is_err());
            // Any other covenant owner, e.g. an order's custody, and a key owner are fine.
            assert!(d.add_token_output((tok, tpl), TokenState::custody(fam, 5, [0x71; 32], [0; 32]), 1_000).is_ok());
            assert!(d.add_token_output((tok, tpl), TokenState::user(fam, 5, [0x72; 32], [0; 32]), 1_000).is_ok());
        }
    }

    /// Only a KCC-20 leader takes the borrow path (a top-up's receive UTXO, `Witness::Borrow`): the
    /// leader's witness is the path byte alone, no signature is requested, its role names the path,
    /// and a delegate on the borrow path is refused.
    #[test]
    fn the_borrow_path_is_the_kcc20_leaders_only() {
        let fee = FeeOptions::default();
        let tok = ([0x70; 32], TemplateId::Kcc20Ref);
        let utxo =
            |tag: u8| Utxo { transaction_id: [tag; 32], index: 0, amount: 100_000_000, block_daa_score: 1, covenant_id: Some(tok.0) };
        let (maker, seller) = ([0x11; 32], [0x12; 32]);
        let mut guard = [0u8; 32];
        guard[0] = 5;
        let recv = TokenUtxo { utxo: utxo(1), state: TokenState::user(Family::Kcc20, 10, maker, [0; 32]).with_borrow((1, guard)) };
        let sold = TokenUtxo { utxo: utxo(2), state: TokenState::user(Family::Kcc20, 6, seller, [0; 32]) };
        let funding = KeyUtxo { utxo: Utxo { covenant_id: None, ..utxo(3) }, pubkey: seller };
        let draft = |first: (&TokenUtxo, Witness), second: (&TokenUtxo, Witness)| {
            let mut d = Draft::new(0, &fee, Some(seller)).unwrap();
            d.add_token_input(first.0, tok, first.1).unwrap();
            d.add_token_input(second.0, tok, second.1).unwrap();
            d.add_p2pk(&funding);
            d.add_token_output(tok, recv.state.with_amount(16), 100_000_000).unwrap();
            d.seal(&|_: &str| Ok(1))
        };
        let b = draft((&recv, Witness::Borrow), (&sold, Witness::P2pk(seller))).expect("the receive UTXO leads on the borrow path");
        assert!(matches!(&b.plans[0], SigPlan::TokenLeader { witness: Witness::Borrow, .. }));
        assert_eq!(b.plans[0].signer(), None);
        assert_eq!(b.roles[0], "KCC20Ref.leader.borrow.i2.o1");
        assert_eq!(b.plans[0].sigscript(None).unwrap(), b.plans[0].sigscript(Some(&[0; 65])).unwrap(), "nobody signs");
        let e = draft((&sold, Witness::P2pk(seller)), (&recv, Witness::Borrow)).unwrap_err().to_string();
        assert!(e.contains("first input (the leader)"), "{e}");
    }

    /// An output with a covenant id (an order continuation, a token output) takes two KIP-9 storage
    /// units.
    ///
    /// The least value whose own storage mass fits the block limit is four times the plain dust
    /// bound, 0.08 KAS.
    #[test]
    fn a_covenant_output_needs_four_times_the_plain_dust_bound() {
        assert_eq!(COVENANT_OUTPUT_MIN, 8_000_000);
        assert_eq!(COVENANT_OUTPUT_MIN, 4 * DUST_OUTPUT_MIN);
        let out = |value: u64, cov: bool| TransactionOutput {
            value,
            script_public_key: crate::script::p2sh_spk(&[0x51; 40]),
            covenant: cov.then(|| CovenantBinding { authorizing_input: 0, covenant_id: Hash::from_bytes([7; 32]) }),
        };
        // Consensus rounds each output's mass down, so the exact thresholds are a few sompi below
        // the round bounds.
        assert!(output_storage_mass(&out(COVENANT_OUTPUT_MIN, true)) <= BLOCK_STORAGE_LIMIT);
        assert!(output_storage_mass(&out(COVENANT_OUTPUT_MIN - 16, true)) > BLOCK_STORAGE_LIMIT);
        assert!(output_storage_mass(&out(COVENANT_OUTPUT_MIN - 1, false)) <= BLOCK_STORAGE_LIMIT / 3);
        assert!(output_storage_mass(&out(DUST_OUTPUT_MIN, false)) <= BLOCK_STORAGE_LIMIT);
        assert!(output_storage_mass(&out(DUST_OUTPUT_MIN - 4, false)) > BLOCK_STORAGE_LIMIT);
        assert_eq!(output_storage_mass(&out(0, true)), u64::MAX);
    }

    /// The change contract of `seal` (R8F1c-1, accepted): a change whose output would put the transaction over the
    /// block storage limit is left out and becomes fee, which every caller bounds by its own fee ceiling. A change that
    /// fits is kept. R8F1c-4: a local signature signs the recomputed digest.
    #[test]
    fn a_change_that_does_not_fit_becomes_fee_for_the_caller_to_bound() {
        let fee = FeeOptions::default();
        let sk = [0x41u8; 32];
        let key = pubkey_of(&sk).unwrap();
        let spk = p2pk_spk(&[0x22; 32]);
        // an output whose own storage mass is just under the block limit, as a counterparty's values can make it
        let near = DUST_OUTPUT_MIN + 100;
        let build = |total: u64| {
            let mut d = Draft::new(0, &fee, Some(key)).unwrap();
            d.add_p2pk(&KeyUtxo {
                utxo: Utxo { transaction_id: [3; 32], index: 0, amount: total, block_daa_score: 1, covenant_id: None },
                pubkey: key,
            });
            d.add_output(near, spk.clone(), None);
            d.add_output(98 * 100_000_000, spk.clone(), None);
            d.seal(&|_: &str| Ok(1))
        };
        // one KAS of change does not fit next to it: left out, the whole slack is the fee (a caller's ceiling refuses it)
        let b = build(near + 99 * 100_000_000).unwrap();
        assert_eq!((b.fee.change_output, b.fee.fee), (None, 100_000_000));
        // without that output the change fits and is kept
        let mut d = Draft::new(0, &fee, Some(key)).unwrap();
        d.add_p2pk(&KeyUtxo {
            utxo: Utxo { transaction_id: [3; 32], index: 0, amount: 99 * 100_000_000, block_daa_score: 1, covenant_id: None },
            pubkey: key,
        });
        d.add_output(98 * 100_000_000, spk.clone(), None);
        assert!(d.seal(&|_: &str| Ok(1)).unwrap().fee.change_output.is_some());
        // R8F1c-4: the digest a local signature signs is this transaction's, recomputed; a stored one of another is refused
        let keys: BTreeMap<[u8; 32], [u8; 32]> = [(key, sk)].into_iter().collect();
        assert_eq!(sign_locally(&b, &keys).unwrap().len(), 1);
        let mut bad = b.clone();
        bad.sign[0].sighash[0] ^= 1;
        assert!(matches!(sign_locally(&bad, &keys), Err(Error::Signature { .. })));
    }
}
