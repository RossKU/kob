// The wallet's direct fill attempts in the Portfolio and the Activity log: an accepted take becomes
// Filled once the indexer lists its txid, a lost race reads "Not filled" with its reason, every
// attempt is a row of Order history (counted), only filled ones are Trade history lines, the
// Activity "Mine only" keeps a take's row, and the KOB backup carries the attempts.
import { describe, expect, it } from 'vitest';
import { MemoryRecordStore, recordsFromBuilt } from '../../kob/records';
import { TakeStore, takeFilled, type TakeEntry, type TakeStorage } from '../../kob/takes';
import { loadKobNode } from '../../kob/wasm.node';
import { MAKER, placeGolden } from '../../testing/chain-fixtures';
import { DEFAULT_PREFS, filterRows, isMineRow, type ActivityRow } from '../activity/activity-model';
import { filterItems, itemMemberIds, tabCounts, withTakeItems, type ListItem } from './list-model';
import { applyImport, backupFileText, parseImport } from './recover';
import { confirmTakes, listedTakeTxids, takePrice, takeReasonText, takeRowStatus, takesOfMarket } from './take-history';

const kob = loadKobNode();
const NET = 'testnet-10';
const TOKEN = 'ab'.repeat(32);
const OTHER_TOKEN = 'ef'.repeat(32);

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
  version: 1, txid: n.toString(16).padStart(64, '0'), token: TOKEN, side: 'buy', amount: '400000000', kas: '1004000000', fee: '5000', scale: '100000000',
  orders: ['cd'.repeat(32)], daa: null, atUnix: String(1_790_000_000 + n), status: 'accepted', ...o,
});

const indexerListing = (txids: Record<string, string[]>) => {
  const asked: string[] = [];
  return {
    asked,
    trades: async (token: string) => {
      asked.push(token);
      return { token, price_basis: '', items: (txids[token] ?? []).map((txid, id) => ({ id, txid, ts: 0, daa: 0, price: '0', amount: '0', quote: '0', side: 'buy' as const, fills: 1, confirmations: null, settled: true })), next_cursor: null };
    },
  };
};

describe('the status of an attempt', () => {
  it('an accepted take is pending until the indexer lists its txid, then filled; a dropped one listed later is filled too', async () => {
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    store.put(entry(1));
    store.put(entry(2, { status: 'dropped', reason: 'race' }));
    store.put(entry(3, { token: OTHER_TOKEN }));
    store.put(entry(4, { status: 'failed', reason: 'race' }));
    expect(takeRowStatus(store.list().find((e) => e.txid === entry(1).txid)!)).toBe('pending');
    const idx = indexerListing({ [TOKEN]: [entry(1).txid, entry(2).txid] });
    const listed = await listedTakeTxids(idx, store.list());
    // one read per token with an unsettled attempt
    expect(idx.asked.sort()).toEqual([TOKEN, OTHER_TOKEN].sort());
    expect(confirmTakes(store, store.list(), listed)).toBe(true);
    const by = new Map(store.list().map((e) => [e.txid, e]));
    expect(by.get(entry(1).txid)!.status).toBe('confirmed');
    expect(takeRowStatus(by.get(entry(1).txid)!)).toBe('filled');
    expect(by.get(entry(2).txid)!.status).toBe('confirmed');
    expect(by.get(entry(3).txid)!.status).toBe('accepted');
    expect(by.get(entry(4).txid)!.status).toBe('failed');
  });

  it('not filled: a lost race says the order was taken first, a refusal its own text', () => {
    expect(takeRowStatus(entry(1, { status: 'failed', reason: 'race' }))).toBe('not-filled');
    expect(takeReasonText(entry(1, { status: 'failed', reason: 'race' }))).toBe('the order was taken first');
    expect(takeReasonText(entry(1, { status: 'dropped', reason: 'race' }))).toBe('the order was taken first');
    expect(takeReasonText(entry(1, { status: 'failed', reason: 'other', reasonText: 'The fee is too low.' }))).toBe('The fee is too low.');
    expect(takeReasonText(entry(1, { status: 'confirmed' }))).toBeNull();
    // the price tried: KAS per scale base units
    expect(takePrice(entry(1))).toBe(251_000_000n);
  });
});

