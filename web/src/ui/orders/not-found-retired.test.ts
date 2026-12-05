// A record-only order under a retired template whose node search finished without finding it reads
// "not found on the node": a row of Order history without a Cancel. Its verdict is kept in browser
// storage, so the next load does not search again. A pinned template's order, a search that did not
// finish and an order found at its last proven state keep their status.
import { describe, expect, it } from 'vitest';
import type { Services } from '../../app/services';
import { MemoryRecordStore, recordsFromBuilt, type PlacementRecord, type ResolvedRecord, type StorageLike } from '../../kob/records';
import type { OrderState } from '../../kob/types';
import { loadKobNode } from '../../kob/wasm.node';
import { FakeChain, MAKER, placeGolden, testAddress } from '../../testing/chain-fixtures';
import { cancellableIds, filterItems, tabCounts } from './list-model';
import { NotFoundVerdicts, RESOLVE_TIMEOUT_MS, RETIRED_RESOLVE_TIMEOUT_MS, loadOrders, resolveTimeoutOf } from './orders-data';
import { buildEntries, countByStatus, describeEntry, isNotFoundRetired } from './orders-model';
import { orderEnded } from './orders-sort';

const kob = loadKobNode();
const NET = 'testnet-10';
const CLOCK = { daa: 1000n, unixSeconds: 1_790_000_000n, rateMilli: 10_000 };
const ctx = { kob, clock: CLOCK };
const RETIRED_ASK = kob.retiredTemplates().find((x) => x.label === 'KobAsk 070bb3b2')!.hash;

/** The 10,000-unit golden ask: the node search over its continuations is never exhaustive. */
const placed = placeGolden(kob, 'create.ask');
const pinned = recordsFromBuilt(kob, placed.built, { maker: MAKER.pk, network: NET, placedAtUnix: 1_789_999_000n, placedAtDaa: 900n })[0]!;
const retired: PlacementRecord = { ...pinned, templateHash: RETIRED_ASK };

const unknownOf = (r: PlacementRecord, retiredHash: string | null): ResolvedRecord => ({
  status: 'unknown', covenantId: r.covenantId, order: null, custody: null, strays: [], stateChanged: false, checked: 21, ...(retiredHash ? { retired: retiredHash } : {}),
});

