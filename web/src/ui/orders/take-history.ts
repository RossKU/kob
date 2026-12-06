// The wallet's direct fills from the book as rows of Order history and Trade history.
//
// Two sources, reconciled by txid (`reconcileTakes`):
// - The indexer's list of the fills the wallet paid for (`GET /v1/fills?payer=<its key>`,
//   `payerFills`). A transaction there whose fills are of one side and of orders that are not the
//   wallet's own is one of its direct takes (`indexerTakes`). A fill of the wallet's own order is
//   left to that order's rows, so it is never counted twice. A transaction whose fills cover both
//   sides is a match the key made as an executor, not a take. Each fill's KAS is its amount at its
//   price on its own order's scale (the item's `scale`); a fill without one leaves the price
//   unknown.
// - The local take store (kob/takes.ts) for what the indexer cannot know: an attempt still pending,
//   or refused by the node.
//
// What an indexer says counts only for that indexer (`indexerOrigin`), and only what is final is
// stored. A take is written to the store as confirmed by an indexer (`confirmedBy`), or kept as that
// indexer's cache (`fromIndexer`, `source`), only when every fill of its transaction in the answer
// is `settled` (past the reorg bound). Until then it is shown Filled from the read in memory, and a
// reorg makes it leave the next read. A stored confirmed take is never dropped or reopened because a
// later read does not list it (a lean indexer prunes, a rebuilt one starts again). The rows count as
// Filled only what the indexer in use confirmed or lists: another indexer's cache is not shown, and
// the wallet's own attempts another indexer confirmed, or decided lost, read as unverified until
// this one does. The cache is never in a backup.
//
// An accepted take the payer list does not show is decided from the orders it filled, on evidence
// only (`decideTake`). A settled event of one of them carrying its txid makes it Filled. It is "Not filled:
// the order was taken first" only when its DAA is known, the indexer is caught up (`caughtUp`: the
// strict health bound, no gap, no alarm), the read is more than TAKE_SETTLE_SECONDS after the take,
// and an order it filled was spent by another transaction: the spend of the very outpoint the take
// spent (`spent`: the next event of the order after the one that created that outpoint). A take
// stored without its outpoints (an earlier build) is never decided lost. Otherwise it stays Pending, and after TAKE_SETTLE_SECONDS "Pending, not confirmed".
//
// Budget (indexer reads only, no node request). The payer's list is read at most once per
// PAYER_READ_EVERY_MS per indexer and wallet, shared by every view of the page (`sharedPayerRead`),
// and again right after the wallet's own accepted transaction:
// - a normal read is the newest page of PAYER_PAGE fills, following `next_cursor` only until a page
//   holds a take this indexer's list delivered before (its cache, or an attempt it confirmed through
//   its list), at most PAYER_PAGES pages; plus, while an earlier read was cut at that bound, one page
//   from where it stopped, until the history is complete or reaches a stored take of this indexer;
// - a full read (an explicit Refresh, or nothing of this indexer stored) follows the cursor to its
//   end, at most PAYER_PAGES pages. It only picks up history: it removes nothing.
// Where a cut history goes on, and that it is cut, are kept per indexer and wallet in browser
// storage (`kob.takes.read.v1:<indexer>:<wallet>`), so a reload goes on catching up.
// A history still incomplete, or cut by the store's caps, says "Older fills are not shown". Then,
// for at most DECIDE_TAKES undecided takes per load, each at most once per DECIDE_EVERY_MS, the
// events of at most DECIDE_ORDERS of its orders (`GET /v1/orders/{id}/events`, at most
// DECIDE_EVENT_PAGES pages of 100): at most 45 reads, one per order in the usual case. A decided
// take is stored and never read again. An indexer that does not filter by payer (an older one
// ignores the parameter and serves every fill) is detected by an item without a `payer` field or
// with another payer: its answer is not used, so other wallets' fills are never shown as the
// wallet's.
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { onOwnTxAccepted } from '../../app/commit';
import type { IndexerApi } from '../../data/indexer';
import type { EventView } from '../../data/indexer-types';
import { t } from '../../i18n';
import { takeFilled, type TakeEntry, type TakeStore } from '../../kob/takes';
import type { Hex } from '../../kob/types';
import { quoteOf } from '../../kob/units';

