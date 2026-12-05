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
// An accepted take the indexer does not list stays Pending. After TAKE_UNLISTED_SECONDS it reads
// "Not filled" when the indexer serves the payer's list and is following the chain, and "Pending,
// not confirmed" when it cannot tell (no payer list).
//
// Budget: one paged read of the payer's fills per load or refresh of a list, PAYER_PAGE fills a
// page, following `next_cursor` for at most PAYER_PAGES pages; a list cut there says so. No node
// request. An indexer that does not filter by payer (an older one ignores the parameter and serves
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

/** Fills a page of the payer's list. */
export const PAYER_PAGE = 200;
/** Most pages of the payer's list one read follows. */
export const PAYER_PAGES = 5;
/** How long an accepted take may stay unlisted before the rule above decides what it reads. */
export const TAKE_UNLISTED_SECONDS = 600n;

/** A take as a row shows it: a stored or listed take, with what is not proven about it. */
export interface TakeView extends TakeEntry {
  /**
   * 'unconfirmed': accepted long ago, and the indexer cannot list it (no payer list).
   * 'unverified': imported from a backup and not listed by the indexer.
   */
  note?: 'unconfirmed' | 'unverified';
}

/** The payer's fills, newest first, and whether the list was cut at PAYER_PAGES pages. */
export interface PayerFills {
  fills: EventView[];
  more: boolean;
}

/**
 * Every fill whose transaction `payer` funded, newest first, following `next_cursor` for at most
 * PAYER_PAGES pages (a page may be short and still have a cursor). Null when the indexer's answer
 * is not filtered by payer (an item without a `payer` field, or with another payer) or the read
 * failed: the caller then has nothing from the indexer.
 */
export async function payerFills(indexer: Pick<IndexerApi, 'fills'>, payer: Hex, signal?: AbortSignal): Promise<PayerFills | null> {
  const me = payer.toLowerCase();
  const out: EventView[] = [];
  let before: string | undefined;
  try {
    for (let page = 0; page < PAYER_PAGES; page++) {
      const r = await indexer.fills({ payer: me, limit: PAYER_PAGE, ...(before !== undefined ? { before } : {}) }, signal ? { signal } : {});
      for (const e of r.items ?? []) {
        if (!Object.prototype.hasOwnProperty.call(e, 'payer') || typeof e.payer !== 'string' || e.payer.toLowerCase() !== me) return null;
        out.push(e);
      }
      if (!r.next_cursor) return { fills: out, more: false };
      before = r.next_cursor;
    }
  } catch {
    return null;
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

/** What decides an unlisted take (see the head of this file). */
export interface ReconcileContext {
  nowUnix: bigint;
  /** The indexer is following the chain. */
  following: boolean;
}

/**
 * The wallet's takes from both sources, newest first. Without the indexer's list (`listed` null)
 * it is the store's. With it, a stored attempt the indexer lists is Filled, and a take the indexer
 * lists that the store does not have is shown from the indexer's data. An accepted take the indexer
 * does not list reads as the head of this file says.
 */
export function reconcileTakes(local: readonly TakeEntry[], listed: readonly TakeEntry[] | null, ctx: ReconcileContext = { nowUnix: 0n, following: false }): TakeView[] {
  const ids = new Set((listed ?? []).map((e) => e.txid));
  const have = new Set(local.map((e) => e.txid));
  const view = (e0: TakeEntry): TakeView => {
    // `dropped` of an earlier build proves nothing: it is an accepted take
    const e: TakeEntry = e0.status === 'dropped' ? { ...e0, status: 'accepted', reason: null } : e0;
    if (ids.has(e.txid)) {
      const { imported: _imported, ...rest } = e;
      return { ...rest, status: 'confirmed' };
    }
    if (e.status === 'confirmed') return e;
    const imported = e.imported ? { note: 'unverified' as const } : {};
    if (e.status !== 'accepted') return { ...e, ...imported };
    const old = ctx.nowUnix > 0n && e.atUnix !== null && ctx.nowUnix - atOf(e) > TAKE_UNLISTED_SECONDS;
    if (!old) return { ...e, ...imported };
    if (listed && ctx.following) return { ...e, status: 'dropped', reason: null, reasonText: null };
    return { ...e, note: e.imported ? 'unverified' : 'unconfirmed' };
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

/** The wallet's takes and whether the indexer's list of them was cut (older fills not read). */
export interface WalletTakes {
  takes: TakeView[];
  olderCut: boolean;
}

/**
 * The wallet's takes (`reconcileTakes`), read again after each own accepted transaction and after
 * `reload` (the list's load or refresh). With an indexer and the wallet's key, the payer's fills
 * are read once per `reload` (`payerFills`); the list on screen stays until the new one is in.
 * `ownOrders` are the wallet's own orders, `following` whether the indexer follows the chain.
 */
export function useWalletTakes(
  store: TakeStore | null | undefined,
  indexer: Pick<IndexerApi, 'fills'> | null,
  reload: unknown = null,
  o: { payer?: Hex | null; ownOrders?: ReadonlySet<string>; following?: boolean } = {},
): WalletTakes {
  const [version, setVersion] = useState(0);
  useEffect(() => onOwnTxAccepted(() => setVersion((n) => n + 1)), []);
  const local = useMemo(() => store?.list() ?? [], [store, version, reload]);
  const [read, setRead] = useState<PayerFills | null>(null);
  const payer = o.payer ?? null;
  const source = useRef<unknown>(null);
  useEffect(() => {
    // another indexer or key: its list is not this one
    const key = indexer && payer ? [indexer, payer] : null;
    if (!key || source.current === null || (source.current as unknown[])[0] !== indexer || (source.current as unknown[])[1] !== payer) setRead(null);
    source.current = key;
    if (!indexer || !payer) return;
    const ctl = new AbortController();
    void payerFills(indexer, payer, ctl.signal).then((f) => {
      if (!ctl.signal.aborted) setRead(f);
    });
    return () => ctl.abort();
  }, [indexer, payer, reload, version]);
  const ownKey = o.ownOrders ? [...o.ownOrders].sort().join(',') : '';
  const listed = useMemo(() => (read ? indexerTakes(read.fills, o.ownOrders ?? new Set()) : null), [read, ownKey]);
  useEffect(() => {
    if (store && listed && confirmTakes(store, local, new Set(listed.map((e) => e.txid)))) setVersion((n) => n + 1);
  }, [store, listed, local]);
  const following = !!o.following;
  const takes = useMemo(() => reconcileTakes(local, listed, { nowUnix: BigInt(Math.floor(Date.now() / 1000)), following }), [local, listed, following]);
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
  if (e.status === 'dropped') return t('orders.take.unlisted');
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
