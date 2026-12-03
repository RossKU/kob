// The previous transactions this browser keeps across a reload (wallet/prev-tx-store.ts), and the
// page's source that starts from them (wallet/prev-txs.ts).
import { describe, expect, it } from 'vitest';
import type { StorageLike } from '../config';
import type { TxsBatchView } from '../data/indexer';
import type { Hex, ProofTx, TxJson } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { MAKER } from '../testing/chain-fixtures';
import { STORE_KEY_PREFIX, STORE_MAX_CHARS, STORE_MAX_ENTRY_CHARS, STORE_MAX_TXS, createPrevTxStore, isProofTxShape } from './prev-tx-store';
import { HELD_MAX, HELD_OTHER_MAX, PrevTxError, createPrevTxSource } from './prev-txs';

const kob = loadKobNode();
const P2PK = { version: 0, script: `20${MAKER.pk}ac` };
const P2SH = { version: 0, script: `aa20${'12'.repeat(32)}87` };
const COV = 'c0'.repeat(32);

/** A storage in memory, with its raw text readable and writable. */
function memory(): StorageLike & { raw: Map<string, string>; writes: number } {
  const raw = new Map<string, string>();
  const s = {
    raw,
    writes: 0,
    getItem: (k: string) => raw.get(k) ?? null,
    setItem: (k: string, v: string) => {
      s.writes++;
      raw.set(k, v);
    },
    removeItem: (k: string) => void raw.delete(k),
  };
  return s;
}

/** A transaction with an order output (P2SH, covenant) at 0 and a payment at 1, and its id. */
function orderTx(n: number, payload = ''): { id: Hex; tx: ProofTx } {
  const tx: ProofTx = {
    version: 1,
    inputs: [{ transactionId: n.toString(16).padStart(64, '0'), index: 0, sequence: '0' }],
    outputs: [
      { value: '100000000', scriptPublicKey: P2SH, covenant: { authorizingInput: 0, covenantId: COV } },
      { value: '5000', scriptPublicKey: P2PK, covenant: null },
    ],
    lockTime: '0', subnetworkId: '00'.repeat(20), gas: '0', payload,
  };
  return { id: kob.prevOutput(tx, 0).transactionId, tx };
}

/** A plain payment, which is spent with the key and never kept. */
function paymentTx(n: number): { id: Hex; tx: ProofTx } {
  const tx: ProofTx = { ...orderTx(n).tx, outputs: [{ value: '5000', scriptPublicKey: P2PK, covenant: null }] };
  return { id: kob.prevOutput(tx, 0).transactionId, tx };
}

/** The same transaction as kob-wasm's safe JSON, as the app signs it. */
function asTxJson({ id, tx }: { id: Hex; tx: ProofTx }): TxJson {
  return {
    id, version: tx.version, lockTime: tx.lockTime, subnetworkId: tx.subnetworkId, gas: tx.gas, payload: tx.payload, storageMass: '0',
    inputs: tx.inputs.map((i) => ({ ...i, sigOpCount: 1, computeBudget: 0, signatureScript: '', utxo: { address: null, amount: '0', scriptPublicKey: '', blockDaaScore: '0', isCoinbase: false, covenantId: null } })),
    outputs: tx.outputs.map((o) => ({ value: o.value, scriptPublicKey: `${o.scriptPublicKey.version.toString(16).padStart(4, '0')}${o.scriptPublicKey.script}`, covenant: o.covenant ?? null })),
  } as TxJson;
}

/** A request spending output 0 of `parent` without a signature. */
const cancelOf = (parent: { id: Hex }) => ({ tx: { inputs: [{ transactionId: 'ee'.repeat(32), index: 0 }, { transactionId: parent.id, index: 0 }] } as never, sign: [{ inputIndex: 0 }] as never });

/** An index that answers every id `code`, and counts its requests. */
function answering(code: string) {
  const calls: Hex[][] = [];
  return {
    calls,
    api: { txs: async (ids: readonly Hex[]): Promise<TxsBatchView> => (calls.push([...ids]), { txs: {}, missing: Object.fromEntries(ids.map((id) => [id, { code, message: '' }])) }) },
  };
}