/** Fills a page of the payer's list. */
export const PAYER_PAGE = 200;
/** Most pages of the payer's list one read follows. */
export const PAYER_PAGES = 5;
/** How long one read of the payer's list serves every view of the page. */
export const PAYER_READ_EVERY_MS = 60_000;
/**
 * How long after a take its orders' events are read before another transaction's spend of them
 * counts as the lost race, and after which an undecided take reads "Pending, not confirmed".
 */
export const TAKE_SETTLE_SECONDS = 600n;
/** Undecided takes whose orders' events one load reads. */
export const DECIDE_TAKES = 5;
/** Orders of one take whose events are read. */
export const DECIDE_ORDERS = 3;
/** Pages of 100 events read per order. */
export const DECIDE_EVENT_PAGES = 3;
/** How often one take is checked again while undecided. */
export const DECIDE_EVERY_MS = 60_000;

/** A take as a row shows it: a stored or listed take, with what is not proven about it. */
export interface TakeView extends TakeEntry {
  /**
   * 'unconfirmed': accepted long ago, and the indexer has no list of a wallet's direct fills.
   * 'undecided': accepted long ago, and neither its transaction nor another one is recorded on the
   * orders it filled yet.
   * 'unverified': imported from a backup, or confirmed by another indexer, and not confirmed by the
   * one in use.
   */
  note?: 'unconfirmed' | 'undecided' | 'unverified';
  /** Listed by the indexer, not past the reorg bound yet: Filled from the read, not stored. */
  unsettled?: boolean;
}

/** A read of the payer's list. */
export interface PayerFills {
  /** The fills read, newest first (a continuation page's after the newest ones). */
  fills: EventView[];
  /** The history is not complete: an older part was not read. */
  more: boolean;
  /** The read failed (the indexer unreachable): no list this time, which says nothing about support. */
  failed?: boolean;
  /** A full read: from the newest fill on, to the end or to the bound. */
  full?: boolean;
  /** Where the history goes on (the next page's cursor), null when complete. */
  cursor?: string | null;
}

/** Pages of the payer's list from `before`, at most `pages`, stopping at a page that holds `stop`. */
async function readPages(
  indexer: Pick<IndexerApi, 'fills'>, me: Hex, before: string | undefined, pages: number, stop: ReadonlySet<string>, signal?: AbortSignal,
): Promise<{ fills: EventView[]; cursor: string | null; reached: boolean } | null> {
  const fills: EventView[] = [];
  let cursor: string | undefined = before;
  for (let page = 0; page < pages; page++) {
    const r = await indexer.fills({ payer: me, limit: PAYER_PAGE, ...(cursor !== undefined ? { before: cursor } : {}) }, signal ? { signal } : {});
    let reached = false;
    for (const e of r.items ?? []) {
      if (!Object.prototype.hasOwnProperty.call(e, 'payer') || typeof e.payer !== 'string' || e.payer.toLowerCase() !== me) return null;
      fills.push(e);
      if (stop.has(e.txid.toLowerCase())) reached = true;
    }
    if (!r.next_cursor) return { fills, cursor: null, reached };
    if (reached) return { fills, cursor: r.next_cursor, reached: true };
    cursor = r.next_cursor;
  }
  return { fills, cursor: cursor ?? null, reached: false };
}

/**
 * A read of the fills `payer` funded (see the head of this file). `known`: the takes this indexer's
 * list delivered before; with none the read is full. `resume`: where an earlier read that was cut
 * stopped. Null when the indexer's answer is not filtered by payer (an item without a `payer` field,
 * or with another payer): the caller has nothing from the indexer then.
 */
