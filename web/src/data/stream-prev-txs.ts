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
// Nothing is asked of the node for this. The blocks are those the mode reads anyway. A transaction
// of a block the mode did not see, such as one before it started, is not here, and the answer says
// so with the code `not_seen`.
import { proofTxOf, unsignedOutputs } from '../kob/prev-tx';
import type { Hex, ProofTx, TxJson } from '../kob/types';
import type { KobWasm } from '../kob/wasm';
import type { TxsBatchView } from './indexer';

/** How many transactions are kept at most. The oldest go first. */
export const STREAM_PREV_TXS_MAX = 2_048;

/** How many characters of JSON are kept at most, about 8 MB. The oldest go first. */
export const STREAM_PREV_TXS_CHARS = 8_000_000;

/** The transactions standalone mode read, by id. */
export class StreamPrevTxs {
  private readonly kept = new Map<Hex, { tx: ProofTx; chars: number }>();
  private chars = 0;
  /** Transactions whose fields did not recompute to their id, so not kept. */
  refused = 0;

  constructor(private readonly kob: Pick<KobWasm, 'prevOutput'>) {}

  /** Keeps `tx` when it can be spent without a signature and its id recomputes. */
  note(tx: TxJson): void {
    const id = tx.id.toLowerCase();
    if (this.kept.has(id) || tx.outputs.length === 0) return;
    let proof: ProofTx;
    try {
      proof = proofTxOf(tx);
      if (unsignedOutputs(proof).length === 0) return;
      if (this.kob.prevOutput(proof, 0).transactionId.toLowerCase() !== id) {
        this.refused++;
        return;
      }
    } catch {
      this.refused++;
      return;
    }
    const chars = JSON.stringify(proof).length;
    if (chars > STREAM_PREV_TXS_CHARS) return;
    this.kept.set(id, { tx: proof, chars });
    this.chars += chars;
    while (this.kept.size > STREAM_PREV_TXS_MAX || this.chars > STREAM_PREV_TXS_CHARS) {
      const [oldest, e] = this.kept.entries().next().value!;
      this.kept.delete(oldest);
      this.chars -= e.chars;
    }
  }

  /** The answer of `GET /v1/txs?ids=` from what was kept. */
  txs(ids: readonly Hex[]): TxsBatchView {
    const out: TxsBatchView = { txs: {}, missing: {} };
    for (const raw of ids) {
      const id = raw.toLowerCase();
      const e = this.kept.get(id);
      if (e) out.txs[id] = e.tx;
      else out.missing[id] = { code: 'not_seen', message: 'standalone mode did not see this transaction in the blocks it followed' };
    }
    return out;
  }

  /** How many transactions are kept. */
  size(): number {
    return this.kept.size;
  }
}
