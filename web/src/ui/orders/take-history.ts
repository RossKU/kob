// The wallet's direct fills from the book as rows of Order history and Trade history.
//
// Two sources, reconciled by txid (`reconcileTakes`):
// - The indexer's list of the fills the wallet paid for (`GET /v1/fills?payer=<its key>`,
//   `payerFills`). A transaction there whose fills are of one side and of orders that are not the
//   wallet's own is one of its direct takes (`indexerTakes`), on any device and after a storage
//   wipe. A fill of the wallet's own order is left to that order's rows, so it is never counted
//   twice. A transaction whose fills cover both sides is a match the key made as an executor, not
//   a take. Each fill's KAS is its amount at its price on its own order's scale (the item's
//   `scale`); a fill without one leaves the take's price unknown.
// - The local take store (kob/takes.ts) for what the indexer cannot know: an attempt still pending,
//   or refused by the node. A stored attempt the indexer lists is confirmed (Filled), in the store
//   too.
//
// An accepted take the payer list does not show is decided from the orders it filled, on evidence
// only (`decideTake`): an event of one of them carrying its txid makes it Filled; one of them spent
// by another transaction at or after the take's DAA, read more than TAKE_SETTLE_SECONDS after the
// take, makes it "Not filled: the order was taken first". Otherwise it stays Pending, and after
// TAKE_SETTLE_SECONDS "Pending, not confirmed": never Not filled by time alone.
//
// The wallet's confirmed takes are kept in the take store, those known only from the indexer too
// (`fromIndexer`): a confirmed fill never changes, so the views render from the store at once,
// with the indexer unreachable too.
//
// Budget: the payer's list is read at most once per PAYER_READ_EVERY_MS per indexer and wallet,
// shared by every view of the page (`sharedPayerRead`), and again right after the wallet's own
// accepted transaction and on an explicit Refresh (`refreshPayerReads`). A read is incremental: the
// newest page of PAYER_PAGE fills, following `next_cursor` only until a page holds a take the store
// already has as confirmed (the older ones are stored), at most PAYER_PAGES pages; the whole list,
// up to that bound, only while the store has no confirmed take of this wallet. A list cut at the
// bound says so. Then, for
// at most DECIDE_TAKES undecided takes per load, each at most once per DECIDE_EVERY_MS, the events
// of at most DECIDE_ORDERS of its orders (`GET /v1/orders/{id}/events`, at most DECIDE_EVENT_PAGES
// pages of 100): at most 5 x 3 x 3 = 45 reads per load, one per order in the usual case. A
// decision is kept for the session. No node request. An indexer that does not filter by payer (an older one ignores the parameter and serves
// every fill) is detected by an item without a `payer` field or with another payer: its answer is
// not used, and the list is the local store's alone, so other wallets' fills are never shown as
// the wallet's.
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { onOwnTxAccepted } from '../../app/commit';
import type { IndexerApi } from '../../data/indexer';
import type { EventView } from '../../data/indexer-types';
import { t } from '../../i18n';
import { takeFilled, type TakeEntry, type TakeStore } from '../../kob/takes';
import type { Hex } from '../../kob/types';
import { quoteOf } from '../../kob/units';

/** The reads of the payer's list of this page, by indexer and wallet key, with when they started. */
const payerReads = new WeakMap<object, Map<string, { at: number; epoch: number; read: Promise<PayerFills | null> }>>();
/** Bumped by an explicit Refresh and by the wallet's own accepted transaction: every read is old then. */
let readEpoch = 0;
onOwnTxAccepted(() => {
  readEpoch++;
});

/**
 * The payer's list, read at most once per PAYER_READ_EVERY_MS per indexer and wallet: a view that
 * asks within that window shares the read in flight or its answer. The store's confirmed txids
 * (known) make the read incremental (payerFills). A failed read is not shared.
 */
export function sharedPayerRead(indexer: Pick<IndexerApi, 'fills'> & object, payer: Hex, known: ReadonlySet<string>, nowMs = Date.now()): Promise<PayerFills | null> {
  let m = payerReads.get(indexer);
  if (!m) payerReads.set(indexer, (m = new Map()));
  const key = payer.toLowerCase();
  const had = m.get(key);
  if (had && had.epoch === readEpoch && nowMs - had.at >= 0 && nowMs - had.at < PAYER_READ_EVERY_MS) return had.read;
  const read = payerFills(indexer, key, undefined, known);
  const entry = { at: nowMs, epoch: readEpoch, read };
  m.set(key, entry);
  void read.then((r) => {
    if (r?.failed && m!.get(key) === entry) m!.delete(key);
  });
  return read;
}

