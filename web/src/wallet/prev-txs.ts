// The previous transactions the private-key signer is given (kob/prev-tx.ts, signer/input-facts.ts).
//
// Of an input the wallet does not sign, the frame reads what it holds only from the transaction
// that created it. Before the frame is asked, the app collects that transaction for every such
// input. It has two sources, in this order:
//
// - What this page holds: the transactions it had signed (`remember`) and earlier answers of the
//   index. A transaction under an id never changes, so a held one never goes stale. It covers an
//   output the index has not seen yet, such as a cancel right after the place or the next step of
//   a chain. With a store (wallet/prev-tx-store.ts) the page starts with what an earlier page of
//   this browser kept, and keeps what it holds of outputs not spent yet.
// - The index (`GET /v1/txs?ids=`), at most `MAX_TXS_BATCH` ids per request, all of one request in
//   one. An id the index answers `deferred` (its answer's size cap) is asked again, at most
//   `DEFERRED_ROUNDS` times. In standalone mode the index in use answers from the blocks the page
//   followed (data/stream-prev-txs.ts).
//
// Nothing else is asked, the node included. Every transaction is given only once its id recomputes
// (kob-wasm `prevOutput`) to the id it is held under, so a wrong answer of the index or a damaged
// store is never passed on. The frame checks every one again.
import { MAX_TXS_BATCH, type IndexerApi } from '../data/indexer';
import { MAX_PREV_TXS, proofTxOf, type PrevTxs } from '../kob/prev-tx';
import { MAX_PREV_TXS_JSON } from '../signer/protocol';
import type { BuiltTx, Hex, ProofTx, TxJson } from '../kob/types';
import type { KobWasm } from '../kob/wasm';
import { t } from '../i18n';
import { WalletError } from './types';
import type { PrevTxStore } from './prev-tx-store';

/** How often an id the index answered `deferred` is asked again, at most. */
export const DEFERRED_ROUNDS = 2;

/** How many transactions the page holds at most. The oldest go first. */
export const HELD_MAX = 512;

/** Why a previous transaction could not be had, as `WalletError.code`. */
export type PrevTxFailure = 'prev-tx-pending' | 'prev-tx-unkept' | 'prev-tx-spent' | 'prev-tx-unreachable' | 'prev-tx-mismatch' | 'prev-tx-too-many';

/**
 * The parameters of a failure's words. `other` names the way that needs no previous transaction,
 * an extension wallet, as this device can have one. A phone's browser has none.
 */
export const prevTxParams = (phone = false): { other: string } => ({ other: t(phone ? 'confirm.prevTx.otherPhone' : 'confirm.prevTx.other') });

/** The words of a failure: what happened, that nothing was signed, and what the user can do. */
export const prevTxText = (failure: PrevTxFailure, phone = false): string => t(`issues.signflow.${failure}`, prevTxParams(phone));

/** The failure of a collection. Its message is `prevTxText` of its code. */
export class PrevTxError extends WalletError {
  readonly failure: PrevTxFailure;
  /** The transaction ids that could not be had, each with the index's code or `network`. */
  readonly missing: { txid: Hex; code: string }[];
  /** The parameters of its words, for the sign flow's text (i18n/issue-text.ts `signFlowText`). */
  readonly params: { other: string };
  constructor(failure: PrevTxFailure, missing: { txid: Hex; code: string }[] = [], phone = false) {
    super(failure, prevTxText(failure, phone));
    this.name = 'PrevTxError';
    this.failure = failure;
    this.missing = missing;
    this.params = prevTxParams(phone);
  }
}