describe('the store of previous transactions', () => {
  it('keeps a transaction with an output spent without a signature, per network, and never a plain payment', () => {
    const storage = memory();
    const store = createPrevTxStore('testnet-10', storage);
    const a = orderTx(1);
    store.keep(a.id, a.tx, 'signed');
    store.keep(paymentTx(2).id, paymentTx(2).tx, 'signed');
    expect(store.list()).toEqual([[a.id, a.tx]]);
    expect([...storage.raw.keys()]).toEqual([`${STORE_KEY_PREFIX}testnet-10`]);
    expect(createPrevTxStore('mainnet', storage).list()).toEqual([]);
    // what the store holds is public: a transaction's fields and the outputs known spent
    expect(JSON.parse(storage.raw.get(`${STORE_KEY_PREFIX}testnet-10`)!)).toEqual([[a.id, a.tx, [], 1]]);
  });

  it('keeps at most STORE_MAX_TXS, the oldest go first', () => {
    const store = createPrevTxStore('n', memory());
    const all = Array.from({ length: STORE_MAX_TXS + 3 }, (_, i) => orderTx(i + 1));
    for (const a of all) store.keep(a.id, a.tx, 'signed');
    const ids = store.list().map(([id]) => id);
    expect(ids).toHaveLength(STORE_MAX_TXS);
    expect(ids[0]).toBe(all[3]!.id);
    expect(ids.at(-1)).toBe(all.at(-1)!.id);
  });

  it('keeps at most STORE_MAX_CHARS of text, the oldest go first, and no entry above STORE_MAX_ENTRY_CHARS', () => {
    const storage = memory();
    const store = createPrevTxStore('n', storage);
    // About 28,000 characters each, under the entry bound: 40 of them are over the store's.
    const big = Array.from({ length: 40 }, (_, i) => orderTx(i + 1, 'ab'.repeat(14_000)));
    for (const a of big) store.keep(a.id, a.tx, 'signed');
    const raw = storage.raw.get(`${STORE_KEY_PREFIX}n`)!;
    expect(raw.length).toBeLessThanOrEqual(STORE_MAX_CHARS);
    const ids = store.list().map(([id]) => id);
    expect(ids.length).toBeLessThan(big.length);
    expect(ids).toEqual(big.slice(big.length - ids.length).map((a) => a.id));
    const huge = orderTx(99, 'cd'.repeat(STORE_MAX_ENTRY_CHARS / 2));
    store.keep(huge.id, huge.tx, 'signed');
    expect(store.list().map(([id]) => id)).not.toContain(huge.id);
  });

  it('forgets a transaction once every output spent without a signature is known spent', () => {
    const store = createPrevTxStore('n', memory());
    const a = orderTx(1);
    store.keep(a.id, a.tx, 'signed');
    // output 1 is a payment: spending it leaves the order output to keep the entry
    store.spent([{ transactionId: a.id, index: 1 }]);
    expect(store.list()).toHaveLength(1);
    store.spent([{ transactionId: a.id.toUpperCase(), index: 0 }]);
    expect(store.list()).toEqual([]);
    const b = orderTx(2);
    store.keep(b.id, b.tx, 'signed');
    store.drop(b.id);
    expect(store.list()).toEqual([]);
  });

  it('drops what is not shaped as a transaction, and reads nothing of damaged or oversized text', () => {
    const storage = memory();
    const key = `${STORE_KEY_PREFIX}n`;
    const a = orderTx(1);
    storage.setItem(key, JSON.stringify([[a.id, a.tx, []], ['zz', a.tx, []], [a.id.slice(2) + 'ff', { ...a.tx, outputs: 'x' }, []], [orderTx(2).id, orderTx(2).tx, ['x']]]));
    expect(createPrevTxStore('n', storage).list()).toEqual([[a.id, a.tx]]);
    storage.setItem(key, '{not json');
    expect(createPrevTxStore('n', storage).list()).toEqual([]);
    storage.setItem(key, ' '.repeat(STORE_MAX_CHARS + 1));
    expect(createPrevTxStore('n', storage).list()).toEqual([]);
    expect(isProofTxShape(a.tx)).toBe(true);
    expect(isProofTxShape({ ...a.tx, lockTime: 0 })).toBe(false);
  });

  it('works without storage, and when the storage throws', () => {
    const a = orderTx(1);
    const none = createPrevTxStore('n', null);
    none.keep(a.id, a.tx, 'signed');
    expect(none.list()).toEqual([]);
    const throwing: StorageLike = { getItem: () => { throw new Error('blocked'); }, setItem: () => { throw new Error('quota'); } };
    const store = createPrevTxStore('n', throwing);
    expect(() => store.keep(a.id, a.tx, 'signed')).not.toThrow();
    expect(store.list()).toEqual([]);
  });
});

