// The previous transactions the private-key signer is given (kob/prev-tx.ts, signer/input-facts.ts).
//
// Of an input the wallet does not sign, the frame reads what it holds only from the transaction
// that created it. Before the frame is asked, the app collects that transaction for every such
// input. It has two sources, in this order:
//
// - What this page holds: the transactions it had signed (`remember`) or is about to have signed
//   (`prepare`), and earlier answers of the index. A transaction under an id never changes, so a
//   held one never goes stale. It covers an output the index has not seen yet, such as a cancel
//   right after the place or the next step of a chain. With a store (wallet/prev-tx-store.ts) the
//   page starts with what an earlier page of this browser kept.
// - Whose: a transaction the key signed, or one that created an output of the key's own orders and
//   holdings (`own` in the deps), is the key's own. It is kept in the store and held apart from
//   the others, which the page holds only while it is open and drops first. So another key's
//   transactions, such as the large orders a take or a live plan reads, never push out the ones
//   the user needs to withdraw their own funds.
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

/** How many of the key's own transactions the page holds at most. The oldest go first. */
export const HELD_MAX = 512;

/** How many other keys' transactions the page holds at most. The oldest go first. */
export const HELD_OTHER_MAX = 256;

/** Why a previous transaction could not be had, as `WalletError.code`. */
export type PrevTxFailure = 'prev-tx-pending' | 'prev-tx-deferred' | 'prev-tx-unkept' | 'prev-tx-spent' | 'prev-tx-unreachable' | 'prev-tx-mismatch' | 'prev-tx-too-many';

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
  /**
   * The inputs of `built` it asks no signature for that spend the key's own orders or holdings
   * (wallet/own-inputs.ts). Their previous transactions are kept in the store. Without it none
   * is, and only the transactions the key signed are.
   */
  own?: (built: Pick<BuiltTx, 'tx' | 'sign'>) => ReadonlySet<number>;
}

/** The page's source of previous transactions. */
export interface PrevTxSource {
  /**
   * Holds `tx`, a transaction the key is about to be asked to sign, under its recomputed id, for
   * this page only. Nothing is stored before the user approved.
   */
  prepare(tx: SourceTx): void;
  /** Holds `tx`, a transaction the key signed, under its recomputed id, and keeps it in the store. */
  remember(tx: SourceTx): void;
  /**
   * Notes that the node accepted `tx`, a transaction this page sent. The outputs it spends are known
   * spent, and a stored transaction with no other output left goes.
   */
  accepted(tx: Pick<TxJson, 'inputs'>): void;
  /**
   * The previous transactions of every input of `built` that it asks no signature for, keyed by
   * the lower-case transaction id. Empty when there is no such input. It throws a
   * `PrevTxError` when one cannot be had.
   */
  collect(built: Pick<BuiltTx, 'tx' | 'sign'>): Promise<PrevTxs>;
  /** How many transactions are held, for tests. */
  held(): number;
}

type SourceTx = Pick<TxJson, 'version' | 'inputs' | 'outputs' | 'lockTime' | 'subnetworkId' | 'gas' | 'payload'>;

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
 * again at once. A transaction the index still defers after the rounds is one it has, and a new try
 * asks for fewer, because the ones it gave are held. The rest may pass a few seconds later.
 */
function failureOf(missing: readonly { code: string }[]): PrevTxFailure {
  const has = (code: string) => missing.some((m) => m.code === code);
  if (has('spent')) return 'prev-tx-spent';
  if (has('not_kept')) return 'prev-tx-unkept';
  if (has('false')) return 'prev-tx-mismatch';
  if (missing.some((m) => m.code !== 'not_found' && m.code !== 'deferred')) return 'prev-tx-unreachable';
  if (has('deferred')) return 'prev-tx-deferred';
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
  // The key's own and the others' apart, so the others never push out the key's own.
  const heldOwn = new Map<Hex, ProofTx>();
  const heldOther = new Map<Hex, ProofTx>();
  const hold = (id: Hex, tx: ProofTx, own: boolean) => {
    const into = own || heldOwn.has(id) ? heldOwn : heldOther;
    const max = into === heldOwn ? HELD_MAX : HELD_OTHER_MAX;
    if (into === heldOwn) heldOther.delete(id);
    into.delete(id);
    into.set(id, tx);
    while (into.size > max) into.delete(into.keys().next().value!);
  };
  const heldTx = (id: Hex): ProofTx | undefined => heldOwn.get(id) ?? heldOther.get(id);
  try {
    for (const [id, tx] of deps.store?.list() ?? []) hold(id, tx, true);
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
  /** `tx` in the fields its id commits to, with its recomputed id, or null. */
  const proofOf = (tx: SourceTx): { id: Hex; proof: ProofTx } | null => {
    if (tx.outputs.length === 0) return null;
    try {
      const proof = proofTxOf(tx);
      return { id: deps.kob.prevOutput(proof, 0).transactionId.toLowerCase(), proof };
    } catch {
      return null;
    }
  };
  /** The ids of the parents of `built` that are the key's own. */
  const ownParents = (built: Pick<BuiltTx, 'tx' | 'sign'>): Set<Hex> => {
    let at: ReadonlySet<number>;
    try {
      at = deps.own?.(built) ?? new Set();
    } catch {
      at = new Set();
    }
    return new Set([...at].flatMap((i) => (built.tx.inputs[i] ? [built.tx.inputs[i]!.transactionId.toLowerCase()] : [])));
  };
  return {
    prepare(tx) {
      const p = proofOf(tx);
      if (p) hold(p.id, p.proof, true);
    },
    remember(tx) {
      const p = proofOf(tx);
      if (!p) return;
      hold(p.id, p.proof, true);
      deps.store?.keep(p.id, p.proof, 'signed');
    },
    accepted(tx) {
      deps.store?.spent(tx.inputs);
    },
    async collect(built) {
      const parents = unsignedParents(built);
      if (parents.size === 0) return {};
      if (parents.size > MAX_PREV_TXS) throw fail('prev-tx-too-many');
      const own = ownParents(built);
      const out: PrevTxs = {};
      const ask = new Map<Hex, number>();
      for (const [id, index] of parents) {
        const have = heldTx(id);
        if (have && isTx(have, id, index)) {
          out[id] = have;
          // Held as another key's, and found to be the key's own: it is kept from now on.
          if (own.has(id) && !heldOwn.has(id)) {
            hold(id, have, true);
            deps.store?.keep(id, have, 'own');
          }
          continue;
        }
        // A held transaction that does not recompute came from a damaged store. It is forgotten.
        if (have) {
          heldOwn.delete(id);
          heldOther.delete(id);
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
            hold(id, tx, own.has(id));
            if (own.has(id)) deps.store?.keep(id, tx, 'own');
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
    held: () => heldOwn.size + heldOther.size,
  };
}
