// The previous transactions standalone mode answers from the blocks it read
// (data/stream-prev-txs.ts): a block notification gives every field the id commits to.
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import { loadKobNode } from '../kob/wasm.node';
import { proofTxOf, unsignedOutputs } from '../kob/prev-tx';
import type { TxJson } from '../kob/types';
import { placeGolden } from '../testing/chain-fixtures';
import { streamBlockOf, txJsonOfBlockTx } from './block-stream';
import { STREAM_OWN_ENTRY_CHARS, STREAM_OWN_PREV_TXS_MAX, STREAM_PREV_TXS_MAX, StreamPrevTxs } from './stream-prev-txs';
import { STORE_MAX_ENTRY_CHARS } from '../wallet/prev-tx-store';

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

/** A stand-in for kob-wasm that recomputes every id to the first outpoint's, so many are cheap. */
const anyId = { prevOutput: (tx: { inputs: { transactionId: string }[] }) => ({ transactionId: tx.inputs[0]!.transactionId, value: '0', scriptPublicKey: '', covenantId: null }) };

/** A transaction under `id` with one P2SH output, which the stand-in recomputes to `id`. */
function p2shTx(base: TxJson, id: string, payload = ''): TxJson {
  return { ...base, id, inputs: [{ ...base.inputs[0]!, transactionId: id }], outputs: [{ value: '100000000', scriptPublicKey: `0000aa20${'cc'.repeat(32)}87`, covenant: null }], payload };
}

const idOf = (tag: string, i: number): string => `${tag}${i.toString(16).padStart(62, '0')}`;

describe('the transactions standalone mode read', () => {
  it('a placement read from a block notification recomputes to its id and is answered as the index would', () => {
    const placed = placeGolden(kob, 'create.ask');
    const read = txJsonOfBlockTx(asRpc(placed.signed.tx))!;
    const kept = new StreamPrevTxs(kob);
    kept.note(read, 'tracked');
    expect(kept.size()).toBe(1);
    expect(kept.refused).toBe(0);
    const answer = kept.txs([placed.txid.toUpperCase(), 'ab'.repeat(32)]);
    expect(answer.txs).toEqual({ [placed.txid]: proofTxOf(placed.signed.tx) });
    expect(kob.prevOutput(answer.txs[placed.txid]!, 0).transactionId).toBe(placed.txid);
    expect(answer.missing).toEqual({ ['ab'.repeat(32)]: { code: 'not_seen', message: expect.stringContaining('did not see') } });
  });

  it('keeps no plain payment, and counts a transaction whose fields do not recompute to the id the node named', () => {
    const placed = placeGolden(kob, 'create.ask');
    const kept = new StreamPrevTxs(kob);
    const pay: TxJson = { ...placed.signed.tx, id: 'cd'.repeat(32), outputs: [{ value: '1000', scriptPublicKey: `000020${'11'.repeat(32)}ac`, covenant: null }] };
    kept.note(pay, 'own');
    expect(kept.size()).toBe(0);
    expect(kept.refused).toBe(0);
    kept.note({ ...placed.signed.tx, gas: '7' }, 'own');
    expect(kept.size()).toBe(0);
    expect(kept.refused).toBe(1);
    kept.note({ ...placed.signed.tx, id: 'ef'.repeat(32) }, 'tracked');
    expect(kept.refused).toBe(2);
    expect(kept.unreadable).toBe(0);
  });

  it('keeps at most STREAM_PREV_TXS_MAX transactions of other keys, the oldest go first', () => {
    const base = placeGolden(kob, 'create.ask').signed.tx;
    const kept = new StreamPrevTxs(anyId);
    const ids: string[] = [];
    for (let i = 0; i < STREAM_PREV_TXS_MAX + 2; i++) {
      ids.push(idOf('aa', i));
      kept.note(p2shTx(base, ids[i]!), 'tracked');
    }
    expect(kept.size()).toBe(STREAM_PREV_TXS_MAX);
    expect(Object.keys(kept.txs([ids[0]!, ids[1]!, ids[2]!]).txs)).toEqual([ids[2]]);
  });

  it("a flood of other keys' transactions, many or large, pushes out none of the connected key's", () => {
    const base = placeGolden(kob, 'create.ask').signed.tx;
    const kept = new StreamPrevTxs(anyId);
    const own = [idOf('0e', 1), idOf('0e', 2)];
    kept.note(p2shTx(base, own[0]!), 'own');
    // A transaction first kept as another key's moves to the key's own when it is noted so.
    kept.note(p2shTx(base, own[1]!), 'tracked');
    kept.note(p2shTx(base, own[1]!), 'own');
    for (let i = 0; i < 3 * STREAM_PREV_TXS_MAX; i++) kept.note(p2shTx(base, idOf('aa', i)), 'tracked');
    // About 50 KB each, so that the characters bound, not the count, pushes the others out.
    const fat = 'ff'.repeat(25_000);
    for (let i = 0; i < 400; i++) kept.note(p2shTx(base, idOf('bb', i), fat), 'tracked');
    expect(Object.keys(kept.txs(own).txs).sort()).toEqual([...own].sort());
    expect(Object.keys(kept.txs([idOf('aa', 0)]).txs)).toEqual([]);
    // noted as another key's again, the key's own stays its own
    kept.note(p2shTx(base, own[0]!), 'tracked');
    for (let i = 0; i < STREAM_PREV_TXS_MAX + 1; i++) kept.note(p2shTx(base, idOf('cc', i)), 'tracked');
    expect(Object.keys(kept.txs(own).txs).sort()).toEqual([...own].sort());
  });

  it("the connected key's own transactions are bounded on their own, the oldest go first", () => {
    const base = placeGolden(kob, 'create.ask').signed.tx;
    const kept = new StreamPrevTxs(anyId);
    for (let i = 0; i < STREAM_OWN_PREV_TXS_MAX + 1; i++) kept.note(p2shTx(base, idOf('0e', i)), 'own');
    expect(kept.size()).toBe(STREAM_OWN_PREV_TXS_MAX);
    expect(Object.keys(kept.txs([idOf('0e', 0), idOf('0e', 1)]).txs)).toEqual([idOf('0e', 1)]);
  });

  it("a flood of own entries, 12 large and 512 small, leaves the transaction of the key's live order", () => {
    const base = placeGolden(kob, 'create.ask').signed.tx;
    const live = idOf('0d', 1);
    const ended = idOf('0d', 2);
    const kept = new StreamPrevTxs(anyId, () => new Set([live]));
    kept.note(p2shTx(base, live), 'own');
    kept.note(p2shTx(base, ended), 'own');
    // About 180,000 characters each, above the own entry bound: kept only as another key's.
    const fat = 'ff'.repeat(90_000);
    const large = Array.from({ length: 12 }, (_, i) => idOf('1a', i));
    for (const id of large) kept.note(p2shTx(base, id, fat), 'own');
    const small = Array.from({ length: STREAM_OWN_PREV_TXS_MAX }, (_, i) => idOf('5a', i));
    for (const id of small) kept.note(p2shTx(base, id), 'own');
    expect(Object.keys(kept.txs([live]).txs)).toEqual([live]);
    // The own entry that no live order needs went first, then the oldest small one.
    expect(Object.keys(kept.txs([ended, small[0]!, small[1]!]).txs)).toEqual([small[1]]);
    // The large ones are another key's, so a flood of those pushes them out and leaves the live one.
    for (let i = 0; i < STREAM_PREV_TXS_MAX; i++) kept.note(p2shTx(base, idOf('aa', i)), 'tracked');
    expect(Object.keys(kept.txs(large).txs)).toEqual([]);
    expect(Object.keys(kept.txs([live]).txs)).toEqual([live]);
  });

  it('an own entry is bounded like an entry of the browser store', () => {
    expect(STREAM_OWN_ENTRY_CHARS).toBe(STORE_MAX_ENTRY_CHARS);
  });
});