/** Makes the next read of the payer's list go to the indexer (an explicit Refresh). */
export function refreshPayerReads(): void {
  readEpoch++;
}

/** Fills a page of the payer's list. */
export const PAYER_PAGE = 200;
/** Most pages of the payer's list one read follows. */
export const PAYER_PAGES = 5;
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
   * 'unverified': imported from a backup and not listed by the indexer.
   */
  note?: 'unconfirmed' | 'undecided' | 'unverified';
}

/** How long one read of the payer's list serves every view of the page. */
export const PAYER_READ_EVERY_MS = 60_000;

/** The payer's fills, newest first, and whether the list was cut at PAYER_PAGES pages. */
export interface PayerFills {
  fills: EventView[];
  more: boolean;
  /** The read failed (the indexer unreachable): no list this time, which says nothing about support. */
  failed?: boolean;
}

/**
 * Every fill whose transaction `payer` funded, newest first, following `next_cursor` for at most
 * PAYER_PAGES pages (a page may be short and still have a cursor). Null when the indexer's answer
 * is not filtered by payer (an item without a `payer` field, or with another payer) or the read
 * failed: the caller then has nothing from the indexer.
 */
export async function payerFills(indexer: Pick<IndexerApi, 'fills'>, payer: Hex, signal?: AbortSignal, known: ReadonlySet<string> = new Set()): Promise<PayerFills | null> {
  const me = payer.toLowerCase();
  const out: EventView[] = [];
  let before: string | undefined;
  try {
    for (let page = 0; page < PAYER_PAGES; page++) {
      const r = await indexer.fills({ payer: me, limit: PAYER_PAGE, ...(before !== undefined ? { before } : {}) }, signal ? { signal } : {});
      let reached = false;
      for (const e of r.items ?? []) {
        if (!Object.prototype.hasOwnProperty.call(e, 'payer') || typeof e.payer !== 'string' || e.payer.toLowerCase() !== me) return null;
        out.push(e);
        if (known.has(e.txid.toLowerCase())) reached = true;
      }
      // the older fills are stored already
      if (!r.next_cursor || reached) return { fills: out, more: false };
      before = r.next_cursor;
    }
  } catch {
    return { fills: [], more: false, failed: true };
  }
  return { fills: out, more: true };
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
export function indexerTakes(fills: readonly EventView[], ownOrders: ReadonlySet<string>): TakeEntry[] {
  const byTx = new Map<string, EventView[]>();
  for (const e of fills) {
    if (e.kind !== 'fill' || !e.token || e.amount === null || !/^\d+$/.test(e.amount)) continue;
    const k = e.txid.toLowerCase();
    byTx.set(k, [...(byTx.get(k) ?? []), e]);
  }
  const out: TakeEntry[] = [];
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
    });
  }
  return out;
}

const atOf = (e: TakeEntry): bigint => (e.atUnix !== null ? BigInt(e.atUnix) : 0n);

/** When the list is shown, for the "not confirmed" note (see the head of this file). */
export interface ReconcileContext {
  nowUnix: bigint;
  /** The indexer has no list of a wallet's direct fills (default: `listed` is null). */
  noPayerList?: boolean;
}

/**
 * The wallet's takes from both sources, newest first. Without the indexer's list (`listed` null)
 * it is the store's. With it, a stored attempt the indexer lists is Filled, and a take the indexer
 * lists that the store does not have is shown from the indexer's data. An accepted take the indexer
 * does not list reads as the head of this file says.
 */
