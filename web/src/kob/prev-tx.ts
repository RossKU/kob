// Previous transactions: the transaction that created the output an input spends, in the fields
// its id commits to (kob-protocol `prev_tx`).
//
// A wallet signature binds of an input it does not sign only the outpoint. The UTXO entry at that
// outpoint copies its amount, script public key and covenant id from the creating output, and the
// version 1 id commits to all three. So whoever holds the creating transaction recomputes its id
// with kob-wasm `prevOutput`, compares it with the outpoint, and reads the entry as a fact. The id
// does not commit to the DAA score of the accepting block.
import type { Hex, ProofTx, TxJson } from './types';

/** The most previous transactions one request carries. */
export const MAX_PREV_TXS = 64;

/**
 * A transaction of kob-wasm's safe JSON in the fields its id commits to. Its signature scripts,
 * sig-op counts, compute budgets and mass are left out, because the id does not commit to them.
 */
export function proofTxOf(tx: Pick<TxJson, 'version' | 'inputs' | 'outputs' | 'lockTime' | 'subnetworkId' | 'gas' | 'payload'>): ProofTx {
  return {
    version: tx.version,
    inputs: tx.inputs.map((i) => ({ transactionId: i.transactionId, index: i.index, sequence: String(i.sequence) })),
    outputs: tx.outputs.map((o) => ({
      value: String(o.value),
      scriptPublicKey: { version: parseInt(o.scriptPublicKey.slice(0, 4), 16), script: o.scriptPublicKey.slice(4) },
      covenant: o.covenant ? { authorizingInput: o.covenant.authorizingInput, covenantId: o.covenant.covenantId } : null,
    })),
    lockTime: String(tx.lockTime),
    subnetworkId: tx.subnetworkId,
    gas: String(tx.gas),
    payload: tx.payload,
  };
}

/** The previous transactions of a request, keyed by the transaction id each is given for. */
export type PrevTxs = Record<Hex, ProofTx>;

/** Whether an output is a plain P2PK payment (Schnorr or ECDSA), which is spent with a signature. */
function isPlainPayment(o: ProofTx['outputs'][number]): boolean {
  if (o.covenant) return false;
  const s = o.scriptPublicKey.script;
  return o.scriptPublicKey.version === 0 && ((s.length === 68 && s.startsWith('20') && s.endsWith('ac')) || (s.length === 70 && s.startsWith('21') && s.endsWith('ab')));
}

/**
 * The indices of the outputs of `tx` that may be spent without a signature: every output but a
 * plain payment. An order, a custody, a token or a lock coin is one.
 */
export function unsignedOutputs(tx: ProofTx): number[] {
  return tx.outputs.flatMap((o, i) => (isPlainPayment(o) ? [] : [i]));
}
