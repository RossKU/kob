// The previous transactions standalone mode answers from the blocks it read
// (data/stream-prev-txs.ts): a block notification gives every field the id commits to.
import { describe, expect, it } from 'vitest';
import { loadKobNode } from '../kob/wasm.node';
import { proofTxOf } from '../kob/prev-tx';
import type { TxJson } from '../kob/types';
import { placeGolden } from '../testing/chain-fixtures';
import { txJsonOfBlockTx } from './block-stream';
import { STREAM_PREV_TXS_MAX, StreamPrevTxs } from './stream-prev-txs';

const kob = loadKobNode();

/** `tx` as a wRPC `block-added` notification carries it: bigint values, the id in verboseData. */
function asRpc(tx: TxJson): unknown {
  return {
    version: tx.version,
    inputs: tx.inputs.map((i) => ({ previousOutpoint: { transactionId: i.transactionId, index: i.index }, signatureScript: i.signatureScript, sequence: BigInt(i.sequence), sigOpCount: i.sigOpCount })),
    outputs: tx.outputs.map((o) => ({ value: BigInt(o.value), scriptPublicKey: o.scriptPublicKey, ...(o.covenant ? { covenant: o.covenant } : {}) })),
    lockTime: BigInt(tx.lockTime), subnetworkId: tx.subnetworkId, gas: BigInt(tx.gas), payload: tx.payload, mass: 2n,
    verboseData: { transactionId: tx.id, hash: 'ab', computeMass: 2n, blockHash: 'cd', blockTime: 1n },
  };
}

describe('the transactions standalone mode read', () => {
  it('a placement read from a block notification recomputes to its id and is answered as the index would', () => {
    const placed = placeGolden(kob, 'create.ask');
    const read = txJsonOfBlockTx(asRpc(placed.signed.tx))!;
    const kept = new StreamPrevTxs(kob);
    kept.note(read);
    expect(kept.size()).toBe(1);
    expect(kept.refused).toBe(0);
    const answer = kept.txs([placed.txid.toUpperCase(), 'ab'.repeat(32)]);
    expect(answer.txs).toEqual({ [placed.txid]: proofTxOf(placed.signed.tx) });
    expect(kob.prevOutput(answer.txs[placed.txid]!, 0).transactionId).toBe(placed.txid);
    expect(answer.missing).toEqual({ ['ab'.repeat(32)]: { code: 'not_seen', message: expect.stringContaining('did not see') } });
  });

  it('keeps no plain payment, and no transaction whose fields do not recompute to the id the node named', () => {
    const placed = placeGolden(kob, 'create.ask');
    const kept = new StreamPrevTxs(kob);
    const pay: TxJson = { ...placed.signed.tx, id: 'cd'.repeat(32), outputs: [{ value: '1000', scriptPublicKey: `000020${'11'.repeat(32)}ac`, covenant: null }] };
    kept.note(pay);
    expect(kept.size()).toBe(0);
    expect(kept.refused).toBe(0);
    kept.note({ ...placed.signed.tx, gas: '7' });
    expect(kept.size()).toBe(0);
    expect(kept.refused).toBe(1);
  });

  it('keeps at most STREAM_PREV_TXS_MAX transactions, the oldest go first', () => {
    const placed = placeGolden(kob, 'create.ask');
    // a stand-in that recomputes every id, so that many transactions are cheap to make
    const kept = new StreamPrevTxs({ prevOutput: (tx) => ({ transactionId: tx.inputs[0]!.transactionId, value: '0', scriptPublicKey: '', covenantId: null }) });
    const ids: string[] = [];
    for (let i = 0; i < STREAM_PREV_TXS_MAX + 2; i++) {
      const id = i.toString(16).padStart(64, '0');
      ids.push(id);
      kept.note({ ...placed.signed.tx, id, inputs: [{ ...placed.signed.tx.inputs[0]!, transactionId: id }] });
    }
    expect(kept.size()).toBe(STREAM_PREV_TXS_MAX);
    expect(Object.keys(kept.txs([ids[0]!, ids[1]!, ids[2]!]).txs)).toEqual([ids[2]]);
  });
});