export function reconcileTakes(local: readonly TakeEntry[], listed: readonly TakeEntry[] | null, ctx: ReconcileContext = { nowUnix: 0n }): TakeView[] {
  const ids = new Set((listed ?? []).map((e) => e.txid));
  const have = new Set(local.map((e) => e.txid));
  const view = (e0: TakeEntry): TakeView => {
    // `dropped` of an earlier build proves nothing: it is an accepted take
    const e: TakeEntry = e0.status === 'dropped' ? { ...e0, status: 'accepted', reason: null } : e0;
    if (ids.has(e.txid)) {
      const { imported: _imported, ...rest } = e;
      return { ...rest, status: 'confirmed' };
    }
    // imported from a backup: unverified whatever it says, until the indexer lists it
    if (e.imported) return { ...e, note: 'unverified' };
    if (e.status !== 'accepted') return e;
    const old = ctx.nowUnix > 0n && e.atUnix !== null && ctx.nowUnix - atOf(e) > TAKE_SETTLE_SECONDS;
    return old ? { ...e, note: (ctx.noPayerList ?? listed === null) ? 'unconfirmed' : 'undecided' } : e;
  };
  const merged: TakeView[] = [...local.map(view), ...(listed ?? []).filter((e) => !have.has(e.txid))];
  return merged.sort((a, b) => (atOf(a) === atOf(b) ? 0 : atOf(a) > atOf(b) ? -1 : 1));
}

/** Confirms the stored attempts the indexer lists. Returns true when one changed. */
export function confirmTakes(store: Pick<TakeStore, 'setStatus'>, takes: readonly TakeEntry[], listed: ReadonlySet<string>): boolean {
  let changed = false;
  for (const e of takes) if (e.status !== 'confirmed' && listed.has(e.txid) && store.setStatus(e.txid, 'confirmed', ['accepted', 'dropped', 'failed'])) changed = true;
  return changed;
}

/** What the events of a take's orders establish: Filled, the race lost, or nothing yet. */
export type TakeDecision = 'filled' | 'lost' | 'open';

/**
 * Decides an accepted take the payer list does not show, from the events of its first
 * DECIDE_ORDERS orders (oldest first, DECIDE_EVENT_PAGES pages of 100 each):
 * - an event carrying its txid: 'filled';
 * - read more than TAKE_SETTLE_SECONDS after the take, an event of another transaction that spent
 *   one of them (any kind but its creation) at or after the take's DAA: 'lost', the order was taken
 *   first. An event's DAA at or after the take's shows the indexer has passed it;
 * - anything else, or a failed read: 'open'.
 */
