// A record-only order whose node search did not find it stays in Open orders as unknown: the
// search is not exhaustive, so it proves nothing (an order of a kind with armed, trailing,
// Collected, repeat or large-amount states may live where it did not look). Only an exhaustive
// search that found nothing ends it ('spent', closed). Instead of a Cancel that cannot work, the
// row offers "Search again". A retired record's verdict is kept for 24 h, so it is not searched on
// every load; "Search again", a later sighting and the indexer's view drop it.
import { describe, expect, it } from 'vitest';
import type { Services } from '../../app/services';
import { MemoryRecordStore, recordsFromBuilt, type PlacementRecord, type ResolvedRecord, type StorageLike } from '../../kob/records';
import type { OrderState } from '../../kob/types';
import { loadKobNode } from '../../kob/wasm.node';
import { FakeChain, MAKER, orderViewOf, placeGolden, testAddress } from '../../testing/chain-fixtures';
import { cancellableIds, tabCounts } from './list-model';
import { NOT_FOUND_KEEP_MS, NotFoundVerdicts, RESOLVE_TIMEOUT_MS, RETIRED_RESOLVE_TIMEOUT_MS, forgetVerdicts, loadOrders, resolveTimeoutOf, searchAgain } from './orders-data';
import { buildEntries, countByStatus, describeEntry, rowActions, searchMissed } from './orders-model';

const kob = loadKobNode();
const NET = 'testnet-10';
const CLOCK = { daa: 1000n, unixSeconds: 1_790_000_000n, rateMilli: 10_000 };
const ctx = { kob, clock: CLOCK };
const RETIRED_ASK = kob.retiredTemplates().find((x) => x.label === 'KobAsk 070bb3b2')!.hash;

const recordOf = (golden: string): { rec: PlacementRecord; placed: ReturnType<typeof placeGolden> } => {
  const placed = placeGolden(kob, golden);
  return { placed, rec: recordsFromBuilt(kob, placed.built, { maker: MAKER.pk, network: NET, placedAtUnix: 1_789_999_000n, placedAtDaa: 900n })[0]! };
};
/** The 10,000-unit golden ask: the node search over its continuations is never exhaustive. */
const { rec: pinned, placed } = recordOf('create.ask');
const retired: PlacementRecord = { ...pinned, templateHash: RETIRED_ASK };

const unknownOf = (r: PlacementRecord, retiredHash: string | null): ResolvedRecord => ({
  status: 'unknown', covenantId: r.covenantId, order: null, custody: null, strays: [], stateChanged: false, checked: 21, ...(retiredHash ? { retired: retiredHash } : {}),
});

function services(chain: { getUtxosByAddresses(a: string[]): Promise<unknown[]> }, views: unknown[] = []): Services {
  return {
    kob, config: { network: NET }, sdk: {} as never,
    node: { kind: 'http-mock', getClock: async () => CLOCK, getUtxosByAddresses: (a: string[]) => chain.getUtxosByAddresses(a) },
    indexer: { allOrders: async () => views, strays: async () => [] },
  } as unknown as Services;
}

