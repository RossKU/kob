// The wallet's direct fills from the book as rows of Order history and Trade history.
//
// Two sources, reconciled by txid (`reconcileTakes`):
// - The indexer's list of the fills the wallet paid for (`GET /v1/fills?payer=<its key>`,
//   `payerFills`). A fill there whose order is not the wallet's own is one of its direct takes
//   (`indexerTakes`), on any device and after a storage wipe. Several fills of one transaction are
//   one take. A fill of the wallet's own order that the wallet paid for is left to that order's
//   rows, so it is never counted twice.
// - The local take store (kob/takes.ts) for what the indexer cannot know: an attempt still pending,
//   refused by the node, or dropped after acceptance. A stored attempt the indexer lists is
//   confirmed (Filled), in the store too.
//
// Budget: one paged read of the payer's fills per load or refresh of a list, PAYER_PAGE fills a
// page, following `next_cursor` for at most PAYER_PAGES pages. No node request. An indexer that
// does not filter by payer (an older one ignores the parameter and serves every fill) is detected
// by an item without a `payer` field or with another payer: its answer is not used, and the list
// is the local store's alone, so other wallets' fills are never shown as the wallet's.
import { useEffect, useMemo, useState } from 'preact/hooks';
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

/** An attempt the indexer has not settled: accepted and not listed yet, or dropped. */
export const takeUnsettled = (e: Pick<TakeEntry, 'status'>): boolean => e.status === 'accepted' || e.status === 'dropped';

/**
 * Every fill whose transaction `payer` funded, newest first, following `next_cursor` for at most
 * PAYER_PAGES pages (a page may be short and still have a cursor). Null when the indexer's answer
 * is not filtered by payer (an item without a `payer` field, or with another payer) or the read
 * failed: the caller then has nothing from the indexer.
 */
export async function payerFills(indexer: Pick<IndexerApi, 'fills'>, payer: Hex, signal?: AbortSignal): Promise<EventView[] | null> {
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
      if (!r.next_cursor) break;
      before = r.next_cursor;
    }
  } catch {
    return null;
  }
  return out;
}

/**
 * The wallet's direct takes among the fills it paid for: the fills of orders that are not its own
 * (`ownOrders`, lower-case covenant ids), of a KAS book, one take per transaction, Filled. The
 * side is the wallet's: an ask filled is a buy. Its KAS is each fill's amount at its price on the
 * token's scale (`scaleOf`); the network fee is not in the list.
 */
export function indexerTakes(fills: readonly EventView[], ownOrders: ReadonlySet<string>, scaleOf: (token: Hex) => bigint): TakeEntry[] {
  const byTx = new Map<string, EventView[]>();
  for (const e of fills) {
    if (e.kind !== 'fill' || !e.token || ownOrders.has(e.covenant_id.toLowerCase()) || e.amount === null || !/^\d+$/.test(e.amount)) continue;
    const k = e.txid.toLowerCase();
    byTx.set(k, [...(byTx.get(k) ?? []), e]);
  }
  const out: TakeEntry[] = [];
  for (const [txid, evs] of byTx) {
    const token = evs[0]!.token!.toLowerCase();
    const side = evs[0]!.side === 2 ? 'sell' : 'buy';
    const same = evs.filter((e) => e.token!.toLowerCase() === token && (e.side === 2 ? 'sell' : 'buy') === side);
    const scale = scaleOf(token);
    const amount = same.reduce((a, e) => a + BigInt(e.amount!), 0n);
    const kas = same.reduce((a, e) => a + (e.price !== null && /^\d+$/.test(e.price) && scale > 0n ? quoteOf(BigInt(e.amount!), BigInt(e.price), scale, 'down') : 0n), 0n);
    const ts = Math.max(...same.map((e) => (typeof e.ts === 'number' ? e.ts : 0)));
    out.push({
      version: 1, txid, token, side, amount: amount.toString(), kas: kas.toString(), fee: '0', scale: scale.toString(),
      orders: same.map((e) => e.covenant_id.toLowerCase()), daa: String(Math.max(...same.map((e) => e.daa))), atUnix: ts > 0 ? String(Math.floor(ts / 1000)) : null, status: 'confirmed',
    });
  }
  return out;
}

const atOf = (e: TakeEntry): bigint => (e.atUnix !== null ? BigInt(e.atUnix) : 0n);

