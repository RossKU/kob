// The wallet's direct fills from the book (kob/takes.ts): what a take transaction trades, the
// store (newest first, one entry per txid, capped, corrupt storage), and where an attempt is
// recorded: an accepted take in `commitAccepted`, a refused one in `recordTakeFailure`.
import { describe, expect, it } from 'vitest';
import { commitAccepted } from '../app/commit';
import { recordTakeFailure } from '../ui/confirm/send';
import type { BookOrderUtxo, BookView, OrderPlan, PlanEnv } from './plan-types';
import { errors } from './plan-types';
import { planOrder } from './plan';
import { MemoryRecordStore } from './records';
import { TAKES_CACHE_CAP, TAKES_CAP, TakeStore, capTakes, isTakeEntry, takeAttemptOf, type TakeEntry, type TakeStorage } from './takes';
import { CLOCK, KAS, MAKER_PK, OTHER_PK, TOK, keyUtxo, kob, makeEnv, market3x3, tokenUtxo } from '../testing/fixtures';
import { snapshotOfRecovered } from '../testing/chain-fixtures';

const K = kob();
const M = market3x3();
const NET = 'testnet-10';

/** A resting order of OTHER_PK, placed for real and read back as the node would confirm it. */
function resting(side: 'sell' | 'buy', price: bigint, amount: bigint) {
  const env: PlanEnv = {
    ...makeEnv({ market: M, book: { asks: [], bids: [] } }), maker: OTHER_PK,
    funding: [keyUtxo(10_000n * KAS, OTHER_PK)], tokenUtxos: [tokenUtxo(M, 1_000n * TOK, 10n * KAS, OTHER_PK)],
  };
  const p = planOrder(env, { type: 'limit', side, amount, price, minFill: TOK });
  expect(errors(p)).toEqual([]);
  const snap = snapshotOfRecovered(K.recoverOrders(p.built!.tx)[0]!, CLOCK.daa - 1000n);
  return { row: { covenantId: snap.covenantId, price, amount, tip: 0n }, utxo: { covenantId: snap.covenantId, order: snap.order, custody: snap.custody } as BookOrderUtxo };
}

/** A buy of 4 tokens taken from two resting asks of OTHER_PK. */
function aTake(clock = CLOCK, asks: [ReturnType<typeof resting>, ReturnType<typeof resting>] = [resting('sell', 250_000_000n, 2n * TOK), resting('sell', 251_000_000n, 3n * TOK)]): OrderPlan {
  const [a1, a2] = asks;
  const level = (r: ReturnType<typeof resting>) => ({ price: r.row.price, amount: r.row.amount, orders: 1 });
  const book: BookView = { asks: [a1, a2].map(level), bids: [], askOrders: [a1.row, a2.row], bidOrders: [] };
  const env = { ...makeEnv({ book, tokenAmounts: [100n * TOK], clock }), bookOrders: new Map([a1, a2].map((r) => [r.row.covenantId.toLowerCase(), r.utxo])) };
  const p = planOrder(env, { type: 'limit', side: 'buy', amount: 4n * TOK, price: 255_000_000n, crossing: 'take' });
  expect(errors(p)).toEqual([]);
  expect(p.take).toBeTruthy();
  return p;
}

/** A plain resting limit, which takes nothing. */
const aLimit = (): OrderPlan => planOrder(makeEnv({ market: M }), { type: 'limit', side: 'sell', amount: TOK, price: 300_000_000n });

class MapStorage implements TakeStorage {
  m = new Map<string, string>();
  getItem(k: string) {
    return this.m.get(k) ?? null;
  }
  setItem(k: string, v: string) {
    this.m.set(k, v);
  }
  removeItem(k: string) {
    this.m.delete(k);
  }
}

const entry = (n: number, o: Partial<TakeEntry> = {}): TakeEntry => ({
  version: 1, txid: n.toString(16).padStart(64, '0'), token: 'ab'.repeat(32), side: 'buy', amount: '400000000', kas: '1003000000', fee: '5000', scale: '100000000',
  orders: ['cd'.repeat(32)], daa: null, atUnix: String(1_790_000_000 + n), status: 'accepted', ...o,
});

describe('what a take transaction trades', () => {
  it('a take: its token, side, amount, KAS net of the fee, the fee and the orders it fills', () => {
    const p = aTake();
    const a = takeAttemptOf(K, p.built!, MAKER_PK)!;
    expect(a).toMatchObject({ txid: p.built!.tx.id, token: M.covenantId, side: 'buy', amount: (4n * TOK).toString(), kas: p.take!.kas.toString(), scale: p.take!.scale.toString() });
    expect(a.orders).toHaveLength(2);
    // the outpoint each order had when the take was built
    expect(Object.keys(a.spent!).sort()).toEqual([...a.orders].sort());
    expect(Object.values(a.spent!).every((o) => /^[0-9a-f]{64}:\d+$/.test(o))).toBe(true);
    expect(BigInt(a.fee)).toBeGreaterThan(0n);
  });

  it('a transaction that takes nothing is none', () => {
    expect(takeAttemptOf(K, aLimit().built!, MAKER_PK)).toBeNull();
  });
});

