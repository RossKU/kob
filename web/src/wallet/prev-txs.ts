// The previous transactions the private-key signer is given (kob/prev-tx.ts, signer/input-facts.ts).
//
// Of an input the wallet does not sign, the frame reads what it holds only from the transaction
// that created it. Before the frame is asked, the app collects that transaction for every such
// input. It has two sources, in this order:
//
// - What this page holds: the transactions it had signed (`remember`) and earlier answers of the
//   index. A transaction under an id never changes, so a held one never goes stale. It covers an
//   output the index has not seen yet, such as a cancel right after the place or the next step of
//   a chain.
// - The index (`GET /v1/txs?ids=`), at most `MAX_TXS_BATCH` ids per request, all of one request in
//   one. An id the index answers `deferred` (its answer's size cap) is asked again, at most
//   `DEFERRED_ROUNDS` times.
//
// Nothing else is asked, the node included. Every transaction is held only once its id recomputes
// (kob-wasm `prevOutput`) to the id it is held under, so a wrong answer of the index is never kept
// or passed on. The frame checks every one again.
import { MAX_TXS_BATCH, type IndexerApi } from '../data/indexer';
import { MAX_PREV_TXS, proofTxOf, type PrevTxs } from '../kob/prev-tx';
import { MAX_PREV_TXS_JSON } from '../signer/protocol';
import type { BuiltTx, Hex, ProofTx, TxJson } from '../kob/types';
import type { KobWasm } from '../kob/wasm';
import { t } from '../i18n';
import { WalletError } from './types';

/** How often an id the index answered `deferred` is asked again, at most. */
export const DEFERRED_ROUNDS = 2;

/** How many transactions the page holds at most. The oldest go first. */
export const HELD_MAX = 512;

/** Why a previous transaction could not be had, as `WalletError.code`. */
export type PrevTxFailure = 'prev-tx-pending' | 'prev-tx-unkept' | 'prev-tx-spent' | 'prev-tx-unreachable' | 'prev-tx-too-many';

/** The words of a failure: what happened, that nothing was signed, and what the user can do. */
export const prevTxText = (failure: PrevTxFailure): string => t(`issues.signflow.${failure}`);

/** The failure of a collection. Its message is `prevTxText` of its code. */
export class PrevTxError extends WalletError {
  readonly failure: PrevTxFailure;
  /** The transaction ids that could not be had, each with the index's code or `network`. */
  readonly missing: { txid: Hex; code: string }[];
  constructor(failure: PrevTxFailure, missing: { txid: Hex; code: string }[] = []) {
    super(failure, prevTxText(failure));
    this.name = 'PrevTxError';
    this.failure = failure;
    this.missing = missing;
  }
}

/** What `createPrevTxSource` needs. */
export interface PrevTxSourceDeps {
  kob: Pick<KobWasm, 'prevOutput'>;
  /** The index in use, or null when there is none. */
  index: () => Pick<IndexerApi, 'txs'> | null;
}

/** The page's source of previous transactions. */
export interface PrevTxSource {
  /** Holds `tx`, a transaction this page built, under its recomputed id. */
  remember(tx: Pick<TxJson, 'version' | 'inputs' | 'outputs' | 'lockTime' | 'subnetworkId' | 'gas' | 'payload'>): void;
  /**
   * The previous transactions of every input of `built` that it asks no signature for, keyed by
   * the lower-case transaction id. Empty when there is no such input. It throws a
   * `PrevTxError` when one cannot be had.
   */
  collect(built: Pick<BuiltTx, 'tx' | 'sign'>): Promise<PrevTxs>;
  /** How many transactions are held, for tests. */
  held(): number;
}

/** The lower-case ids of the transactions whose outputs `built` spends without a signature. */
export function unsignedParents(built: Pick<BuiltTx, 'tx' | 'sign'>): Map<Hex, number> {
  const signed = new Set(built.sign.map((s) => s.inputIndex));
  const out = new Map<Hex, number>();
  built.tx.inputs.forEach((inp, i) => {
    const id = inp.transactionId.toLowerCase();
    if (!signed.has(i) && !out.has(id)) out.set(id, inp.index);
  });
  return out;
}