export async function payerFills(
  indexer: Pick<IndexerApi, 'fills'>, payer: Hex, signal?: AbortSignal, known: ReadonlySet<string> = new Set(), o: { full?: boolean; resume?: string | null } = {},
): Promise<PayerFills | null> {
  const me = payer.toLowerCase();
  try {
    if (o.full || known.size === 0) {
      const r = await readPages(indexer, me, undefined, PAYER_PAGES, new Set(), signal);
      if (!r) return null;
      return { fills: r.fills, more: r.cursor !== null, full: true, cursor: r.cursor };
    }
    const top = await readPages(indexer, me, undefined, PAYER_PAGES, known, signal);
    if (!top) return null;
    // the newest part did not reach a stored take within the bound: the history goes on from here
    if (!top.reached && top.cursor !== null) return { fills: top.fills, more: true, cursor: top.cursor };
    if (!o.resume) return { fills: top.fills, more: false, cursor: null };
    // an earlier read was cut: one more page from where it stopped
    const more = await readPages(indexer, me, o.resume, 1, known, signal);
    if (!more) return null;
    const cursor = more.reached ? null : more.cursor;
    return { fills: [...top.fills, ...more.fills], more: cursor !== null, cursor };
  } catch {
    return { fills: [], more: false, failed: true };
  }
}

/** The reads of the payer's list of this page, by indexer and wallet key. */
const payerReads = new WeakMap<object, Map<string, { at: number; epoch: number; read: Promise<PayerFills | null>; resume: string | null }>>();
/** Bumped by an explicit Refresh and by the wallet's own accepted transaction: every read is old then. */
let readEpoch = 0;
/** The next read is a full one (an explicit Refresh). */
let fullNext = false;
onOwnTxAccepted(() => {
  readEpoch++;
});

/**
 * The payer's list, read at most once per PAYER_READ_EVERY_MS per indexer and wallet: a view that
 * asks within that window shares the read in flight or its answer. `known`: the takes this indexer's
 * list delivered before (`listKnown`), which make the read incremental. A cut history goes on from
 * where the last read stopped. A failed read is not shared.
 */
export function sharedPayerRead(indexer: Pick<IndexerApi, 'fills'> & object, payer: Hex, known: ReadonlySet<string>, nowMs = Date.now()): Promise<PayerFills | null> {
  let m = payerReads.get(indexer);
  if (!m) payerReads.set(indexer, (m = new Map()));
  const key = payer.toLowerCase();
  const had = m.get(key);
  if (had && !fullNext && had.epoch === readEpoch && nowMs - had.at >= 0 && nowMs - had.at < PAYER_READ_EVERY_MS) return had.read;
  const full = fullNext;
  fullNext = false;
  const resume = had ? had.resume : storedResume(indexer, key);
  const read = payerFills(indexer, key, undefined, known, { full, resume: full ? null : resume });
  const entry = { at: nowMs, epoch: readEpoch, read, resume };
  m.set(key, entry);
  void read.then((r) => {
    if (m!.get(key) !== entry) return;
    if (!r || r.failed) {
      if (r?.failed) m!.delete(key);
      return;
    }
    entry.resume = r.cursor ?? null;
    storeResume(indexer, key, entry.resume);
  });
  return read;
}