function services(chain: { getUtxosByAddresses(a: string[]): Promise<unknown[]> }): Services {
  return {
    kob, config: { network: NET }, sdk: {} as never,
    node: { kind: 'http-mock', getClock: async () => CLOCK, getUtxosByAddresses: (a: string[]) => chain.getUtxosByAddresses(a) },
    indexer: { allOrders: async () => [], strays: async () => [] },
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

describe('the status of a record-only order the node search did not find', () => {
  it('under a retired template, a finished search: not found on the node, in Order history, no Cancel', () => {
    const entries = buildEntries([], [retired], new Map([[retired.covenantId, unknownOf(retired, RETIRED_ASK)]]));
    expect(isNotFoundRetired(entries[0]!)).toBe(true);
    const row = describeEntry(entries[0]!, ctx);
    expect(row).toMatchObject({ status: 'not-found', live: false, canCancel: false, canRefund: false, canAmend: false, cancelOnly: true });
    expect(orderEnded(row)).toBe(true);
    expect(cancellableIds([row], null)).toEqual([]);
    const items = [{ type: 'single' as const, id: row.id }];
    const rows = new Map([[row.id, row]]);
    expect(filterItems(items, rows, 'active')).toEqual([]);
    expect(filterItems(items, rows, 'history')).toEqual(items);
    expect(tabCounts(items, rows)).toEqual({ active: 0, history: 1, all: 1 });
    expect(countByStatus([row])).toEqual({ live: 0, done: 1, unknown: 0 });
  });

  it('under a pinned template: unknown as before, in Open orders', () => {
    const row = describeEntry(buildEntries([], [pinned], new Map([[pinned.covenantId, unknownOf(pinned, null)]]))[0]!, ctx);
    expect(row.status).toBe('unknown');
    expect(tabCounts([{ type: 'single', id: row.id }], new Map([[row.id, row]]))).toEqual({ active: 1, history: 0, all: 1 });
  });

  it('a search that failed or timed out gives no verdict: unknown, in Open orders', () => {
    const row = describeEntry(buildEntries([], [retired], new Map())[0]!, ctx);
    expect(row.status).toBe('unknown');
    expect(tabCounts([{ type: 'single', id: row.id }], new Map([[row.id, row]]))).toEqual({ active: 1, history: 0, all: 1 });
  });

  it('found at its last proven state: open, with its Cancel', async () => {
    const st = kob.decodeState('KobAsk', retired.state) as OrderState;
    const chain = new FakeChain();
    chain.applyTx(placed.signed.tx);
    chain.add({ transactionId: '6e'.repeat(32), index: 0, amount: retired.value, scriptPublicKey: kob.retiredScriptPublicKey(RETIRED_ASK, st), covenantId: retired.covenantId });
    const rec = { ...retired, last: { state: retired.state, txid: '6e'.repeat(32), index: 0, daa: '1000' } };
    const store = new MemoryRecordStore();
    await store.put(rec);
    const data = await loadOrders(services(chain), MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: null });
    expect(describeEntry(data.entries[0]!, { kob, clock: data.clock })).toMatchObject({ status: 'open', live: true, canCancel: true });
  });

  it('a retired record gets the longer bound on its node lookup', () => {
    expect(resolveTimeoutOf(kob, retired)).toBe(RETIRED_RESOLVE_TIMEOUT_MS);
    expect(resolveTimeoutOf(kob, pinned)).toBe(RESOLVE_TIMEOUT_MS);
  });
});

describe('the kept verdict of a retired record', () => {
  it('is searched once: the next load uses the kept verdict and asks the node nothing', async () => {
    const storage = new MapStorage();
    const store = new MemoryRecordStore();
    await store.put(retired);
    const first = new FakeChain();
    const a = await loadOrders(services(first), MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(describeEntry(a.entries[0]!, { kob, clock: a.clock }).status).toBe('not-found');
    // one request for the placed and last states, then the candidates in requests of 100: at most 21
    expect(first.calls.length).toBeGreaterThan(1);
    expect(first.calls.length).toBeLessThanOrEqual(21);
    expect(storage.m.has(`kob.notfound.v1:${NET}:${retired.covenantId}`)).toBe(true);
    // a new node object, so no verdict of this session: only the kept one answers
    const second = new FakeChain();
    const b = await loadOrders(services(second), MAKER.pk, store, { spkToAddress: testAddress, verdictStorage: storage });
    expect(second.calls).toHaveLength(0);
    expect(describeEntry(b.entries[0]!, { kob, clock: b.clock }).status).toBe('not-found');
    // the record stays in the store
    expect((await store.list()).map((r) => r.covenantId)).toEqual([retired.covenantId]);
  });

  it('a record that changed drops it and is searched again; a pinned record is never kept', async () => {
    const storage = new MapStorage();
    const kept = new NotFoundVerdicts(storage, NET);
    kept.put(retired, unknownOf(retired, RETIRED_ASK));
    expect(kept.get(retired)?.status).toBe('unknown');
    const moved = { ...retired, last: { state: retired.state, txid: '77'.repeat(32), index: 1, daa: '5' } };
    expect(kept.get(moved)).toBeNull();
    expect(storage.m.size).toBe(0);
    kept.put(pinned, unknownOf(pinned, null));
    kept.put(retired, { ...unknownOf(retired, RETIRED_ASK), status: 'spent' });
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
    expect(v.get(retired)).toBeNull();
    storage.setItem(`kob.notfound.v1:${NET}:${retired.covenantId}`, '{not json');
    expect(new NotFoundVerdicts(storage, NET).get(retired)).toBeNull();
  });
});