describe('the take store', () => {
  it('keeps newest first, one entry per txid, under its key', () => {
    const storage = new MapStorage();
    const s = new TakeStore(storage, NET, MAKER_PK);
    s.put(entry(1));
    s.put(entry(3));
    s.put(entry(2));
    s.put(entry(3, { status: 'confirmed' }));
    expect(s.list().map((e) => [e.txid.slice(-1), e.status])).toEqual([['3', 'confirmed'], ['2', 'accepted'], ['1', 'accepted']]);
    expect(storage.m.has(`kob.takes.v1:${NET}:${MAKER_PK}`)).toBe(true);
    expect(s.merge([entry(1, { status: 'failed', payer: MAKER_PK }), entry(4, { payer: MAKER_PK })])).toEqual({ added: 1, skipped: 0 });
    expect(s.list().find((e) => e.txid.endsWith('1'))!.status).toBe('accepted');
    expect(s.setStatus(entry(2).txid, 'confirmed', ['accepted'])).toBe(true);
    expect(s.setStatus(entry(2).txid, 'dropped', ['accepted'])).toBe(false);
  });

  it("caps the wallet's attempts at TAKES_CAP (failed first, then the oldest confirmed) and the indexer's cache at TAKES_CACHE_CAP; a cut says so", () => {
    const many = Array.from({ length: TAKES_CAP + 3 }, (_, i) => entry(TAKES_CAP + 3 - i)); // newest first
    many[0] = { ...many[0]!, status: 'failed' }; // newest, failed: goes first whatever its age
    many[100] = { ...many[100]!, status: 'failed' };
    many[300] = { ...many[300]!, status: 'confirmed' };
    many[TAKES_CAP + 2] = { ...many[TAKES_CAP + 2]!, status: 'confirmed' }; // the oldest, confirmed
    const a = capTakes(many);
    expect(a.list).toHaveLength(TAKES_CAP);
    const gone = many.filter((e) => !a.list.includes(e)).map((e) => e.txid);
    expect(gone.sort()).toEqual([many[0]!.txid, many[100]!.txid, many[TAKES_CAP + 2]!.txid].sort());
    expect(a.cut).toBe(true);
    // only failed ones dropped: no confirmed history cut
    const b = capTakes(many.slice(0, TAKES_CAP + 2));
    expect(b.cut).toBe(false);
    // the cache has its own cap, oldest first, and a cut of it says so
    const cache = Array.from({ length: TAKES_CACHE_CAP + 1 }, (_, i) => ({ ...entry(5000 - i, { status: 'confirmed' }), fromIndexer: true, source: 'http://ix' }));
    const c = capTakes([...many.slice(0, 10), ...cache]);
    expect(c.list.filter((e) => e.fromIndexer)).toHaveLength(TAKES_CACHE_CAP);
    expect(c.list.some((e) => e.txid === cache.at(-1)!.txid)).toBe(false);
    expect(c.cut).toBe(true);
    const s = new TakeStore(new MapStorage(), NET, MAKER_PK);
    for (const e of [...many].reverse()) s.put(e);
    expect(s.list()).toHaveLength(TAKES_CAP);
    expect(s.historyCut()).toBe(true);
  });

  it('corrupt or blocked storage: malformed entries are dropped, and the store works from memory', () => {
    const storage = new MapStorage();
    storage.setItem(`kob.takes.v1:${NET}:${MAKER_PK}`, JSON.stringify([entry(1), { txid: 'zz' }, entry(1)]));
    expect(new TakeStore(storage, NET, MAKER_PK).list()).toHaveLength(1);
    storage.setItem(`kob.takes.v1:${NET}:${MAKER_PK}`, '{not json');
    expect(new TakeStore(storage, NET, MAKER_PK).list()).toEqual([]);
    const broken: TakeStorage = { getItem: () => { throw new Error('blocked'); }, setItem: () => { throw new Error('quota'); }, removeItem: () => { throw new Error('blocked'); } };
    const s = new TakeStore(broken, NET, MAKER_PK);
    expect(() => s.put(entry(1))).not.toThrow();
    expect(s.persistent()).toBe(false);
    expect(s.list()).toHaveLength(1);
    expect(isTakeEntry({ ...entry(1), status: 'lost' })).toBe(false);
  });
});