/** Browser storage of where a cut history goes on, per indexer and wallet. */
const readStorage = (): Storage | null => {
  try {
    return typeof localStorage === 'undefined' ? null : localStorage;
  } catch {
    return null;
  }
};
const readKey = (indexer: object, payer: Hex): string | null => {
  const origin = (indexer as { origin?: unknown }).origin;
  return typeof origin === 'string' && origin ? `kob.takes.read.v1:${origin.toLowerCase()}:${payer.toLowerCase()}` : null;
};
/** Where the cut history of this indexer and wallet goes on, as stored; null when complete or unknown. */
export function storedResume(indexer: object, payer: Hex, storage: Storage | null = readStorage()): string | null {
  const k = readKey(indexer, payer);
  try {
    const v = k && storage ? storage.getItem(k) : null;
    return v && v.length <= 200 ? v : null;
  } catch {
    return null;
  }
}
function storeResume(indexer: object, payer: Hex, cursor: string | null, storage: Storage | null = readStorage()): void {
  const k = readKey(indexer, payer);
  try {
    if (!k || !storage) return;
    if (cursor) storage.setItem(k, cursor);
    else storage.removeItem(k);
  } catch {
    /* kept in memory only */
  }
}
/** The history of this indexer and wallet is cut (a stored cursor goes on). */
const readCut = (indexer: object, payer: Hex): boolean => storedResume(indexer, payer) !== null;

/** Makes the next read of the payer's list a full one, from the indexer (an explicit Refresh). */
export function refreshPayerReads(): void {
  readEpoch++;
  fullNext = true;
}

/** The takes the indexer `origin`'s payer list delivered before: where an incremental read stops. */
export function listKnown(takes: readonly TakeEntry[], origin: string | null): Set<string> {
  if (!origin) return new Set();
  return new Set(takes.filter((e) => e.status === 'confirmed' && ((e.fromIndexer && e.source === origin) || (e.confirmedBy === origin && e.viaList))).map((e) => e.txid));
}

/** A fill's order scale (the item's `scale`), or null when the indexer names none. */
function scaleOfFill(e: EventView): bigint | null {
  const s = (e as { scale?: unknown }).scale;
  const v = typeof s === 'string' && /^\d+$/.test(s) ? BigInt(s) : typeof s === 'number' && Number.isSafeInteger(s) ? BigInt(s) : null;
  return v !== null && v > 0n ? v : null;
}

/**
 * The wallet's direct takes among the fills it paid for: one per transaction whose fills are of
 * one token and one side, of orders that are not its own (`ownOrders`, lower-case covenant ids),
 * Filled. The side is the wallet's: an ask filled is a buy. Its KAS is the sum of each fill's
 * amount at its price on its own scale. Its price is that KAS per the scale of its first fill. A
 * fill without a scale or a price leaves both unknown (`priceUnknown`). The network fee is not in
 * the list.
 */
export function indexerTakes(fills: readonly EventView[], ownOrders: ReadonlySet<string>): TakeView[] {
  const byTx = new Map<string, EventView[]>();
  for (const e of fills) {
    if (e.kind !== 'fill' || !e.token || e.amount === null || !/^\d+$/.test(e.amount)) continue;
    const k = e.txid.toLowerCase();
    byTx.set(k, [...(byTx.get(k) ?? []), e]);
  }
  const out: TakeView[] = [];
  for (const [txid, evs] of byTx) {
    // a fill of its own order, or a match of both sides: not a take
    if (evs.some((e) => ownOrders.has(e.covenant_id.toLowerCase()))) continue;
    const token = evs[0]!.token!.toLowerCase();
    if (evs.some((e) => e.token!.toLowerCase() !== token || e.side !== evs[0]!.side)) continue;
    const side = evs[0]!.side === 2 ? 'sell' : 'buy';
    const amount = evs.reduce((a, e) => a + BigInt(e.amount!), 0n);
    let kas: bigint | null = 0n;
    for (const e of evs) {
      const sc = scaleOfFill(e);
      if (kas === null || sc === null || e.price === null || !/^\d+$/.test(e.price)) kas = null;
      else kas += quoteOf(BigInt(e.amount!), BigInt(e.price), sc, 'down');
    }
    const scale = kas === null ? null : scaleOfFill(evs[0]!);
    const ts = Math.max(...evs.map((e) => (typeof e.ts === 'number' ? e.ts : 0)));
    out.push({
      version: 1, txid, token, side, amount: amount.toString(), kas: (kas ?? 0n).toString(), fee: '0', scale: (scale ?? 0n).toString(),
      orders: evs.map((e) => e.covenant_id.toLowerCase()), daa: String(Math.max(...evs.map((e) => e.daa))), atUnix: ts > 0 ? String(Math.floor(ts / 1000)) : null, status: 'confirmed',
      ...(kas === null ? { priceUnknown: true } : {}),
      ...(evs.every((e) => e.settled === true) ? {} : { unsettled: true }),
    });
  }
  return out;
}