describe('the page starts from what this browser kept', () => {
  it('a transaction signed before a reload is given after it without asking the index, which keeps no copy', async () => {
    const storage = memory();
    const placed = orderTx(1);
    const before = createPrevTxSource({ kob, index: () => null, store: createPrevTxStore('n', storage) });
    before.remember(asTxJson(placed));
    // a new page of this browser: the index answers not_kept
    const idx = answering('not_kept');
    const after = createPrevTxSource({ kob, index: () => idx.api, store: createPrevTxStore('n', storage) });
    expect(await after.collect(cancelOf(placed))).toEqual({ [placed.id]: placed.tx });
    expect(idx.calls).toEqual([]);
  });

  it('the cancel signed after it prunes the kept transaction only once the node accepted it', () => {
    const storage = memory();
    const store = createPrevTxStore('n', storage);
    const src = createPrevTxSource({ kob, index: () => null, store });
    const placed = orderTx(1);
    src.remember(asTxJson(placed));
    expect(store.list()).toHaveLength(1);
    const cancel = asTxJson(orderTx(5));
    cancel.inputs = [{ ...cancel.inputs[0]!, transactionId: placed.id, index: 0 }];
    // the cancel itself has a covenant output in this fixture, so it is kept too
    src.remember(cancel);
    // signed, not yet accepted: a refused or unsent cancel can be tried again after a reload
    const ids = store.list().map(([id]) => id);
    expect(ids).toHaveLength(2);
    expect(ids[0]).toBe(placed.id);
    src.accepted(cancel);
    expect(store.list().map(([id]) => id)).toEqual([ids[1]]);
  });

  it('an answer of the index is kept, and one it reports spent is forgotten', async () => {
    const storage = memory();
    const store = createPrevTxStore('n', storage);
    const a = orderTx(1);
    const idx = { txs: async (): Promise<TxsBatchView> => ({ txs: { [a.id]: a.tx }, missing: {} }) };
    // another key's transaction is held by the page only
    await createPrevTxSource({ kob, index: () => idx, store }).collect(cancelOf(a));
    expect(store.list()).toEqual([]);
    // one that created an output of the key's own is kept
    await createPrevTxSource({ kob, index: () => idx, store, own: () => new Set([1]) }).collect(cancelOf(a));
    expect(store.list()).toEqual([[a.id, a.tx]]);
    // another tab of this browser kept b after this page started, so this page asks the index,
    // which reports it spent: it is forgotten
    const fresh = createPrevTxStore('n', memory());
    const src = createPrevTxSource({ kob, index: () => answering('spent').api, store: fresh });
    const b = orderTx(3);
    fresh.keep(b.id, b.tx, 'signed');
    const e = await src.collect(cancelOf(b)).catch((x: unknown) => x);
    expect(e).toBeInstanceOf(PrevTxError);
    expect((e as PrevTxError).code).toBe('prev-tx-spent');
    expect(fresh.list()).toEqual([]);
  });

  it('a tampered entry can withhold a transaction, never misstate one: it is not given, and the index is asked', async () => {
    const storage = memory();
    const a = orderTx(1);
    const other = orderTx(2);
    // the entry under a's id holds another transaction
    storage.setItem(`${STORE_KEY_PREFIX}n`, JSON.stringify([[a.id, other.tx, []]]));
    const store = createPrevTxStore('n', storage);
    const idx = answering('not_kept');
    const src = createPrevTxSource({ kob, index: () => idx.api, store });
    await expect(src.collect(cancelOf(a))).rejects.toMatchObject({ code: 'prev-tx-unkept' });
    expect(idx.calls).toEqual([[a.id]]);
    // the damaged entry is forgotten
    expect(store.list()).toEqual([]);
    // the index gives the true one, which is given and kept
    const good = { txs: async (): Promise<TxsBatchView> => ({ txs: { [a.id]: a.tx }, missing: {} }) };
    storage.setItem(`${STORE_KEY_PREFIX}n`, JSON.stringify([[a.id, other.tx, []]]));
    const src2 = createPrevTxSource({ kob, index: () => good, store: createPrevTxStore('n', storage) });
    expect(await src2.collect(cancelOf(a))).toEqual({ [a.id]: a.tx });
  });
});