describe('a recorded real block (crates/kobd/src/rpc/testdata/proof_tn10.json)', () => {
  // A TN10 node's `getBlock` answer over JSON wRPC, recorded by that directory's record.mjs. Its
  // `block` has the layout of a `block-added` notification over JSON wRPC.
  const recorded = JSON.parse(readFileSync(fileURLToPath(new URL('../../../crates/kobd/src/rpc/testdata/proof_tn10.json', import.meta.url)), 'utf8')) as { mergedBlock: { transactions: unknown[] } };

  it('every version 1 transaction of it reads whole and recomputes to the id the node named', () => {
    const block = streamBlockOf(recorded.mergedBlock)!;
    expect(block).not.toBeNull();
    // The coinbase is left out, and nothing else is.
    expect(block.transactions).toHaveLength(recorded.mergedBlock.transactions.length - 1);
    const v1 = block.transactions.filter((tx) => tx.version === 1);
    expect(v1.length).toBeGreaterThan(20);
    for (const tx of v1) expect(kob.prevOutput(proofTxOf(tx), 0).transactionId).toBe(tx.id);
    // Some of them carry covenant bindings and payloads, the fields KOB transactions have.
    const covenantLike = v1.filter((tx) => unsignedOutputs(proofTxOf(tx)).length > 0);
    expect(covenantLike.length).toBeGreaterThanOrEqual(3);
    expect(covenantLike.filter((tx) => tx.outputs.some((o) => o.covenant !== null)).length).toBeGreaterThanOrEqual(3);
    expect(covenantLike.some((tx) => tx.payload.length > 0)).toBe(true);
    const kept = new StreamPrevTxs(kob);
    for (const tx of covenantLike) kept.note(tx, 'tracked');
    expect(kept.refused).toBe(0);
    expect(kept.size()).toBe(covenantLike.length);
  });
});