describe('where an attempt is recorded', () => {
  const services = { kob: K, config: { network: NET }, tracker: { trackFromBuilt: () => [] } } as never;
  const clock = { daa: 5000n, unixSeconds: 1_790_000_123n, rateMilli: 10_000 };

  it('commitAccepted keeps an accepted take, and nothing for any other transaction', async () => {
    const takes = new TakeStore(new MapStorage(), NET, MAKER_PK);
    const p = aTake();
    await commitAccepted({ services, records: new MemoryRecordStore(), built: p.built!, maker: MAKER_PK, txid: p.built!.tx.id, clock, takes });
    expect(takes.list()).toEqual([expect.objectContaining({ txid: p.built!.tx.id, status: 'accepted', daa: '5000', atUnix: '1790000123', payer: MAKER_PK.toLowerCase() })]);
    await commitAccepted({ services, records: new MemoryRecordStore(), built: aLimit().built!, maker: MAKER_PK, txid: aLimit().built!.tx.id, clock, takes });
    expect(takes.list()).toHaveLength(1);
    // a store that throws does not break the commit
    const broken = { put: () => { throw new Error('x'); } } as unknown as TakeStore;
    await expect(commitAccepted({ services, records: new MemoryRecordStore(), built: p.built!, maker: MAKER_PK, txid: p.built!.tx.id, clock, takes: broken })).resolves.toEqual([]);
  });

  it('a refused take is kept as failed: a lost race as such, another refusal with its text', () => {
    const takes = new TakeStore(new MapStorage(), NET, MAKER_PK);
    const p = aTake();
    recordTakeFailure(K, takes, p.built!, MAKER_PK, 'double-spend', 'An input of this transaction is already being spent by another transaction.', 1_790_000_200n);
    expect(takes.list()[0]).toMatchObject({ status: 'failed', reason: 'race', reasonText: null, atUnix: '1790000200', payer: MAKER_PK.toLowerCase() });
    recordTakeFailure(K, takes, p.built!, MAKER_PK, 'fee-too-low', 'The fee is below the node\'s minimum.');
    expect(takes.list()[0]).toMatchObject({ status: 'failed', reason: 'other', reasonText: 'The fee is below the node\'s minimum.' });
    recordTakeFailure(K, takes, aLimit().built!, MAKER_PK, 'orphan', 'x');
    expect(takes.list()).toHaveLength(1);
  });
});

describe('a take retried after a lost race', () => {
  const services = { kob: K, config: { network: NET }, tracker: { trackFromBuilt: () => [] } } as never;
  const clock = { daa: CLOCK.daa, unixSeconds: 1_790_000_123n, rateMilli: 10_000 };
  const race = 'An input of this transaction is already being spent by another transaction.';

  it('the same transaction sent again: one attempt, the refused one replaced by the accepted one', async () => {
    const first = aTake();
    const again = first;
    const takes = new TakeStore(new MapStorage(), NET, MAKER_PK);
    recordTakeFailure(K, takes, first.built!, MAKER_PK, 'orphan', race, 1_790_000_100n);
    await commitAccepted({ services, records: new MemoryRecordStore(), built: again.built!, maker: MAKER_PK, txid: again.built!.tx.id, clock, takes });
    expect(takes.list().map((e) => e.status)).toEqual(['accepted']);
  });

  it('planned again at a later DAA it is another transaction: two attempts, the first not filled (the race), the second filled', async () => {
    const asks: [ReturnType<typeof resting>, ReturnType<typeof resting>] = [resting('sell', 250_000_000n, 2n * TOK), resting('sell', 251_000_000n, 3n * TOK)];
    const first = aTake(CLOCK, asks);
    const again = aTake({ ...CLOCK, daa: CLOCK.daa + 1n }, asks);
    // its lock time follows the node's DAA, so a later DAA makes another transaction
    expect(again.built!.tx.lockTime).not.toBe(first.built!.tx.lockTime);
    expect(again.built!.tx.id).not.toBe(first.built!.tx.id);
    const takes = new TakeStore(new MapStorage(), NET, MAKER_PK);
    recordTakeFailure(K, takes, first.built!, MAKER_PK, 'orphan', race, 1_790_000_100n);
    await commitAccepted({ services, records: new MemoryRecordStore(), built: again.built!, maker: MAKER_PK, txid: again.built!.tx.id, clock, takes });
    expect(takes.list().map((e) => [e.txid, e.status, e.reason ?? null])).toEqual([[again.built!.tx.id, 'accepted', null], [first.built!.tx.id, 'failed', 'race']]);
  });
});