/**
 * The wallet's takes from both sources, newest first. Without the indexer's list (`listed` null)
 * it is the store's. With it, a stored attempt the indexer lists is Filled, and a take the indexer
 * lists that the store does not have is shown from the indexer's data.
 */
export function reconcileTakes(local: readonly TakeEntry[], listed: readonly TakeEntry[] | null): TakeEntry[] {
  if (!listed) return [...local];
  const ids = new Set(listed.map((e) => e.txid));
  const have = new Set(local.map((e) => e.txid));
  const merged = [...local.map((e) => (ids.has(e.txid) && e.status !== 'confirmed' ? { ...e, status: 'confirmed' as const } : e)), ...listed.filter((e) => !have.has(e.txid))];
  return merged.sort((a, b) => (atOf(a) === atOf(b) ? 0 : atOf(a) > atOf(b) ? -1 : 1));
}

/** Confirms the stored attempts the indexer lists. Returns true when one changed. */
export function confirmTakes(store: Pick<TakeStore, 'setStatus'>, takes: readonly TakeEntry[], listed: ReadonlySet<string>): boolean {
  let changed = false;
  for (const e of takes) if (e.status !== 'confirmed' && listed.has(e.txid) && store.setStatus(e.txid, 'confirmed', ['accepted', 'dropped', 'failed'])) changed = true;
  return changed;
}

/**
 * The wallet's takes (`reconcileTakes`), read again after each own accepted transaction and after
 * `reload` (the list's load or refresh). With an indexer and the wallet's key, the payer's fills
 * are read once per `reload` (`payerFills`); `ownOrders` are the wallet's own orders and
 * `scaleOf` a token's scale.
 */
export function useWalletTakes(
  store: TakeStore | null | undefined,
  indexer: Pick<IndexerApi, 'fills'> | null,
  reload: unknown = null,
  o: { payer?: Hex | null; ownOrders?: ReadonlySet<string>; scaleOf?: (token: Hex) => bigint } = {},
): TakeEntry[] {
  const [version, setVersion] = useState(0);
  useEffect(() => onOwnTxAccepted(() => setVersion((n) => n + 1)), []);
  const local = useMemo(() => store?.list() ?? [], [store, version, reload]);
  const [fills, setFills] = useState<EventView[] | null>(null);
  const payer = o.payer ?? null;
  useEffect(() => {
    setFills(null);
    if (!indexer || !payer) return;
    const ctl = new AbortController();
    void payerFills(indexer, payer, ctl.signal).then((f) => {
      if (!ctl.signal.aborted) setFills(f);
    });
    return () => ctl.abort();
  }, [indexer, payer, reload, version]);
  const ownKey = o.ownOrders ? [...o.ownOrders].sort().join(',') : '';
  const listed = useMemo(() => (fills ? indexerTakes(fills, o.ownOrders ?? new Set(), o.scaleOf ?? (() => 0n)) : null), [fills, ownKey]);
  useEffect(() => {
    if (store && listed && confirmTakes(store, local, new Set(listed.map((e) => e.txid)))) setVersion((n) => n + 1);
  }, [store, listed, local]);
  return useMemo(() => reconcileTakes(local, listed), [local, listed]);
}

/** What an attempt's Order history row says in its Status cell. */
export type TakeRowStatus = 'filled' | 'pending' | 'not-filled';

export function takeRowStatus(e: Pick<TakeEntry, 'status'>): TakeRowStatus {
  return e.status === 'confirmed' ? 'filled' : e.status === 'accepted' ? 'pending' : 'not-filled';
}

/** Why an attempt did not fill, in words. Null for one that filled or may have. */
export function takeReasonText(e: Pick<TakeEntry, 'status' | 'reason' | 'reasonText'>): string | null {
  if (takeFilled(e)) return null;
  if (e.reason === 'race' || e.status === 'dropped') return t('orders.take.race');
  return e.reasonText ?? t('orders.take.otherReason');
}

/** The price of an attempt in sompi per `scale` base units (a state price), null for nothing. */
export function takePrice(e: Pick<TakeEntry, 'kas' | 'scale' | 'amount'>): bigint | null {
  const amount = BigInt(e.amount);
  return amount > 0n ? (BigInt(e.kas) * BigInt(e.scale)) / amount : null;
}

/** The attempts of a market, or all of them: a take trades one token against KAS. */
export const takesOfMarket = (takes: readonly TakeEntry[], market: { base: Hex; quote?: Hex | null } | null): TakeEntry[] =>
  market ? takes.filter((e) => !market.quote && e.token === market.base) : [...takes];
