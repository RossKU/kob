// The previous transactions standalone mode answers (data/standalone.ts), from the blocks it
// follows.
//
// A block notification carries every field the version 1 id commits to: the version, the inputs'
// outpoints and sequences, the outputs with their covenant bindings, the lock time, the
// subnetwork, the gas and the payload (data/block-stream.ts). So a transaction the mode read is
// kept in the fields of kob/prev-tx.ts, and the private-key signer is given it as the index would
// give it. It is kept only when its id recomputes to the id the node named, and only when one of
// its outputs may be spent without a signature (kob/prev-tx.ts `unsignedOutputs`).
//
// The mode notes only the transactions it reads as KOB: those that place, continue or end an
// order it follows. Other traffic of the network is never kept. Of those, the transactions of the
// connected key's own orders are kept apart (`own`), with bounds of their own, so no transaction
// of anyone else's order pushes one out. The others (`tracked`) go oldest first.
//
// Within `own`, what the user needs to withdraw comes first. That is the transaction that created
// the current output or a custody of each of the key's live orders (`needed`). Such an entry is
// never pushed out while its order is live. The other own entries go oldest first. An own entry
// above STREAM_OWN_ENTRY_CHARS, the browser store's entry bound, is kept as `tracked` only.
//
// Nothing is asked of the node for this. The blocks are those the mode reads anyway. A transaction
// of a block the mode did not see, such as one before it started, is not here, and the answer says
// so with the code `not_seen`.
import { proofTxOf, unsignedOutputs } from '../kob/prev-tx';
import type { Hex, ProofTx, TxJson } from '../kob/types';
import type { KobWasm } from '../kob/wasm';
import { STORE_MAX_ENTRY_CHARS } from '../wallet/prev-tx-store';
import type { TxsBatchView } from './indexer';

/** How many transactions of other keys' orders are kept at most. The oldest go first. */
export const STREAM_PREV_TXS_MAX = 2_048;

/** How many characters of JSON of other keys' transactions are kept at most, about 8 MB. */
export const STREAM_PREV_TXS_CHARS = 8_000_000;

/** How many transactions of the connected key's orders are kept at most. */
export const STREAM_OWN_PREV_TXS_MAX = 512;

/** How many characters of JSON of the connected key's transactions are kept at most, about 2 MB. */
export const STREAM_OWN_PREV_TXS_CHARS = 2_000_000;

/**
 * The most characters of JSON of one own entry, the browser store's bound. A larger one is kept as
 * `tracked`.
 */
export const STREAM_OWN_ENTRY_CHARS = STORE_MAX_ENTRY_CHARS;

/**
 * Whose a noted transaction is. `own` places, continues or ends an order of the connected key.
 * `tracked` is any other the mode follows.
 */
export type StreamTxTier = 'own' | 'tracked';

interface Kept {
  tx: ProofTx;
  chars: number;
}

const NONE: ReadonlySet<Hex> = new Set();

/**
 * One tier: insertion order, the oldest out first. An entry `pinned` names never goes, so pinned
 * entries alone may hold the tier above its bounds.
 */
class Tier {
  readonly kept = new Map<Hex, Kept>();
  private chars = 0;
  constructor(
    private readonly max: number,
    private readonly maxChars: number,
    private readonly maxEntry: number = maxChars,
    private readonly pinned: () => ReadonlySet<Hex> = () => NONE,
  ) {}
  fits(chars: number): boolean {
    return chars <= this.maxEntry;
  }
  add(id: Hex, e: Kept): void {
    this.kept.set(id, e);
    this.chars += e.chars;
    if (!this.over()) return;
    const keep = this.pinned();
    for (const [old, o] of this.kept) {
      if (!this.over()) break;
      if (!keep.has(old)) this.remove(old, o);
    }
  }
  private over(): boolean {
    return this.kept.size > this.max || this.chars > this.maxChars;
  }
  take(id: Hex): Kept | undefined {
    const e = this.kept.get(id);
    if (e) this.remove(id, e);
    return e;
  }
  private remove(id: Hex, e: Kept): void {
    this.kept.delete(id);
    this.chars -= e.chars;
  }
}

/** The transactions standalone mode read, by id. */
export class StreamPrevTxs {
  private readonly own: Tier;
  private readonly tracked = new Tier(STREAM_PREV_TXS_MAX, STREAM_PREV_TXS_CHARS);
  /**
   * Transactions not kept because their fields, as the node's notification gave them, did not
   * recompute to the id it named. Above 0, a node sent a transaction that is not the one its id
   * names, or a field was read wrongly. It is shown nowhere. A developer reads it on
   * `window.__kob.services.standalone.prevTxs` with `features.test` on.
   */
  refused = 0;
  /** Transactions not kept because their fields could not be read at all. */
  unreadable = 0;

  /**
   * `needed` gives the ids of the transactions that created the current output or a custody of
   * each of the connected key's live orders, lower case.
   */
  constructor(
    private readonly kob: Pick<KobWasm, 'prevOutput'>,
    needed: () => ReadonlySet<Hex> = () => NONE,
  ) {
    this.own = new Tier(STREAM_OWN_PREV_TXS_MAX, STREAM_OWN_PREV_TXS_CHARS, STREAM_OWN_ENTRY_CHARS, needed);
  }

  /**
   * Keeps `tx` in `tier` when it can be spent without a signature and its id recomputes. A
   * transaction kept as `tracked` and noted again as `own` moves to `own` when it fits there. One
   * kept as `own` stays there. An own one above STREAM_OWN_ENTRY_CHARS is kept as `tracked`.
   */
  note(tx: TxJson, tier: StreamTxTier): void {
    const id = tx.id.toLowerCase();
    if (this.own.kept.has(id)) return;
    const had = this.tracked.kept.get(id);
    if (had) {
      if (tier === 'own' && this.own.fits(had.chars)) this.own.add(id, this.tracked.take(id)!);
      return;
    }
    if (tx.outputs.length === 0) return;
    let proof: ProofTx;
    try {
      proof = proofTxOf(tx);
      if (unsignedOutputs(proof).length === 0) return;
    } catch {
      this.unreadable++;
      return;
    }
    let recomputed: Hex;
    try {
      recomputed = this.kob.prevOutput(proof, 0).transactionId.toLowerCase();
    } catch {
      this.refused++;
      return;
    }
    if (recomputed !== id) {
      this.refused++;
      return;
    }
    const chars = JSON.stringify(proof).length;
    const into = tier === 'own' && this.own.fits(chars) ? this.own : this.tracked;
    if (into.fits(chars)) into.add(id, { tx: proof, chars });
  }

  /** The answer of `GET /v1/txs?ids=` from what was kept. */
  txs(ids: readonly Hex[]): TxsBatchView {
    const out: TxsBatchView = { txs: {}, missing: {} };
    for (const raw of ids) {
      const id = raw.toLowerCase();
      const e = this.own.kept.get(id) ?? this.tracked.kept.get(id);
      if (e) out.txs[id] = e.tx;
      else out.missing[id] = { code: 'not_seen', message: 'standalone mode did not see this transaction in the blocks it followed' };
    }
    return out;
  }

  /** How many transactions are kept, of both tiers. */
  size(): number {
    return this.own.kept.size + this.tracked.kept.size;
  }
}