const atOf = (e: TakeEntry): bigint => (e.atUnix !== null ? BigInt(e.atUnix) : 0n);

/** When the list is shown and against which indexer (see the head of this file). */
export interface ReconcileContext {
  nowUnix: bigint;
  /** The indexer has no list of a wallet's direct fills (default: `listed` is null). */
  noPayerList?: boolean;
  /** The indexer in use (`indexerOrigin`); null for none. */
  origin?: string | null;
}

/**
 * The wallet's takes as the rows show them, newest first. A take the indexer in use lists or has
 * confirmed is Filled; its cache of another indexer is not shown; the wallet's own attempt another
 * indexer confirmed, or a backup's, is unverified; an accepted take reads as the head of this file
 * says.
 */
export function reconcileTakes(local: readonly TakeEntry[], listed: readonly TakeEntry[] | null, ctx: ReconcileContext = { nowUnix: 0n }): TakeView[] {
  const origin = ctx.origin ?? null;
  const ids = new Set((listed ?? []).map((e) => e.txid));
  const unsettledIds = new Set((listed ?? []).filter((e) => (e as TakeView).unsettled).map((e) => e.txid));
  const have = new Set(local.map((e) => e.txid));
  const view = (e0: TakeEntry): TakeView | null => {
    // `dropped` of an earlier build proves nothing: it is an accepted take
    const e: TakeEntry = e0.status === 'dropped' ? { ...e0, status: 'accepted', reason: null } : e0;
    if (ids.has(e.txid)) {
      const { imported: _imported, ...rest } = e;
      return { ...rest, status: 'confirmed', ...(unsettledIds.has(e.txid) ? { unsettled: true } : {}) };
    }
    if (e.fromIndexer) return e.source !== null && e.source !== undefined && e.source === origin && e.status === 'confirmed' ? e : null;
    if (e.status === 'confirmed') {
      if (!e.imported && origin !== null && e.confirmedBy === origin) return e;
      // confirmed by another indexer (or by none known): unverified until this one confirms it
      return { ...e, status: 'accepted', note: 'unverified' };
    }
    if (e.imported) return { ...e, note: 'unverified' };
    // decided lost through an indexer's events: by that indexer only
    if (e.status === 'failed' && e.reason === 'race' && e.confirmedBy && e.confirmedBy !== origin) return { ...e, status: 'accepted', reason: null, note: 'unverified' };
    if (e.status !== 'accepted') return e;
    const old = ctx.nowUnix > 0n && e.atUnix !== null && ctx.nowUnix - atOf(e) > TAKE_SETTLE_SECONDS;
    return old ? { ...e, note: (ctx.noPayerList ?? listed === null) ? 'unconfirmed' : 'undecided' } : e;
  };
  const merged: TakeView[] = [...local.map(view).filter((e): e is TakeView => e !== null), ...(listed ?? []).filter((e) => !have.has(e.txid))];
  return merged.sort((a, b) => (atOf(a) === atOf(b) ? 0 : atOf(a) > atOf(b) ? -1 : 1));
}

/**
 * Confirms, for the indexer `origin`, the stored takes its payer list shows (the wallet's attempts
 * and the cache of any indexer). Returns true when one changed.
 */
export function confirmTakes(store: Pick<TakeStore, 'setStatus'>, takes: readonly TakeEntry[], listed: ReadonlySet<string>, origin: string | null = null): boolean {
  let changed = false;
  for (const e of takes) {
    if (!listed.has(e.txid)) continue;
    const extra = { confirmedBy: origin, viaList: true, imported: false, ...(e.fromIndexer ? { source: origin } : {}) };
    if (store.setStatus(e.txid, 'confirmed', ['accepted', 'dropped', 'failed', 'confirmed'], extra)) changed = true;
  }
  return changed;
}