class MapStorage implements StorageLike {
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

const inOpenOrders = (r: PlacementRecord, res: ResolvedRecord | null) => {
  const row = describeEntry(buildEntries([], [r], res ? new Map([[r.covenantId, res]]) : new Map())[0]!, ctx);
  return { row, counts: tabCounts([{ type: 'single', id: row.id }], new Map([[row.id, row]])) };
};

describe('a record-only order the node search did not find', () => {
  it('under a retired template: unknown, in Open orders, no Cancel, the reason line', () => {
    const { row, counts } = inOpenOrders(retired, unknownOf(retired, RETIRED_ASK));
    expect(row).toMatchObject({ status: 'unknown', live: false, canCancel: false, canRefund: false, canAmend: false, cancelOnly: true });
    expect(searchMissed(row.entry)).toBe(true);
    expect(counts).toEqual({ active: 1, history: 0, all: 1 });
    expect(cancellableIds([row], null)).toEqual([]);
    expect(countByStatus([row])).toEqual({ live: 0, done: 0, unknown: 1 });
  });

  it('kinds the search cannot exhaust never leave Open orders without proof: stop, trailing, Collected, repeat, large amount', () => {
    for (const golden of ['create.condAsk', 'create.condBid', 'create.bid.acc', 'create.ifdBid.repeat', 'create.ifdAsk.repeat', 'create.ifdBid.stopEntry', 'create.ask.twap']) {
      const { rec } = recordOf(golden);
      for (const res of [unknownOf(rec, null), unknownOf(rec, '5a'.repeat(32)), null]) {
        const { row, counts } = inOpenOrders(rec, res);
        expect(row.status, golden).toBe('unknown');
        expect(counts.active, golden).toBe(1);
      }
    }
  });

  it('only an exhaustive search that found nothing ends it (closed, Order history)', () => {
    const { row, counts } = inOpenOrders(retired, { ...unknownOf(retired, RETIRED_ASK), status: 'spent' });
    expect(row.status).toBe('closed');
    expect(counts).toEqual({ active: 0, history: 1, all: 1 });
  });

  it('found at its last proven state: open, with its Cancel', async () => {
    const st = kob.decodeState('KobAsk', retired.state) as OrderState;
    const chain = new FakeChain();
    chain.applyTx(placed.signed.tx);
    chain.add({ transactionId: '6e'.repeat(32), index: 0, amount: retired.value, scriptPublicKey: kob.retiredScriptPublicKey(RETIRED_ASK, st), covenantId: retired.covenantId });
    const store = new MemoryRecordStore();
    await store.put({ ...retired, last: { state: retired.state, txid: '6e'.repeat(32), index: 0, daa: '1000' } });
    const data = await loadOrders(services(chain), MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: null });
    expect(describeEntry(data.entries[0]!, { kob, clock: data.clock })).toMatchObject({ status: 'open', live: true, canCancel: true });
  });

  it('a retired record gets the longer bound on its node lookup', () => {
    expect(resolveTimeoutOf(kob, retired)).toBe(RETIRED_RESOLVE_TIMEOUT_MS);
    expect(resolveTimeoutOf(kob, pinned)).toBe(RESOLVE_TIMEOUT_MS);
  });
});