describe('what is pushed out first', () => {
  it("over a bound, the transactions that created the key's outputs go before the ones it signed", () => {
    const storage = memory();
    const store = createPrevTxStore('n', storage);
    const signed = [orderTx(1), orderTx(2)];
    for (const a of signed) store.keep(a.id, a.tx, 'signed');
    // many `own` entries after them, by count and by size
    for (let i = 0; i < STORE_MAX_TXS + 10; i++) store.keep(orderTx(100 + i).id, orderTx(100 + i).tx, 'own');
    let ids = store.list().map(([id]) => id);
    expect(ids).toHaveLength(STORE_MAX_TXS);
    expect(ids.slice(0, 2)).toEqual(signed.map((a) => a.id));
    for (let i = 0; i < 40; i++) {
      const fat = orderTx(1_000 + i, 'ab'.repeat(14_000));
      store.keep(fat.id, fat.tx, 'own');
    }
    ids = store.list().map(([id]) => id);
    expect(storage.raw.get(`${STORE_KEY_PREFIX}n`)!.length).toBeLessThanOrEqual(STORE_MAX_CHARS);
    expect(ids.slice(0, 2)).toEqual(signed.map((a) => a.id));
    // kept again as signed, an `own` entry is signed from then on
    const up = orderTx(1_039, 'ab'.repeat(14_000));
    store.keep(up.id, up.tx, 'signed');
    store.keep(up.id, up.tx, 'own');
    expect(JSON.parse(storage.raw.get(`${STORE_KEY_PREFIX}n`)!).find((e: unknown[]) => e[0] === up.id)[3]).toBe(1);
  });

  it('reads an entry of three fields as `own`', () => {
    const storage = memory();
    const a = orderTx(1);
    storage.setItem(`${STORE_KEY_PREFIX}n`, JSON.stringify([[a.id, a.tx, []]]));
    const store = createPrevTxStore('n', storage);
    expect(store.list()).toEqual([[a.id, a.tx]]);
    store.keep(orderTx(2).id, orderTx(2).tx, 'signed');
    expect(JSON.parse(storage.raw.get(`${STORE_KEY_PREFIX}n`)!).map((e: unknown[]) => e[3])).toEqual([0, 1]);
  });
});

describe("a flood of other keys' transactions", () => {
  /** An index that answers every id with `pool`'s transaction under it. */
  const serving = (pool: Map<Hex, ProofTx>) => ({ txs: async (ids: readonly Hex[]): Promise<TxsBatchView> => ({ txs: Object.fromEntries(ids.flatMap((id) => (pool.has(id) ? [[id, pool.get(id)!]] : []))), missing: {} }) });

  it("pushes out none of the key's own, held or stored, and stores nothing of its own", async () => {
    const storage = memory();
    const store = createPrevTxStore('n', storage);
    const pool = new Map<Hex, ProofTx>();
    const mine = orderTx(1);
    const placed = orderTx(2);
    pool.set(mine.id, mine.tx);
    // The page knows which unsigned inputs are the key's: here those that spend `mine`.
    const own = (b: { tx: { inputs: { transactionId: string }[] } }) => new Set(b.tx.inputs.flatMap((inp, i) => (inp.transactionId === mine.id ? [i] : [])));
    const src = createPrevTxSource({ kob, index: () => serving(pool), store, own });
    src.remember(asTxJson(placed));
    expect(await src.collect(cancelOf(mine))).toEqual({ [mine.id]: mine.tx });
    const before = storage.raw.get(`${STORE_KEY_PREFIX}n`);
    // Takes of other keys' orders, many and large: the page holds them for itself only.
    for (let i = 0; i < 2 * HELD_MAX; i++) {
      const theirs = orderTx(10_000 + i, i % 8 === 0 ? 'cd'.repeat(45_000) : '');
      pool.set(theirs.id, theirs.tx);
      await src.collect(cancelOf(theirs));
    }
    expect(storage.raw.get(`${STORE_KEY_PREFIX}n`)).toBe(before);
    expect(src.held()).toBe(2 + HELD_OTHER_MAX);
    // Both of the key's are held still, so the index is not asked for them.
    pool.clear();
    expect(await src.collect(cancelOf(mine))).toEqual({ [mine.id]: mine.tx });
    expect(await src.collect(cancelOf(placed))).toEqual({ [placed.id]: placed.tx });
    // And a new page of this browser has both from the store.
    const after = createPrevTxSource({ kob, index: () => null, store: createPrevTxStore('n', storage) });
    expect(await after.collect(cancelOf(mine))).toEqual({ [mine.id]: mine.tx });
    expect(await after.collect(cancelOf(placed))).toEqual({ [placed.id]: placed.tx });
  });
});