/**
 * Stores what a read of the indexer `origin`'s payer list makes final: the takes past the reorg
 * bound, as confirmed by it (the store's) or as its cache (the others). Nothing is removed or
 * reopened. Returns true when the store changed.
 */
export function storeFinal(store: Pick<TakeStore, 'list' | 'setStatus' | 'remember'>, listed: readonly TakeView[], origin: string): boolean {
  const final = listed.filter((e) => !e.unsettled);
  const a = confirmTakes(store, store.list(), new Set(final.map((e) => e.txid)), origin);
  const b = store.remember(final, origin) > 0;
  return a || b;
}

/** What the events of a take's orders establish: Filled, the race lost, or nothing yet. */
export type TakeDecision = 'filled' | 'lost' | 'open';

/**
 * Decides an accepted take the payer list does not show, from the events of its first
 * DECIDE_ORDERS orders (oldest first, DECIDE_EVENT_PAGES pages of 100 each), as the head of this
 * file says. `caughtUp`: the indexer is caught up, so a missing event of the take is not a lag.
 */
export async function decideTake(
  indexer: Pick<IndexerApi, 'orderEvents'>, take: Pick<TakeEntry, 'txid' | 'orders' | 'daa' | 'atUnix' | 'spent'>, nowMs: number, signal?: AbortSignal, caughtUp = true,
): Promise<TakeDecision> {
  const txid = take.txid.toLowerCase();
  const daa = take.daa !== null && /^\d+$/.test(take.daa) && BigInt(take.daa) > 0n ? Number(take.daa) : null;
  const atMs = take.atUnix !== null ? Number(take.atUnix) * 1000 : null;
  const canLose = caughtUp && daa !== null && atMs !== null && nowMs - atMs > Number(TAKE_SETTLE_SECONDS) * 1000;
  let lost = false;
  for (const id of take.orders.slice(0, DECIDE_ORDERS)) {
    const events: EventView[] = [];
    let after: string | undefined;
    try {
      for (let page = 0; page < DECIDE_EVENT_PAGES; page++) {
        const r = await indexer.orderEvents(id, { limit: 100, ...(after !== undefined ? { after } : {}) }, signal ? { signal } : {});
        if (!r) break;
        events.push(...r.items);
        if (!r.next_cursor || r.items.length === 0) break;
        after = r.next_cursor;
      }
    } catch {
      /* this order proves nothing */
    }
    const own = events.filter((e) => e.txid.toLowerCase() === txid);
    // Filled once its event is past the reorg bound; until then it proves nothing to store
    if (own.length) return own.every((e) => e.settled === true) ? 'filled' : 'open';
    if (!canLose) continue;
    const outpoint = take.spent?.[id.toLowerCase()];
    if (outpoint) {
      // the spend of the outpoint the take spent: the order's next event after the one that made it
      const made = outpoint.split(':')[0]!;
      const i = events.findIndex((e) => e.txid.toLowerCase() === made);
      const next = i >= 0 ? events.slice(i + 1).find((e) => e.txid.toLowerCase() !== made) : undefined;
      if (next && next.txid.toLowerCase() !== txid) lost = true;
    }
  }
  return lost ? 'lost' : 'open';
}

/** The decisions of this session, by indexer and txid: a final one is kept, 'open' is retried. */
const decisions = new WeakMap<object, Map<string, { at: number; decision: TakeDecision }>>();
const decisionsOf = (indexer: object) => {
  let m = decisions.get(indexer);
  if (!m) decisions.set(indexer, (m = new Map()));
  return m;
};