describe('the kept verdict of a retired record', () => {
  it('within 24 h the next load asks the node nothing and the row stays unknown in Open orders', async () => {
    const storage = new MapStorage();
    const store = new MemoryRecordStore();
    await store.put(retired);
    const first = new FakeChain();
    const a = await loadOrders(services(first), MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(describeEntry(a.entries[0]!, { kob, clock: a.clock }).status).toBe('unknown');
    // one request for the placed and last states, then the candidates in requests of 100: at most 21
    expect(first.calls.length).toBeGreaterThan(1);
    expect(first.calls.length).toBeLessThanOrEqual(21);
    const second = new FakeChain();
    const b = await loadOrders(services(second), MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(second.calls).toHaveLength(0);
    expect(describeEntry(b.entries[0]!, { kob, clock: b.clock }).status).toBe('unknown');
    expect((await store.list()).map((r) => r.covenantId)).toEqual([retired.covenantId]);
  });

  it('expires after 24 h; a changed record, a later sighting and the indexer\'s view drop it; a pinned record is never kept', async () => {
    const storage = new MapStorage();
    let now = 1_000_000;
    const kept = new NotFoundVerdicts(storage, NET, () => now);
    kept.put(retired, unknownOf(retired, RETIRED_ASK));
    expect(kept.get(retired)?.status).toBe('unknown');
    now += NOT_FOUND_KEEP_MS - 1;
    expect(kept.get(retired)).not.toBeNull();
    now += 2;
    expect(kept.get(retired)).toBeNull();
    expect(storage.m.size).toBe(0);
    kept.put(retired, unknownOf(retired, RETIRED_ASK));
    expect(kept.get({ ...retired, last: { state: retired.state, txid: '77'.repeat(32), index: 1, daa: '5' } })).toBeNull();
    expect(storage.m.size).toBe(0);
    kept.put(pinned, unknownOf(pinned, null));
    kept.put(retired, { ...unknownOf(retired, RETIRED_ASK), status: 'spent' });
    expect(storage.m.size).toBe(0);
    // the indexer lists it again: its verdict goes
    const store = new MemoryRecordStore();
    await store.put(retired);
    const real = new NotFoundVerdicts(storage, NET);
    real.put(retired, unknownOf(retired, RETIRED_ASK));
    const view = { ...orderViewOf(kob, placed.snapshots[0]!), status: 'cancelled', state_known: false };
    await loadOrders(services(new FakeChain(), [view]), MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(storage.m.size).toBe(0);
    // a later sighting live drops it too
    real.put(retired, unknownOf(retired, RETIRED_ASK));
    const st = kob.decodeState('KobAsk', retired.state) as OrderState;
    const chain = new FakeChain();
    chain.add({ transactionId: '6f'.repeat(32), index: 0, amount: retired.value, scriptPublicKey: kob.retiredScriptPublicKey(RETIRED_ASK, st), covenantId: retired.covenantId });
    const svc = services(chain);
    forgetVerdicts(svc, retired, storage);
    expect(storage.m.size).toBe(0);
    real.put(retired, unknownOf(retired, RETIRED_ASK));
    // with the kept verdict the node is not asked; Search again drops it and the node finds the order
    const kept1 = await loadOrders(svc, MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(chain.calls).toHaveLength(0);
    expect(describeEntry(kept1.entries[0]!, { kob, clock: kept1.clock }).status).toBe('unknown');
    forgetVerdicts(svc, retired, storage);
    const found = await loadOrders(svc, MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(describeEntry(found.entries[0]!, { kob, clock: found.clock }).status).toBe('open');
    expect(storage.m.size).toBe(0);
  });

  it('a failed node keeps nothing, and broken storage is ignored', async () => {
    const storage = new MapStorage();
    const store = new MemoryRecordStore();
    await store.put(retired);
    const down = { getUtxosByAddresses: async () => { throw new Error('node down'); } };
    const data = await loadOrders(services(down), MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(describeEntry(data.entries[0]!, { kob, clock: data.clock }).status).toBe('unknown');
    expect(storage.m.size).toBe(0);
    const broken: StorageLike = { getItem: () => { throw new Error('blocked'); }, setItem: () => { throw new Error('quota'); }, removeItem: () => { throw new Error('blocked'); } };
    const v = new NotFoundVerdicts(broken, NET);
    expect(() => v.put(retired, unknownOf(retired, RETIRED_ASK))).not.toThrow();
    expect(() => v.forget(retired.covenantId)).not.toThrow();
    expect(v.get(retired)).toBeNull();
    storage.setItem(`kob.notfound.v1:${NET}:${retired.covenantId}`, '{not json');
    expect(new NotFoundVerdicts(storage, NET).get(retired)).toBeNull();
  });
});

describe('the actions of an unknown row and "Search again"', () => {
  it('an unknown row keeps its Cancel (it stops safely when nothing locates it), except a record-only retired one; a live row has Cancel only', () => {
    const pinnedRow = inOpenOrders(pinned, unknownOf(pinned, null)).row;
    expect(rowActions(pinnedRow)).toEqual({ unknownState: true, cancellable: true });
    const retiredRow = inOpenOrders(retired, unknownOf(retired, RETIRED_ASK)).row;
    expect(rowActions(retiredRow)).toEqual({ unknownState: true, cancellable: false });
    const liveRow = { ...pinnedRow, live: true, status: 'open' as const };
    expect(rowActions(liveRow)).toEqual({ unknownState: false, cancellable: true });
    expect(rowActions({ ...pinnedRow, oldTemplate: true })).toEqual({ unknownState: false, cancellable: false });
  });

  it('asks the indexer\'s single-order view first, starts the node search from the state it proves, and the next load uses the answer', async () => {
    const st = kob.decodeState('KobAsk', retired.state) as OrderState;
    const chain = new FakeChain();
    chain.add({ transactionId: '7a'.repeat(32), index: 0, amount: retired.value, scriptPublicKey: kob.retiredScriptPublicKey(RETIRED_ASK, st), covenantId: retired.covenantId });
    const asked: string[] = [];
    const view = { ...orderViewOf(kob, placed.snapshots[0]!), current: { txid: '7a'.repeat(32), index: 0, value: retired.value }, state_known: true, current_daa: 1000 };
    const svc = {
      ...services(chain),
      indexer: { allOrders: async () => [], strays: async () => [], order: async (id: string) => (asked.push(id), view) },
    } as unknown as Services;
    const storage = new MapStorage();
    const store = new MemoryRecordStore();
    await store.put(retired);
    new NotFoundVerdicts(storage, NET).put(retired, unknownOf(retired, RETIRED_ASK));
    const res = await searchAgain(svc, store, retired, { spkToAddress: testAddress, storage });
    expect(asked).toEqual([retired.covenantId]);
    expect(res?.status).toBe('live');
    expect((await store.get(retired.covenantId))?.last?.txid).toBe('7a'.repeat(32));
    // the kept verdict went; the session verdict answers the next load without the node
    expect(storage.m.size).toBe(0);
    const n = chain.calls.length;
    const next = await loadOrders(svc, MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(chain.calls.length).toBe(n);
    expect(describeEntry(next.entries[0]!, { kob, clock: next.clock }).status).toBe('open');
  });
});