describe('Order history and Trade history', () => {
  const p = placeGolden(kob, 'create.ask');
  const rec = recordsFromBuilt(kob, p.built, { maker: MAKER.pk, network: NET, placedAtUnix: 1_790_000_002n, placedAtDaa: 900n })[0]!;
  const orders: ListItem[] = [{ type: 'single', id: rec.covenantId }];
  const rows = new Map([[rec.covenantId, { live: true, status: 'open' } as never]]);
  const takes = [entry(5, { status: 'confirmed' }), entry(4, { status: 'accepted' }), entry(3, { status: 'failed', reason: 'race' }), entry(1, { status: 'dropped', reason: 'race', token: OTHER_TOKEN })];

  it('every attempt is a row of Order history, placed by time among the orders, and counted', () => {
    const items = withTakeItems(orders, takes, () => 1_790_000_002n);
    expect(items.map((i) => (i.type === 'take' ? `take:${i.take.txid.slice(-1)}` : 'order'))).toEqual(['take:5', 'take:4', 'take:3', 'order', 'take:1']);
    expect(tabCounts(items, rows)).toEqual({ active: 1, history: 4, all: 5 });
    expect(filterItems(items, rows, 'history').every((i) => i.type === 'take')).toBe(true);
    expect(filterItems(items, rows, 'active').map((i) => i.id)).toEqual([rec.covenantId]);
    expect(items.flatMap(itemMemberIds)).toEqual([rec.covenantId]);
  });

  it('"This market" keeps the takes of its token; Trade history has only the filled ones', () => {
    expect(takesOfMarket(takes, { base: TOKEN }).map((e) => e.txid.slice(-1))).toEqual(['5', '4', '3']);
    expect(takesOfMarket(takes, { base: TOKEN, quote: OTHER_TOKEN })).toEqual([]);
    expect(takesOfMarket(takes, null)).toHaveLength(4);
    expect(takes.filter(takeFilled).map((e) => e.txid.slice(-1))).toEqual(['5', '4']);
  });
});

describe('the Activity log\'s "Mine only"', () => {
  const row = (txid: string): ActivityRow => ({
    key: txid, txid, kind: 'fill', kinds: ['fill'], side: 'buy', market: { kind: 'token', token: TOKEN }, moreMarkets: 0, orders: ['cd'.repeat(32)], placed: 0,
    amount: null, value: null, price: null, pairSide: null, counterparty: null, daa: 1, timeMs: null, timeEstimated: false, confirmations: null, settled: true, seq: 0,
  });
  it('keeps the row of a take of the wallet, whose orders are other makers\'', () => {
    const mine = entry(7).txid;
    const other = entry(8).txid;
    const prefs = { ...DEFAULT_PREFS, mine: true };
    const out = filterRows([row(mine), row(other)], { prefs, market: { kind: 'all' }, mine: MAKER.pk, makersOf: () => ['99'.repeat(32)], ownTxids: new Set([mine]) });
    expect(out.map((r) => r.txid)).toEqual([mine]);
    expect(isMineRow(row(mine), MAKER.pk, [], new Set([mine]))).toBe(true);
    expect(isMineRow(row(other), MAKER.pk, [], new Set([mine]))).toBe(false);
    expect(filterRows([row(mine), row(other)], { prefs, market: { kind: 'all' }, mine: MAKER.pk, makersOf: () => [] })).toEqual([]);
  });
});

describe('the KOB backup carries the attempts', () => {
  const recs = recordsFromBuilt(kob, placeGolden(kob, 'create.ask').built, { maker: MAKER.pk, network: NET, placedAtUnix: 1_789_999_000n, placedAtDaa: 900n });

  it('round trip: exported under `takes`, imported into the take store, kept ones stay', async () => {
    const takes = [entry(2, { status: 'confirmed' }), entry(1, { status: 'failed', reason: 'race' })];
    const text = backupFileText(recs, NET, Date.UTC(2026, 11, 1), takes);
    const json = JSON.parse(text);
    expect(json).toMatchObject({ format: 'kob-backup', version: 1 });
    expect(json.takes).toHaveLength(2);
    const p = parseImport(text, kob, { network: NET, maker: MAKER.pk });
    expect(p.ok).toBe(true);
    if (!p.ok) return;
    expect(p.result.takes).toHaveLength(2);
    expect(p.result.takesRejected).toBe(0);
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    store.put(entry(2, { status: 'accepted' }));
    const res = await applyImport(new MemoryRecordStore(), p.result, store);
    expect(res).toMatchObject({ added: recs.length, takes: 1 });
    expect(store.list().map((e) => [e.txid.slice(-1), e.status])).toEqual([['2', 'accepted'], ['1', 'failed']]);
  });

  it('a backup without the key imports as before; a malformed attempt is left out', async () => {
    const text = backupFileText(recs, NET, Date.UTC(2026, 11, 1));
    expect('takes' in JSON.parse(text)).toBe(false);
    const p = parseImport(text, kob, { network: NET, maker: MAKER.pk });
    expect(p.ok && p.result.records.length).toBe(recs.length);
    if (!p.ok) return;
    expect(p.result.takes).toBeUndefined();
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    expect(await applyImport(new MemoryRecordStore(), p.result, store)).toEqual({ added: recs.length, kept: 0 });
    const bad = JSON.parse(backupFileText(recs, NET, 0, [entry(1)]));
    bad.takes.push({ txid: 'zz' });
    const q = parseImport(JSON.stringify(bad), kob, { network: NET, maker: MAKER.pk });
    expect(q.ok && [q.result.takes?.length, q.result.takesRejected]).toEqual([1, 1]);
  });
});