/**
 * Decides the undecided takes of `local` that `listed` does not show (at most DECIDE_TAKES, each at
 * most once per DECIDE_EVERY_MS) and writes what is proven to the store: Filled as confirmed by
 * `origin`, a lost race as failed. Returns true when the store changed.
 */
export async function decideTakes(
  indexer: Pick<IndexerApi, 'orderEvents'> & object, store: Pick<TakeStore, 'setStatus'>, local: readonly TakeEntry[], listed: ReadonlySet<string>, nowMs: number, signal?: AbortSignal,
  o: { origin?: string | null; caughtUp?: boolean } = {},
): Promise<boolean> {
  const seen = decisionsOf(indexer);
  const origin = o.origin ?? null;
  const caughtUp = o.caughtUp ?? true;
  const undecided = (e: TakeEntry) => !e.fromIndexer && (e.status === 'accepted' || e.status === 'dropped');
  const todo = local.filter((e) => undecided(e) && !listed.has(e.txid) && e.orders.length > 0).filter((e) => {
    const d = seen.get(e.txid);
    return !d || (d.decision === 'open' && nowMs - d.at >= DECIDE_EVERY_MS);
  }).slice(0, DECIDE_TAKES);
  let changed = false;
  const write = (e: TakeEntry, decision: TakeDecision) => {
    if (decision === 'filled' && store.setStatus(e.txid, 'confirmed', ['accepted', 'dropped'], { confirmedBy: origin, viaList: false })) changed = true;
    if (decision === 'lost' && store.setStatus(e.txid, 'failed', ['accepted', 'dropped'], { reason: 'race', reasonText: null, confirmedBy: origin })) changed = true;
  };
  for (const e of todo) {
    const d0 = seen.get(e.txid);
    const decision = d0 && d0.decision !== 'open' ? d0.decision : await decideTake(indexer, e, nowMs, signal, caughtUp);
    if (signal?.aborted) return changed;
    seen.set(e.txid, { at: nowMs, decision });
    write(e, decision);
  }
  // a final decision of an earlier load applies to the store again (another tab may have written it)
  for (const e of local) {
    const d = seen.get(e.txid);
    if (d && undecided(e) && !todo.includes(e)) write(e, d.decision);
  }
  return changed;
}

/** The wallet's takes and whether older ones are not shown (an incomplete history, or one cut). */
export interface WalletTakes {
  takes: TakeView[];
  olderCut: boolean;
}

/**
 * The wallet's takes (`reconcileTakes`), read again after each own accepted transaction and after
 * `reload` (the list's load or refresh). With an indexer and the wallet's key, the payer's list is
 * read through `sharedPayerRead`, and the store follows it (`confirmTakes`, the cache,
 * only what is settled); the takes it does not show are decided from their orders' events
 * (`decideTakes`). `ownOrders` are the wallet's own orders, `caughtUp` whether the indexer is
 * caught up.
 */
