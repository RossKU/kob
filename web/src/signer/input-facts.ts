// The facts of the inputs the wallet does not sign, read from their previous transactions.
//
// Of an input it does not sign, the wallet's signature binds only the outpoint. What the app
// claims for the UTXO there (`built.tx.inputs[i].utxo`) is its word. For such an input the app may
// give the previous transaction, the one whose output the outpoint names (kob/prev-tx.ts). The
// frame recomputes its id with kob-wasm `prevOutput`, requires it to be the outpoint's transaction
// id, and reads output `index`. Its KAS value, script public key and covenant id are then facts,
// and every one of them must equal the claim. A previous transaction that does not match is a
// refusal, never a fallback to the claim.
//
// The previous transaction binds the UTXO entry but its DAA score. It does not bind which entry of
// the script the app spends the input through, nor whether the UTXO is still unspent.
import { formatKas } from '../kob/units';
import { MAX_PREV_TXS, type PrevTxs } from '../kob/prev-tx';
import type { BuiltTx, PrevOutput } from '../kob/types';
import type { KobWasm } from '../kob/wasm';
import { t } from '../i18n';

/**
 * Whether the frame refuses an input it does not sign when no previous transaction shows what it
 * holds. Off, such an input is judged on the app's claim, under the closed list of
 * signer/shapes.ts `unsignedNotAdmitted`.
 */
export const PREV_TX_REQUIRED = false;

/** What the frame found of the inputs the wallet does not sign. */
export type InputFacts =
  /** Every previous transaction given matches. `verified` and `unverified` split the unsigned inputs. */
  | { ok: true; verified: number[]; unverified: number[] }
  /** A previous transaction does not match, or one is missing where it is required. */
  | { ok: false; reason: string };

/**
 * Checks the previous transactions `prevTxs` of `built` against what it claims.
 *
 * Every input whose outpoint's transaction id has an entry is checked, signed or not:
 * - the entry's recomputed id is that transaction id;
 * - it has an output at the input's index;
 * - that output's KAS value, script public key and covenant id equal the claimed UTXO entry, hex
 *   for hex in the lower case the module writes.
 *
 * An entry that no input spends refuses too. With `required`, so does an unsigned input with no
 * entry.
 */
export function inputFacts(kob: Pick<KobWasm, 'prevOutput'>, built: BuiltTx, prevTxs: PrevTxs | undefined, required = PREV_TX_REQUIRED): InputFacts {
  const refuse = (reason: string): InputFacts => ({ ok: false, reason });
  const given = new Map(Object.entries(prevTxs ?? {}));
  if (given.size > MAX_PREV_TXS) return refuse(t('signer.prevTx.tooMany', { count: given.size, max: MAX_PREV_TXS }));
  const signed = new Set(built.sign.map((s) => s.inputIndex));
  const spent = new Set<string>();
  const verified: number[] = [];
  const unverified: number[] = [];
  for (const [i, inp] of built.tx.inputs.entries()) {
    const txid = inp.transactionId;
    spent.add(txid);
    const prev = given.get(txid);
    if (!prev) {
      if (!signed.has(i)) unverified.push(i);
      continue;
    }
    let fact: PrevOutput;
    try {
      fact = kob.prevOutput(prev, inp.index);
    } catch (e) {
      // The module's own text names a missing output. Any other failure is an unreadable input.
      const missing = e instanceof Error && /no output/.test(e.message);
      return refuse(missing ? t('signer.prevTx.noOutput', { input: i, index: inp.index, txid }) : t('signer.prevTx.unreadable', { input: i }));
    }
    if (fact.transactionId !== txid) return refuse(t('signer.prevTx.otherId', { input: i, got: fact.transactionId, txid }));
    const claimed = inp.utxo;
    if (BigInt(fact.value) !== BigInt(claimed.amount)) {
      return refuse(t('signer.prevTx.amount', { input: i, claimed: formatKas(BigInt(claimed.amount)), fact: formatKas(BigInt(fact.value)) }));
    }
    if (fact.scriptPublicKey !== claimed.scriptPublicKey) {
      return refuse(t('signer.prevTx.script', { input: i, claimed: claimed.scriptPublicKey, fact: fact.scriptPublicKey }));
    }
    const claimedCov = claimed.covenantId ?? null;
    if (fact.covenantId !== claimedCov) {
      const none = t('signer.prevTx.noCovenant');
      return refuse(t('signer.prevTx.covenant', { input: i, claimed: claimedCov ?? none, fact: fact.covenantId ?? none }));
    }
    if (!signed.has(i)) verified.push(i);
  }
  for (const txid of given.keys()) if (!spent.has(txid)) return refuse(t('signer.prevTx.unused', { txid }));
  if (required && unverified.length > 0) return refuse(t('signer.prevTx.required', { inputs: unverified.join(', ') }));
  return { ok: true, verified, unverified };
}