export async function decideTake(indexer: Pick<IndexerApi, 'orderEvents'>, take: Pick<TakeEntry, 'txid' | 'orders' | 'daa' | 'atUnix'>, nowMs: number, signal?: AbortSignal): Promise<TakeDecision> {
  const txid = take.txid.toLowerCase();
  const daa = take.daa !== null ? Number(take.daa) : null;
  const atMs = take.atUnix !== null ? Number(take.atUnix) * 1000 : null;
  const settled = atMs !== null && nowMs - atMs > Number(TAKE_SETTLE_SECONDS) * 1000;
  let lost = false;
  for (const id of take.orders.slice(0, DECIDE_ORDERS)) {
    let after: string | undefined;
    try {
      for (let page = 0; page < DECIDE_EVENT_PAGES; page++) {
        const r = await indexer.orderEvents(id, { limit: 100, ...(after !== undefined ? { after } : {}) }, signal ? { signal } : {});
        if (!r) break;
        for (const e of r.items) {
          if (e.txid.toLowerCase() === txid) return 'filled';
          if (settled && daa !== null && e.kind !== 'create' && e.daa >= daa) lost = true;
        }
        if (!r.next_cursor || r.items.length === 0) break;
        after = r.next_cursor;
      }
    } catch {
      /* this order proves nothing */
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
 * most once per DECIDE_EVERY_MS) and writes what is proven to the store: Filled as confirmed, a lost
 * race as failed. Returns true when the store changed.
 */
export async function decideTakes(
  indexer: Pick<IndexerApi, 'orderEvents'> & object, store: Pick<TakeStore, 'setStatus'>, local: readonly TakeEntry[], listed: ReadonlySet<string>, nowMs: number, signal?: AbortSignal,
): Promise<boolean> {
  const seen = decisionsOf(indexer);
  const todo = local.filter((e) => (e.status === 'accepted' || e.status === 'dropped') && !listed.has(e.txid) && e.orders.length > 0).filter((e) => {
    const d = seen.get(e.txid);
    return !d || (d.decision === 'open' && nowMs - d.at >= DECIDE_EVERY_MS);
  }).slice(0, DECIDE_TAKES);
  let changed = false;
  for (const e of todo) {
    const d0 = seen.get(e.txid);
    const decision = d0 && d0.decision !== 'open' ? d0.decision : await decideTake(indexer, e, nowMs, signal);
    if (signal?.aborted) return changed;
    seen.set(e.txid, { at: nowMs, decision });
    if (decision === 'filled' && store.setStatus(e.txid, 'confirmed', ['accepted', 'dropped'])) changed = true;
    if (decision === 'lost' && store.setStatus(e.txid, 'failed', ['accepted', 'dropped'], { reason: 'race', reasonText: null })) changed = true;
  }
  // a final decision of an earlier load applies to the store again (another tab may have written it)
  for (const e of local) {
    const d = seen.get(e.txid);
    if (!d || (e.status !== 'accepted' && e.status !== 'dropped') || todo.includes(e)) continue;
    if (d.decision === 'filled' && store.setStatus(e.txid, 'confirmed', ['accepted', 'dropped'])) changed = true;
    if (d.decision === 'lost' && store.setStatus(e.txid, 'failed', ['accepted', 'dropped'], { reason: 'race', reasonText: null })) changed = true;
  }
  return changed;
}

/** The wallet's takes and whether the indexer's list of them was cut (older fills not read). */
export interface WalletTakes {
  takes: TakeView[];
  olderCut: boolean;
}

/**
 * The wallet's takes (`reconcileTakes`), read again after each own accepted transaction and after
 * `reload` (the list's load or refresh). With an indexer and the wallet's key, the payer's fills
 * are read once per `reload` (`payerFills`); the list on screen stays until the new one is in.
 * `ownOrders` are the wallet's own orders. The takes the list does not show are decided from their
 * orders' events (`decideTakes`).
 */
export function useWalletTakes(
  store: TakeStore | null | undefined,
  indexer: (Pick<IndexerApi, 'fills'> & Partial<Pick<IndexerApi, 'orderEvents'>>) | null,
  reload: unknown = null,
  o: { payer?: Hex | null; ownOrders?: ReadonlySet<string> } = {},
): WalletTakes {
  const [version, setVersion] = useState(0);
  useEffect(() => onOwnTxAccepted(() => setVersion((n) => n + 1)), []);
  const local = useMemo(() => store?.list() ?? [], [store, version, reload]);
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
    const known = new Set((store?.list() ?? []).filter((e) => e.status === 'confirmed').map((e) => e.txid));
    void sharedPayerRead(indexer, payer, known).then((f) => {
      if (gone) return;
      setRead(f);
      setReadsDone((n) => n + 1);
    });
    return () => {
      gone = true;
    };
  }, [indexer, payer, reload, version]);
  const ownKey = o.ownOrders ? [...o.ownOrders].sort().join(',') : '';
  const listed = useMemo(() => (read && !read.failed ? indexerTakes(read.fills, o.ownOrders ?? new Set()) : null), [read, ownKey]);
  // an answer without the list: an indexer that does not serve it (a failed read is not that)
  const noPayerList = readsDone > 0 && read === null;
  useEffect(() => {
    if (!store || !listed) return;
    // the stored attempts it lists are confirmed, and the takes only it knows are kept
    const confirmed = confirmTakes(store, local, new Set(listed.map((e) => e.txid)));
    if (store.remember(listed) > 0 || confirmed) setVersion((n) => n + 1);
  }, [store, listed, local]);
  // the takes the payer list does not show: decided from their orders' events, once the list (or
  // its absence) is known
  const listedKey = listed ? listed.map((e) => e.txid).join(',') : '-';
  useEffect(() => {
    const events = indexer?.orderEvents ? (indexer as Pick<IndexerApi, 'orderEvents'> & object) : null;
    // with a payer list to read, its first answer comes first
    if (!store || !events || (payer && indexer?.fills && readsDone === 0)) return;
    const ctl = new AbortController();
    void decideTakes(events, store, local, new Set((listed ?? []).map((e) => e.txid)), Date.now(), ctl.signal).then((changed) => {
      if (changed && !ctl.signal.aborted) setVersion((n) => n + 1);
    });
    return () => ctl.abort();
  }, [store, indexer, local, listedKey, readsDone]);
  const takes = useMemo(() => reconcileTakes(local, listed, { nowUnix: BigInt(Math.floor(Date.now() / 1000)), noPayerList }), [local, listed, noPayerList]);
  return { takes, olderCut: !!read?.more };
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