/** `txs`, unless they are more than one message to the frame carries (signer/protocol.ts). */
function sized(txs: PrevTxs): PrevTxs {
  if (JSON.stringify(txs).length > MAX_PREV_TXS_JSON) throw new PrevTxError('prev-tx-too-many');
  return txs;
}

/** Creates the page's source. It holds nothing at first. */
export function createPrevTxSource(deps: PrevTxSourceDeps): PrevTxSource {
  const held = new Map<Hex, ProofTx>();
  const hold = (id: Hex, tx: ProofTx) => {
    held.delete(id);
    held.set(id, tx);
    while (held.size > HELD_MAX) held.delete(held.keys().next().value!);
  };
  /** Whether `tx` recomputes to `id` and has an output at `index`. */
  const isTx = (tx: ProofTx, id: Hex, index: number): boolean => {
    try {
      return deps.kob.prevOutput(tx, index).transactionId.toLowerCase() === id;
    } catch {
      return false;
    }
  };
  return {
    remember(tx) {
      if (tx.outputs.length === 0) return;
      let proof: ProofTx;
      let id: Hex;
      try {
        proof = proofTxOf(tx);
        id = deps.kob.prevOutput(proof, 0).transactionId.toLowerCase();
      } catch {
        return;
      }
      hold(id, proof);
    },
    async collect(built) {
      const parents = unsignedParents(built);
      if (parents.size === 0) return {};
      if (parents.size > MAX_PREV_TXS) throw new PrevTxError('prev-tx-too-many');
      const out: PrevTxs = {};
      const ask = new Map<Hex, number>();
      for (const [id, index] of parents) {
        const have = held.get(id);
        if (have && isTx(have, id, index)) out[id] = have;
        else ask.set(id, index);
      }
      if (ask.size === 0) return sized(out);
      const index = deps.index();
      if (!index?.txs) throw new PrevTxError('prev-tx-unreachable', [...ask.keys()].map((txid) => ({ txid, code: 'unavailable' })));
      const missing: { txid: Hex; code: string }[] = [];
      for (let round = 0; ask.size > 0; round++) {
        const ids = [...ask.keys()];
        const answers = [];
        try {
          for (let i = 0; i < ids.length; i += MAX_TXS_BATCH) answers.push(await index.txs(ids.slice(i, i + MAX_TXS_BATCH), { priority: 'high' }));
        } catch {
          throw new PrevTxError('prev-tx-unreachable', ids.map((txid) => ({ txid, code: 'network' })));
        }
        const deferred = new Set<Hex>();
        for (const a of answers) {
          for (const [id, tx] of Object.entries(a.txs)) {
            const want = ask.get(id);
            if (want === undefined) continue;
            ask.delete(id);
            if (!isTx(tx, id, want)) {
              missing.push({ txid: id, code: 'false' });
              continue;
            }
            hold(id, tx);
            out[id] = tx;
          }
          for (const [id, m] of Object.entries(a.missing)) {
            if (!ask.has(id)) continue;
            if (m.code === 'deferred' && round < DEFERRED_ROUNDS) {
              deferred.add(id);
              continue;
            }
            ask.delete(id);
            missing.push({ txid: id, code: m.code });
          }
        }
        // An id the answer names nowhere counts as not found.
        for (const id of ask.keys()) if (!deferred.has(id)) missing.push({ txid: id, code: 'not_found' });
        for (const id of [...ask.keys()]) if (!deferred.has(id)) ask.delete(id);
      }
      if (missing.length === 0) return sized(out);
      const has = (...codes: string[]) => missing.some((m) => codes.includes(m.code));
      // The failure the user can act on first: a coin already spent needs a new plan, one the index
      // never keeps needs another wallet, and the rest may pass a few seconds later.
      const failure: PrevTxFailure = has('spent') ? 'prev-tx-spent' : has('not_kept') ? 'prev-tx-unkept' : has('not_found', 'deferred') ? 'prev-tx-pending' : 'prev-tx-unreachable';
      throw new PrevTxError(failure, missing);
    },
    held: () => held.size,
  };
}
