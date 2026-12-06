// The wallet's direct fill attempts in the Portfolio and the Activity log: an accepted take becomes
// Filled once the indexer lists its txid, a lost race reads "Not filled" with its reason, every
// attempt is a row of Order history (counted), only filled ones are Trade history lines, the
// Activity "Mine only" keeps a take's row, and the KOB backup carries the attempts.
import { describe, expect, it } from 'vitest';
import { MemoryRecordStore, recordsFromBuilt } from '../../kob/records';
import { TAKE_REASON_MAX, TakeStore, takeFilled, type TakeEntry, type TakeStorage } from '../../kob/takes';
import { loadKobNode } from '../../kob/wasm.node';
import { MAKER, placeGolden } from '../../testing/chain-fixtures';
import { DEFAULT_PREFS, fillRows, filterRows, isMineRow, type ActivityRow } from '../activity/activity-model';
import { filterItems, itemMemberIds, tabCounts, withTakeItems, type ListItem } from './list-model';
import { applyImport, backupFileText, parseImport } from './recover';
import { PAYER_PAGE, PAYER_PAGES, PAYER_READ_EVERY_MS, listKnown, refreshPayerReads, storeFinal, storedResume, sharedPayerRead, DECIDE_EVENT_PAGES, DECIDE_EVERY_MS, DECIDE_ORDERS, DECIDE_TAKES, TAKE_SETTLE_SECONDS, confirmTakes, decideTake, decideTakes, indexerTakes, payerFills, reconcileTakes, takeKas, takePrice, takeReasonText, takeRowStatus, takesOfMarket } from './take-history';
import type { EventView } from '../../data/indexer-types';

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

const ME = MAKER.pk;
const MAKER_B = '99'.repeat(32);
/** A fill event of `/v1/fills?payer=`, with its order's `scale`; `noPayer` leaves `payer` out (an older indexer). */
const fill = (id: number, txid: string, o: Partial<EventView>  = {}, noPayer = false): EventView => {
  const e = {
    id, covenant_id: 'cd'.repeat(32), block_seq: id, daa: 1000 + id, ts: 1_790_000_000_000 + id * 1000, txid, tx_pos: 0, kind: 'fill', token: TOKEN, side: 1,
    amount: '200000000', price: '25100000', payout: null, closes: false, detail: null, confirmations: 50, settled: true, payer: ME, scale: 100_000_000, ...o,
  } as EventView;
  if (noPayer) delete (e as { payer?: unknown }).payer;
  return e;
};
/** An indexer answering `fills` from pages; records the queries. */
const fillsIndexer = (pages: { items: EventView[]; next_cursor: string | null }[]) => {
  const asked: Record<string, unknown>[] = [];
  return {
    asked,
    fills: async (q: Record<string, unknown> = {}) => {
      asked.push(q);
      return pages[asked.length - 1] ?? { items: [], next_cursor: null };
    },
  };
};
const NOW = 1_790_010_000n;
const IX = 'http://indexer.test';