export function useWalletTakes(
  store: TakeStore | null | undefined,
  indexer: (Pick<IndexerApi, 'fills'> & Partial<Pick<IndexerApi, 'orderEvents'>> & { origin?: string }) | null,
  reload: unknown = null,
  o: { payer?: Hex | null; ownOrders?: ReadonlySet<string>; origin?: string | null; caughtUp?: boolean } = {},
): WalletTakes {
  const [version, setVersion] = useState(0);
  useEffect(() => onOwnTxAccepted(() => setVersion((n) => n + 1)), []);
  const local = useMemo(() => store?.list() ?? [], [store, version, reload]);
  const origin = o.origin ?? null;
  const [read, setRead] = useState<PayerFills | null>(null);
  const payer = o.payer ?? null;
  const source = useRef<unknown>(null);
  // reads of the payer list that are over (an answer may be null: no list)
  const [readsDone, setReadsDone] = useState(0);
  useEffect(() => {
    // another indexer or key: its list is not this one
    const key = indexer && payer ? [indexer, payer] : null;
    if (!key || source.current === null || (source.current as unknown[])[0] !== indexer || (source.current as unknown[])[1] !== payer) setRead(null);
    source.current = key;
    if (!indexer || !payer) return;
    let gone = false;
    void sharedPayerRead(indexer, payer, listKnown(store?.list() ?? [], origin)).then((f) => {
      if (gone) return;
      setRead(f);
      setReadsDone((n) => n + 1);
    });
    return () => {
      gone = true;
    };
  }, [indexer, payer, reload, version, origin]);
  const ownKey = o.ownOrders ? [...o.ownOrders].sort().join(',') : '';
  const listed = useMemo(() => (read && !read.failed ? indexerTakes(read.fills, o.ownOrders ?? new Set()) : null), [read, ownKey]);
  // an answer without the list: an indexer that does not serve it (a failed read is not that)
  const noPayerList = readsDone > 0 && read === null;
  useEffect(() => {
    if (!store || !listed || !read || !origin) return;
    if (storeFinal(store, listed, origin)) setVersion((n) => n + 1);
  }, [store, listed, read, origin]);
  // the takes the payer list does not show: decided from their orders' events, once the list (or
  // its absence) is known
  const listedKey = listed ? listed.map((e) => e.txid).join(',') : '-';
  const caughtUp = o.caughtUp ?? false;
  useEffect(() => {
    const events = indexer?.orderEvents ? (indexer as Pick<IndexerApi, 'orderEvents'> & object) : null;
    // with a payer list to read, its first answer comes first
    if (!store || !events || (payer && indexer?.fills && readsDone === 0)) return;
    const ctl = new AbortController();
    void decideTakes(events, store, local, new Set((listed ?? []).map((e) => e.txid)), Date.now(), ctl.signal, { origin, caughtUp }).then((changed) => {
      if (changed && !ctl.signal.aborted) setVersion((n) => n + 1);
    });
    return () => ctl.abort();
  }, [store, indexer, local, listedKey, readsDone, origin, caughtUp]);
  const takes = useMemo(() => reconcileTakes(local, listed, { nowUnix: BigInt(Math.floor(Date.now() / 1000)), noPayerList, origin }), [local, listed, noPayerList, origin]);
  return { takes, olderCut: !!read?.more || !!store?.historyCut() || (!!indexer && !!payer && readCut(indexer, payer)) };
}

/** What an attempt's Order history row says in its Status cell. */
export type TakeRowStatus = 'filled' | 'pending' | 'not-filled';

export function takeRowStatus(e: Pick<TakeEntry, 'status'>): TakeRowStatus {
  return e.status === 'confirmed' ? 'filled' : e.status === 'accepted' ? 'pending' : 'not-filled';
}

/** Why an attempt did not fill, in words. Null for one that filled or may have. */
export function takeReasonText(e: Pick<TakeEntry, 'status' | 'reason' | 'reasonText'>): string | null {
  if (takeFilled(e)) return null;
  if (e.reason === 'race') return t('orders.take.race');
  return e.reasonText ?? t('orders.take.otherReason');
}

/** The price of an attempt in sompi per `scale` base units (a state price), null when unknown. */
export function takePrice(e: Pick<TakeEntry, 'kas' | 'scale' | 'amount' | 'priceUnknown'>): bigint | null {
  const amount = BigInt(e.amount);
  return amount > 0n && !e.priceUnknown && BigInt(e.scale) > 0n ? (BigInt(e.kas) * BigInt(e.scale)) / amount : null;
}

/** The KAS of a take, null when unknown. */
export const takeKas = (e: Pick<TakeEntry, 'kas' | 'priceUnknown'>): bigint | null => (e.priceUnknown ? null : BigInt(e.kas));

/** The attempts of a market, or all of them: a take trades one token against KAS. */
export const takesOfMarket = <T extends TakeEntry>(takes: readonly T[], market: { base: Hex; quote?: Hex | null } | null): T[] =>
  market ? takes.filter((e) => !market.quote && e.token === market.base) : [...takes];