/** What `createPrevTxSource` needs. */
export interface PrevTxSourceDeps {
  kob: Pick<KobWasm, 'prevOutput'>;
  /** The index in use, or null when there is none. */
  index: () => Pick<IndexerApi, 'txs'> | null;
  /** This browser's kept transactions. Without it the page holds them only while it is open. */
  store?: PrevTxStore;
  /** Whether the page runs in a phone's browser, which has no extension wallets. */
  phone?: boolean;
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

/**
 * The failure the user can act on first. A coin already spent needs a new plan. A transaction the
 * index keeps no copy of needs another wallet. A wrong answer, or no index, is not cured by asking
 * again at once. The rest may pass a few seconds later.
 */
function failureOf(missing: readonly { code: string }[]): PrevTxFailure {
  const has = (code: string) => missing.some((m) => m.code === code);
  if (has('spent')) return 'prev-tx-spent';
  if (has('not_kept')) return 'prev-tx-unkept';
  if (has('false')) return 'prev-tx-mismatch';
  if (missing.some((m) => m.code !== 'not_found' && m.code !== 'deferred')) return 'prev-tx-unreachable';
  return 'prev-tx-pending';
}

/** Creates the page's source. It holds what the store kept, else nothing, at first. */
export function createPrevTxSource(deps: PrevTxSourceDeps): PrevTxSource {
  const fail = (failure: PrevTxFailure, missing: { txid: Hex; code: string }[] = []) => new PrevTxError(failure, missing, deps.phone === true);
  /** `txs`, unless they are more than one message to the frame carries (signer/protocol.ts). */
  const sized = (txs: PrevTxs): PrevTxs => {
    if (JSON.stringify(txs).length > MAX_PREV_TXS_JSON) throw fail('prev-tx-too-many');
    return txs;
  };
  const held = new Map<Hex, ProofTx>();
  const hold = (id: Hex, tx: ProofTx) => {
    held.delete(id);
    held.set(id, tx);
    while (held.size > HELD_MAX) held.delete(held.keys().next().value!);
  };
  try {
    for (const [id, tx] of deps.store?.list() ?? []) hold(id, tx);
  } catch {
    /* A store that cannot be read gives nothing. */
  }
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
      deps.store?.spent(tx.inputs);
      deps.store?.keep(id, proof);
    },
    async collect(built) {
      const parents = unsignedParents(built);
      if (parents.size === 0) return {};
      if (parents.size > MAX_PREV_TXS) throw fail('prev-tx-too-many');
      const out: PrevTxs = {};
      const ask = new Map<Hex, number>();
      for (const [id, index] of parents) {
        const have = held.get(id);
        if (have && isTx(have, id, index)) {
          out[id] = have;
          continue;
        }
        // A held transaction that does not recompute came from a damaged store. It is forgotten.
        if (have) {
          held.delete(id);
          deps.store?.drop(id);
        }
        ask.set(id, index);
      }
      if (ask.size === 0) return sized(out);
      const index = deps.index();
      if (!index?.txs) throw fail('prev-tx-unreachable', [...ask.keys()].map((txid) => ({ txid, code: 'unavailable' })));
      const missing: { txid: Hex; code: string }[] = [];
      for (let round = 0; ask.size > 0; round++) {
        const ids = [...ask.keys()];
        const answers = [];
        try {
          for (let i = 0; i < ids.length; i += MAX_TXS_BATCH) answers.push(await index.txs(ids.slice(i, i + MAX_TXS_BATCH), { priority: 'high' }));
        } catch {
          throw fail('prev-tx-unreachable', ids.map((txid) => ({ txid, code: 'network' })));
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
            deps.store?.keep(id, tx);
            out[id] = tx;
          }
          for (const [id, m] of Object.entries(a.missing)) {
            if (!ask.has(id)) continue;
            if (m.code === 'deferred' && round < DEFERRED_ROUNDS) {
              deferred.add(id);
              continue;
            }
            ask.delete(id);
            if (m.code === 'spent') deps.store?.drop(id);
            missing.push({ txid: id, code: m.code });
          }
        }
        // An id the answer names nowhere counts as not found.
        for (const id of ask.keys()) if (!deferred.has(id)) missing.push({ txid: id, code: 'not_found' });
        for (const id of [...ask.keys()]) if (!deferred.has(id)) ask.delete(id);
      }
      if (missing.length === 0) return sized(out);
      throw fail(failureOf(missing), missing);
    },
    held: () => held.size,
  };
}