describe('the wallet\'s takes from the indexer and the store', () => {
  it('reads the payer\'s fills by its key, following the cursor of short pages, within PAYER_PAGES; a cut list says so', async () => {
    const pages = Array.from({ length: PAYER_PAGES + 3 }, (_, i) => ({ items: i % 2 ? [] : [fill(100 - i, (i + 1).toString(16).padStart(64, 'a'))], next_cursor: `${100 - i}:${100 - i}` }));
    const ix = fillsIndexer(pages);
    const got = await payerFills(ix as never, ME.toUpperCase());
    expect(ix.asked).toHaveLength(PAYER_PAGES);
    expect(ix.asked[0]).toMatchObject({ payer: ME, limit: PAYER_PAGE });
    expect(ix.asked[1]).toMatchObject({ before: '100:100' });
    expect(got?.fills).toHaveLength(Math.ceil(PAYER_PAGES / 2));
    expect(got?.more).toBe(true);
    const done = fillsIndexer([{ items: [fill(1, 'aa'.repeat(32))], next_cursor: null }]);
    expect(await payerFills(done as never, ME)).toMatchObject({ more: false });
    expect(done.asked).toHaveLength(1);
  });

  it('an older indexer that ignores `payer` (items without the field, or another payer) is not used: the store alone', async () => {
    expect(await payerFills(fillsIndexer([{ items: [fill(1, 'aa'.repeat(32), {}, true)], next_cursor: null }]) as never, ME)).toBeNull();
    expect(await payerFills(fillsIndexer([{ items: [fill(1, 'aa'.repeat(32)), fill(2, 'bb'.repeat(32), { payer: MAKER_B })], next_cursor: null }]) as never, ME)).toBeNull();
    expect(await payerFills(fillsIndexer([{ items: [fill(1, 'aa'.repeat(32), { payer: null })], next_cursor: null }]) as never, ME)).toBeNull();
    expect(await payerFills({ fills: async () => { throw new Error('down'); } } as never, ME)).toEqual({ fills: [], more: false, failed: true });
    const local = [entry(1, { status: 'accepted' })];
    expect(reconcileTakes(local, null)).toEqual(local);
  });

  it('indexer only: one take per transaction, KAS per fill on its own scale; not a take: its own order, both sides', () => {
    const tx = 'ab'.repeat(32);
    // two fills of one transaction on two scales: KAS is summed per fill, never on a mixed scale
    const fills = [fill(2, tx, { covenant_id: '01'.repeat(32) }), fill(1, tx, { covenant_id: '02'.repeat(32), amount: '100000', scale: 100_000 }), fill(3, 'cc'.repeat(32), { covenant_id: '03'.repeat(32), side: 2 })];
    const listed = indexerTakes(fills, new Set(['03'.repeat(32)]));
    expect(listed).toHaveLength(1);
    expect(listed[0]).toMatchObject({ txid: tx, token: TOKEN, side: 'buy', amount: '200100000', kas: String(2n * 25_100_000n + 25_100_000n), scale: '100000000', status: 'confirmed', atUnix: '1790000002' });
    expect(listed[0]!.orders.sort()).toEqual(['01'.repeat(32), '02'.repeat(32)]);
    expect(reconcileTakes([], listed)).toEqual(listed);
    // a bid filled by the wallet is its sell
    expect(indexerTakes([fill(4, 'dd'.repeat(32), { side: 2 })], new Set())[0]!.side).toBe('sell');
    // an executor's match (fills of both sides, the key paid) is not a take
    expect(indexerTakes([fill(5, 'ee'.repeat(32)), fill(6, 'ee'.repeat(32), { side: 2, covenant_id: '04'.repeat(32) })], new Set())).toEqual([]);
  });

  it('a fill without its order\'s scale: the amount stands, the price and the KAS are unknown', () => {
    const [x] = indexerTakes([fill(7, 'f7'.repeat(32), { scale: null }), fill(8, 'f7'.repeat(32), { covenant_id: '05'.repeat(32) })], new Set());
    expect(x).toMatchObject({ amount: '400000000', priceUnknown: true });
    expect(takePrice(x!)).toBeNull();
    expect(takeKas(x!)).toBeNull();
  });

  it('both: a stored attempt the indexer lists is Filled (in the store too); attempts it cannot know stay; the rest comes from the indexer', () => {
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    store.put(entry(1));
    store.put(entry(2, { status: 'dropped', reason: 'race' }));
    store.put(entry(3, { status: 'failed', reason: 'race' }));
    store.put(entry(4));
    const listed = indexerTakes([fill(10, entry(1).txid), fill(11, entry(2).txid), fill(12, 'ee'.repeat(32))], new Set());
    const all = reconcileTakes(store.list(), listed);
    const by = new Map(all.map((e) => [e.txid, e]));
    expect(all).toHaveLength(5);
    expect(takeRowStatus(by.get(entry(1).txid)!)).toBe('filled');
    expect(by.get(entry(1).txid)!.kas).toBe(entry(1).kas);
    expect(takeRowStatus(by.get(entry(2).txid)!)).toBe('filled');
    expect(takeRowStatus(by.get(entry(3).txid)!)).toBe('not-filled');
    expect(takeRowStatus(by.get(entry(4).txid)!)).toBe('pending');
    expect(by.get('ee'.repeat(32))).toMatchObject({ status: 'confirmed', fee: '0' });
    expect(confirmTakes(store, store.list(), new Set(listed.map((e) => e.txid)))).toBe(true);
    expect(new Map(store.list().map((e) => [e.txid, e.status]))).toEqual(new Map([[entry(1).txid, 'confirmed'], [entry(2).txid, 'confirmed'], [entry(3).txid, 'failed'], [entry(4).txid, 'accepted']]));
  });

  it('an accepted take not listed stays Pending, and "Pending, not confirmed" after 10 min: never Not filled by time alone', () => {
    const young = entry(1, { atUnix: String(NOW - 60n) });
    const old = entry(2, { atUnix: String(NOW - TAKE_SETTLE_SECONDS - 1n) });
    const legacyDropped = entry(3, { atUnix: String(NOW - 60n), status: 'dropped', reason: 'race' });
    for (const listed of [[], null]) {
      const by = new Map(reconcileTakes([young, old, legacyDropped], listed, { nowUnix: NOW }).map((e) => [e.txid, e]));
      expect(takeRowStatus(by.get(young.txid)!)).toBe('pending');
      expect(takeRowStatus(by.get(legacyDropped.txid)!)).toBe('pending');
      // with a payer list it is not decided yet; without one the indexer cannot tell
      expect([takeRowStatus(by.get(old.txid)!), by.get(old.txid)!.note]).toEqual(['pending', listed ? 'undecided' : 'unconfirmed']);
    }
    // listed later: Filled
    expect(takeRowStatus(reconcileTakes([old], indexerTakes([fill(1, old.txid)], new Set()), { nowUnix: NOW })[0]!)).toBe('filled');
  });

  it('decided from its orders\' events: its txid there is Filled; another spend after it, read 10 min on, is the lost race; else Pending', async () => {
    const ORDER = 'cd'.repeat(32);
    const at = 1_790_000_000;
    const take = entry(1, { daa: '5000', atUnix: String(at), orders: [ORDER, '0a'.repeat(32), '0b'.repeat(32), '0c'.repeat(32)], spent: { [ORDER]: `${'aa'.repeat(32)}:0` } });
    const ev = (txid: string, daa: number, kind = 'fill') => ({ ...fill(1, txid), kind, daa, covenant_id: ORDER });
    const events = (items: EventView[], asked: string[] = []) => ({
      asked,
      orderEvents: async (id: string, q: { after?: string | number } = {}) => {
        asked.push(`${id}:${q.after ?? ''}`);
        return id === ORDER ? { items: q.after ? [] : items, next_cursor: q.after ? null : 'x' } : { items: [], next_cursor: null };
      },
    });
    const later = (at + 601) * 1000;
    expect(await decideTake(events([ev('aa'.repeat(32), 4000, 'create'), ev(take.txid, 5002)]), take, later)).toBe('filled');
    // another transaction spent the outpoint the take spent
    const lostIx = events([ev('aa'.repeat(32), 4000, 'create'), ev('bb'.repeat(32), 5001)]);
    expect(await decideTake(lostIx, take, later)).toBe('lost');
    // only the first DECIDE_ORDERS orders are read, each to its last page within the bound
    expect(lostIx.asked.filter((x) => x.startsWith('0c'))).toEqual([]);
    expect(lostIx.asked.length).toBeLessThanOrEqual(DECIDE_ORDERS * DECIDE_EVENT_PAGES);
    // too early to tell, a spend before the take, nothing at all, a failed read: open
    expect(await decideTake(events([ev('bb'.repeat(32), 5001)]), take, (at + 60) * 1000)).toBe('open');
    expect(await decideTake(events([ev('bb'.repeat(32), 4999)]), take, later)).toBe('open');
    expect(await decideTake(events([]), take, later)).toBe('open');
    expect(await decideTake({ orderEvents: async () => { throw new Error('down'); } }, take, later)).toBe('open');
  });

  it('decideTakes writes what is proven, at most DECIDE_TAKES per load and each take once per minute', async () => {
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    const at = 1_790_000_000;
    const made = 'a1'.repeat(32);
    const takes = Array.from({ length: DECIDE_TAKES + 2 }, (_, i) => entry(i + 1, { daa: '5000', atUnix: String(at + 10 - i), orders: [(i + 1).toString(16).padStart(64, '0')], spent: { [(i + 1).toString(16).padStart(64, '0')]: `${made}:0` } }));
    for (const e of takes) store.put(e);
    const asked: string[] = [];
    const ix = {
      orderEvents: async (id: string) => {
        asked.push(id);
        const n = parseInt(id.slice(-2), 16);
        // take 1 filled, take 2 lost, the rest nothing
        const items = n === 1 ? [{ ...fill(1, takes[0]!.txid), covenant_id: id }] : n === 2 ? [{ ...fill(3, made), kind: 'create', covenant_id: id, daa: 4000 }, { ...fill(2, 'bb'.repeat(32)), covenant_id: id, daa: 6000 }] : [];
        return { items, next_cursor: null };
      },
    };
    const now = (at + 700) * 1000;
    expect(await decideTakes(ix, store, store.list(), new Set(), now)).toBe(true);
    expect(asked).toHaveLength(DECIDE_TAKES);
    const by = new Map(store.list().map((e) => [e.txid, e]));
    expect(by.get(takes[0]!.txid)!.status).toBe('confirmed');
    expect(by.get(takes[1]!.txid)).toMatchObject({ status: 'failed', reason: 'race' });
    expect(takeReasonText(by.get(takes[1]!.txid)!)).toBe('the order was taken first');
    // within the minute nothing decided is asked again; the two not reached yet are
    asked.length = 0;
    await decideTakes(ix, store, store.list(), new Set(), now + 1000);
    expect(asked).toHaveLength(2);
    asked.length = 0;
    await decideTakes(ix, store, store.list(), new Set(), now + 2000);
    expect(asked).toHaveLength(0);
    // a minute on, the open ones are asked again (at most DECIDE_TAKES)
    await decideTakes(ix, store, store.list(), new Set(), now + DECIDE_EVERY_MS + 2000);
    expect(asked.length).toBeGreaterThan(0);
    expect(asked.length).toBeLessThanOrEqual(DECIDE_TAKES);
    // a take the payer list shows is not asked
    asked.length = 0;
    const fresh = new TakeStore(new MapStorage(), NET, MAKER.pk);
    fresh.put(entry(40, { orders: ['dd'.repeat(32)] }));
    await decideTakes({ ...ix }, fresh, fresh.list(), new Set([entry(40).txid]), now);
    expect(asked).toEqual([]);
  });

  it('not filled: a lost race says the order was taken first, a refusal its own text', () => {
    expect(takeRowStatus(entry(1, { status: 'failed', reason: 'race' }))).toBe('not-filled');
    expect(takeReasonText(entry(1, { status: 'failed', reason: 'race' }))).toBe('the order was taken first');
    expect(takeReasonText(entry(1, { status: 'failed', reason: 'other', reasonText: 'The fee is too low.' }))).toBe('The fee is too low.');
    expect(takeReasonText(entry(1, { status: 'confirmed' }))).toBeNull();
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

  it('a fill the wallet paid for is its row, on any device: the payer comes with the row from the indexer\'s fills', () => {
    const prefs = { ...DEFAULT_PREFS, mine: true };
    const tx = 'f1'.repeat(32);
    const rows = fillRows([fill(1, tx, { payer: ME.toUpperCase() })], { order: () => undefined, tokenScale: () => 100_000_000n } as never);
    expect(rows[0]!.payers).toEqual([ME]);
    expect(isMineRow(rows[0]!, ME, ['99'.repeat(32)])).toBe(true);
    expect(filterRows(rows, { prefs, market: { kind: 'all' }, mine: ME, makersOf: () => ['99'.repeat(32)] }).map((r) => r.txid)).toEqual([tx]);
    // an executor's match of other makers' orders is not the wallet's
    const theirs = fillRows([fill(2, 'f2'.repeat(32), { payer: MAKER_B })], { order: () => undefined, tokenScale: () => 100_000_000n } as never);
    expect(filterRows(theirs, { prefs, market: { kind: 'all' }, mine: ME, makersOf: () => ['99'.repeat(32)] })).toEqual([]);
    // a row without a payer (an older indexer, a node fill) is the wallet's by its take store only
    const bare = fillRows([fill(3, 'f3'.repeat(32), {}, true)], { order: () => undefined, tokenScale: () => 100_000_000n } as never);
    expect(isMineRow(bare[0]!, ME, [])).toBe(false);
    expect(isMineRow(bare[0]!, ME, [], new Set(['f3'.repeat(32)]))).toBe(true);
  });
});

describe('the KOB backup carries the attempts', () => {
  const recs = recordsFromBuilt(kob, placeGolden(kob, 'create.ask').built, { maker: MAKER.pk, network: NET, placedAtUnix: 1_789_999_000n, placedAtDaa: 900n });

  it('round trip: exported under `takes` with their key, imported for that wallet only (unverified until listed), kept ones stay', async () => {
    const takes = [entry(2, { status: 'confirmed', payer: ME }), entry(1, { status: 'failed', reason: 'race', payer: ME }), entry(5, { payer: MAKER_B }), entry(6)];
    const text = backupFileText(recs, NET, Date.UTC(2026, 11, 1), takes);
    const json = JSON.parse(text);
    expect(json).toMatchObject({ format: 'kob-backup', version: 1 });
    expect(json.takes).toHaveLength(4);
    expect(json.takes[0].payer).toBe(ME);
    const p = parseImport(text, kob, { network: NET, maker: MAKER.pk });
    expect(p.ok).toBe(true);
    if (!p.ok) return;
    expect(p.result.takes).toHaveLength(4);
    expect(p.result.takesRejected).toBe(0);
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    store.put(entry(2, { status: 'accepted' }));
    const res = await applyImport(new MemoryRecordStore(), p.result, store);
    // another key's attempt and one naming no key are skipped
    expect(res).toMatchObject({ added: recs.length, takes: 1, takesSkipped: 2 });
    expect(store.list().map((e) => [e.txid.slice(-1), e.status, !!e.imported])).toEqual([['2', 'accepted', false], ['1', 'failed', true]]);
    const accepted = entry(7, { payer: ME, atUnix: String(NOW - 60n) });
    expect(store.merge([accepted])).toEqual({ added: 1, skipped: 0 });
    const shown = reconcileTakes(store.list().filter((e) => e.txid === accepted.txid), [], { nowUnix: NOW })[0]!;
    expect(shown.note).toBe('unverified');
    expect(reconcileTakes(store.list().filter((e) => e.txid === accepted.txid), indexerTakes([fill(9, accepted.txid)], new Set()))[0]).toMatchObject({ status: 'confirmed' });
    expect(reconcileTakes(store.list().filter((e) => e.txid === accepted.txid), indexerTakes([fill(9, accepted.txid)], new Set()))[0]!.imported).toBeUndefined();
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

describe('the take store keeps a short reason', () => {
  it('a reason text is cut to TAKE_REASON_MAX characters', () => {
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    store.put(entry(1, { status: 'failed', reason: 'other', reasonText: 'x'.repeat(5000) }));
    expect(store.list()[0]!.reasonText).toHaveLength(TAKE_REASON_MAX);
  });
});

describe('an imported attempt', () => {
  it('is unverified whatever status the backup gave it, until the indexer lists it', () => {
    const imported = entry(1, { status: 'confirmed', imported: true, payer: MAKER.pk });
    expect(reconcileTakes([imported], null)[0]!.note).toBe('unverified');
    expect(reconcileTakes([imported], [])[0]!.note).toBe('unverified');
    const listed = reconcileTakes([imported], indexerTakes([fill(1, imported.txid)], new Set()))[0]!;
    expect([listed.status, listed.note, listed.imported]).toEqual(['confirmed', undefined, undefined]);
  });
});

describe('the payer list is read from a cache', () => {
  it('incremental: it stops at the first page that holds a confirmed take the store has', async () => {
    const pages = [0, 1, 2, 3].map((i) => ({ items: [fill(100 - i, (i + 1).toString(16).padStart(64, 'a'))], next_cursor: `${100 - i}:${100 - i}` }));
    const ix = fillsIndexer(pages);
    const r = await payerFills(ix as never, ME, undefined, new Set([(2).toString(16).padStart(64, 'a')]));
    expect(ix.asked).toHaveLength(2);
    expect(r).toMatchObject({ more: false });
    // nothing stored: the whole list, up to PAYER_PAGES pages
    const full = fillsIndexer(pages);
    await payerFills(full as never, ME);
    expect(full.asked).toHaveLength(PAYER_PAGES);
  });

  it('one read per wallet per minute, shared by every view; a Refresh, an own transaction or a failure read again', async () => {
    const ix = fillsIndexer(Array.from({ length: 10 }, () => ({ items: [fill(1, 'aa'.repeat(32))], next_cursor: null })));
    const t0 = 5_000_000;
    const [a, b] = await Promise.all([sharedPayerRead(ix as never, ME, new Set(), t0), sharedPayerRead(ix as never, ME.toUpperCase(), new Set(), t0 + 10)]);
    expect(a).toBe(b);
    expect(ix.asked).toHaveLength(1);
    await sharedPayerRead(ix as never, ME, new Set(), t0 + PAYER_READ_EVERY_MS - 1);
    expect(ix.asked).toHaveLength(1);
    await sharedPayerRead(ix as never, ME, new Set(), t0 + PAYER_READ_EVERY_MS);
    expect(ix.asked).toHaveLength(2);
    refreshPayerReads();
    await sharedPayerRead(ix as never, ME, new Set(), t0 + PAYER_READ_EVERY_MS + 1);
    expect(ix.asked).toHaveLength(3);
    // another wallet has its own read
    await sharedPayerRead(ix as never, MAKER_B, new Set(), t0 + PAYER_READ_EVERY_MS + 2);
    expect(ix.asked).toHaveLength(4);
    // a failed read is not shared
    const down = { calls: 0, fills: async () => { down.calls++; throw new Error('down'); } };
    await sharedPayerRead(down as never, ME, new Set(), t0);
    await new Promise((r) => setTimeout(r, 0));
    await sharedPayerRead(down as never, ME, new Set(), t0 + 1);
    expect(down.calls).toBe(2);
  });

  it('the takes only the indexer knows are kept in the store (as its cache) and shown from it with the indexer unreachable', () => {
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    store.put(entry(1));
    const listed = indexerTakes([fill(1, 'ee'.repeat(32)), fill(2, entry(1).txid)], new Set());
    expect(store.remember(listed, IX)).toBe(1);
    expect(store.remember(listed, IX)).toBe(0);
    const kept = store.list().find((e) => e.txid === 'ee'.repeat(32))!;
    expect(kept).toMatchObject({ status: 'confirmed', fromIndexer: true, source: IX, payer: MAKER.pk.toLowerCase() });
    // unreachable: no list, the store renders it for that indexer
    const shown = reconcileTakes(store.list(), null, { nowUnix: NOW, noPayerList: false, origin: IX });
    expect(shown.map((e) => [e.txid, takeRowStatus(e)])).toContainEqual(['ee'.repeat(32), 'filled']);
  });
});

describe('what an indexer says counts for that indexer', () => {
  const OTHER = 'http://other.test';
  it('only the indexer in use confirms: another one\'s cache is not shown, an attempt it confirmed is unverified', () => {
    const mine = entry(1, { status: 'confirmed', confirmedBy: IX, viaList: true });
    const theirs = entry(2, { status: 'confirmed', confirmedBy: OTHER, viaList: true });
    const cacheHere = { ...entry(3, { status: 'confirmed' }), fromIndexer: true, source: IX };
    const cacheThere = { ...entry(4, { status: 'confirmed' }), fromIndexer: true, source: OTHER };
    const legacy = entry(5, { status: 'confirmed' }); // stored by an earlier build, confirmed by nobody named
    const by = new Map(reconcileTakes([mine, theirs, cacheHere, cacheThere, legacy], [], { nowUnix: NOW, origin: IX }).map((e) => [e.txid, e]));
    expect(takeRowStatus(by.get(mine.txid)!)).toBe('filled');
    expect([takeRowStatus(by.get(theirs.txid)!), by.get(theirs.txid)!.note]).toEqual(['pending', 'unverified']);
    expect(takeRowStatus(by.get(cacheHere.txid)!)).toBe('filled');
    expect(by.has(cacheThere.txid)).toBe(false);
    expect(by.get(legacy.txid)!.note).toBe('unverified');
    // the other indexer lists it: confirmed, by it
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    store.put(theirs);
    expect(confirmTakes(store, store.list(), new Set([theirs.txid]), IX)).toBe(true);
    expect(store.list()[0]).toMatchObject({ status: 'confirmed', confirmedBy: IX, viaList: true });
  });

  it('the cache is not in a backup', () => {
    const recs = recordsFromBuilt(kob, placeGolden(kob, 'create.ask').built, { maker: MAKER.pk, network: NET, placedAtUnix: 1n, placedAtDaa: 1n });
    const json = JSON.parse(backupFileText(recs, NET, 0, [entry(1, { payer: ME }), { ...entry(2, { status: 'confirmed' }), fromIndexer: true, source: IX }]));
    expect(json.takes.map((e: TakeEntry) => e.txid)).toEqual([entry(1).txid]);
  });

  it('a Refresh of a lean indexer (it no longer lists old fills) changes nothing stored', () => {
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    const cache = { ...entry(1, { status: 'confirmed', daa: '9000' }), fromIndexer: true, source: IX, confirmedBy: IX, viaList: true };
    const mine = entry(2, { status: 'confirmed', daa: '9000', confirmedBy: IX, viaList: true });
    for (const e of [cache, mine]) store.put(e);
    const before = JSON.stringify(store.list());
    expect(storeFinal(store, [], IX)).toBe(false);
    expect(JSON.stringify(store.list())).toBe(before);
    const shown = reconcileTakes(store.list(), [], { nowUnix: NOW, origin: IX });
    expect(shown.map((e) => takeRowStatus(e))).toEqual(['filled', 'filled']);
  });

  it('a take not past the reorg bound is Filled from the read but not stored; a reorg makes it leave the next read', () => {
    const store = new TakeStore(new MapStorage(), NET, MAKER.pk);
    const own = entry(1, { atUnix: String(NOW - 60n) });
    store.put(own);
    const listed = indexerTakes([fill(1, own.txid, { settled: false }), fill(2, 'ee'.repeat(32), { settled: false })], new Set());
    expect(listed.every((e) => e.unsettled)).toBe(true);
    expect(storeFinal(store, listed, IX)).toBe(false);
    expect(store.list()).toEqual([own]);
    const now = reconcileTakes(store.list(), listed, { nowUnix: NOW, origin: IX });
    expect(now).toHaveLength(2);
    expect(now.every((e) => takeRowStatus(e) === 'filled')).toBe(true);
    // reorged away: the next read lists neither
    const after = reconcileTakes(store.list(), [], { nowUnix: NOW, origin: IX });
    expect(after.map((e) => [e.txid, takeRowStatus(e)])).toEqual([[own.txid, 'pending']]);
    // settled: stored
    expect(storeFinal(store, indexerTakes([fill(1, own.txid), fill(2, 'ee'.repeat(32))], new Set()), IX)).toBe(true);
    expect(new Map(store.list().map((e) => [e.txid, e.status]))).toEqual(new Map([[own.txid, 'confirmed'], ['ee'.repeat(32), 'confirmed']]));
  });

  it('a lost race decided through an indexer\'s events shows Not filled with that indexer only', () => {
    const lost = entry(1, { status: 'failed', reason: 'race', confirmedBy: IX });
    expect(takeRowStatus(reconcileTakes([lost], [], { nowUnix: NOW, origin: IX })[0]!)).toBe('not-filled');
    const elsewhere = reconcileTakes([lost], [], { nowUnix: NOW, origin: 'http://other.test' })[0]!;
    expect([takeRowStatus(elsewhere), elsewhere.note]).toEqual(['pending', 'unverified']);
    // refused by the node at submit: the node's word, whatever the indexer
    expect(takeRowStatus(reconcileTakes([entry(2, { status: 'failed', reason: 'race' })], [], { nowUnix: NOW, origin: 'http://other.test' })[0]!)).toBe('not-filled');
  });
});

describe('the incremental read stops only at what this indexer\'s list delivered', () => {
  it('listKnown: its cache and the attempts it confirmed through its list; not imported ones, not ones confirmed through events', () => {
    const takes = [
      { ...entry(1, { status: 'confirmed' }), fromIndexer: true, source: IX },
      entry(2, { status: 'confirmed', confirmedBy: IX, viaList: true }),
      entry(3, { status: 'confirmed', confirmedBy: IX, viaList: false }),
      entry(4, { status: 'confirmed', imported: true }),
      { ...entry(5, { status: 'confirmed' }), fromIndexer: true, source: 'http://other.test' },
    ];
    expect([...listKnown(takes, IX)].sort()).toEqual([entry(1).txid, entry(2).txid].sort());
    expect(listKnown(takes, null).size).toBe(0);
  });

  it('a cut history goes on from where it stopped, one page per read, until complete or at a stored take', async () => {
    const page = (i: number, cursor: string | null) => ({ items: [fill(100 - i, (i + 1).toString(16).padStart(64, 'b'))], next_cursor: cursor });
    const known = new Set([(1).toString(16).padStart(64, 'b')]);
    // the newest page holds a stored take; a cut earlier stopped at 'r1'
    const ix = fillsIndexer([page(0, 'n1'), page(7, 'r2'), page(8, null)]);
    const a = await payerFills(ix as never, ME, undefined, known, { resume: 'r1' });
    expect(ix.asked.map((q) => q.before ?? '-')).toEqual(['-', 'r1']);
    expect(a).toMatchObject({ more: true, cursor: 'r2' });
    const b = await payerFills(ix as never, ME, undefined, known, { resume: 'r2' });
    expect(ix.asked.map((q) => q.before ?? '-')).toEqual(['-', 'r1', '-', 'r2']);
    expect(b).toMatchObject({ more: false, cursor: null });
    // nothing of this indexer stored: a full read, to the bound
    const full = fillsIndexer(Array.from({ length: 9 }, (_, i) => page(i, `c${i}`)));
    const f = await payerFills(full as never, ME);
    expect(full.asked).toHaveLength(PAYER_PAGES);
    expect(f).toMatchObject({ full: true, more: true, cursor: `c${PAYER_PAGES - 1}` });
  });

  it('the shared read keeps the cursor of a cut read and goes on from it at the next read; a Refresh reads in full', async () => {
    const page = (i: number, cursor: string | null) => ({ items: [fill(200 - i, (i + 1).toString(16).padStart(64, 'c'))], next_cursor: cursor });
    const ix = fillsIndexer([...Array.from({ length: PAYER_PAGES }, (_, i) => page(i, `c${i}`)), page(0, null), page(9, null), ...Array.from({ length: PAYER_PAGES }, (_, i) => page(i, `c${i}`))]);
    const t0 = 9_000_000;
    const known = new Set(['ff'.repeat(32)]);
    const first = await sharedPayerRead(ix as never, ME, known, t0);
    expect(first).toMatchObject({ more: true, cursor: `c${PAYER_PAGES - 1}` });
    await new Promise((r) => setTimeout(r, 0));
    await sharedPayerRead(ix as never, ME, known, t0 + PAYER_READ_EVERY_MS);
    expect(ix.asked.slice(PAYER_PAGES).map((q) => q.before ?? '-')).toEqual(['-', `c${PAYER_PAGES - 1}`]);
    refreshPayerReads();
    const full = await sharedPayerRead(ix as never, ME, known, t0 + PAYER_READ_EVERY_MS + 1);
    expect(full).toMatchObject({ full: true });
  });
});

describe('a lost race needs evidence', () => {
  const ORDER = 'cd'.repeat(32);
  const at = 1_790_000_000;
  const later = (at + 601) * 1000;
  const made = 'a1'.repeat(32);
  const ev = (txid: string, daa: number, kind = 'fill') => ({ ...fill(1, txid), kind, daa, covenant_id: ORDER });
  const events = (items: EventView[]) => ({ orderEvents: async () => ({ items, next_cursor: null }) });
  const take = entry(1, { daa: '5000', atUnix: String(at), orders: [ORDER], spent: { [ORDER]: `${made}:0` } });

  it('the spend of the very outpoint the take spent, by another transaction, is the lost race; the take\'s own is Filled', async () => {
    expect(await decideTake(events([ev(made, 4000, 'create'), ev('bb'.repeat(32), 5001)]), take, later)).toBe('lost');
    expect(await decideTake(events([ev(made, 4000, 'create'), ev(take.txid, 5001)]), take, later)).toBe('filled');
    // its outpoint was not spent yet (a later fill of another outpoint does not count)
    expect(await decideTake(events([ev('99'.repeat(32), 4000, 'create'), ev('bb'.repeat(32), 5001)]), take, later)).toBe('open');
    expect(await decideTake(events([ev(made, 4000, 'create')]), take, later)).toBe('open');
  });

  it('never without a known DAA, while the indexer is not caught up, or too soon', async () => {
    const spentBy = events([ev(made, 4000, 'create'), ev('bb'.repeat(32), 5001)]);
    expect(await decideTake(spentBy, { ...take, daa: '0' }, later)).toBe('open');
    expect(await decideTake(spentBy, { ...take, daa: null }, later)).toBe('open');
    expect(await decideTake(spentBy, take, later, undefined, false)).toBe('open');
    expect(await decideTake(spentBy, take, (at + 60) * 1000)).toBe('open');
    // a take stored without its outpoints (an earlier build) is never decided lost
    const { spent: _spent, ...noSpent } = take;
    expect(await decideTake(spentBy, noSpent, later)).toBe('open');
    // its own event not past the reorg bound yet: nothing to store
    expect(await decideTake(events([ev(made, 4000, 'create'), { ...ev(take.txid, 5001), settled: false }]), take, later)).toBe('open');
  });
});

describe('a cut history goes on after a reload', () => {
  it('its cursor is kept per indexer and wallet in browser storage, and a new page goes on from it', async () => {
    const storage = new MapStorage();
    (globalThis as { localStorage?: unknown }).localStorage = storage;
    try {
      const page = (i: number, cursor: string | null) => ({ items: [fill(300 - i, (i + 1).toString(16).padStart(64, 'd'))], next_cursor: cursor });
      const pages = [...Array.from({ length: PAYER_PAGES }, (_, i) => page(i, `d${i}`))];
      const first = Object.assign(fillsIndexer(pages), { origin: IX });
      const known = new Set(['ff'.repeat(32)]);
      await sharedPayerRead(first as never, ME, known, 1);
      await new Promise((r) => setTimeout(r, 0));
      expect(storedResume(first, ME, storage as never)).toBe(`d${PAYER_PAGES - 1}`);
      // a reload: another client object of the same indexer, nothing in memory
      const second = Object.assign(fillsIndexer([page(0, 'x'), page(5, null)]), { origin: IX });
      const known2 = new Set([(1).toString(16).padStart(64, 'd')]);
      const r = await sharedPayerRead(second as never, ME, known2, 2);
      expect(second.asked.map((q) => q.before ?? '-')).toEqual(['-', `d${PAYER_PAGES - 1}`]);
      expect(r).toMatchObject({ more: false });
      await new Promise((r2) => setTimeout(r2, 0));
      expect(storedResume(second, ME, storage as never)).toBeNull();
    } finally {
      delete (globalThis as { localStorage?: unknown }).localStorage;
    }
  });
});
