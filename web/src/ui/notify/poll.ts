// One notification poll of a wallet, and one of its watched invoices. There are no timers and no
// DOM, because the provider schedules them.
//
// Orders: the indexer's live orders of the maker (`status=active`, up to ACTIVE_PAGES) plus the
// newest page of the maker's unfiltered history. An order that just left the active list, by a
// fill, a kill or a refund, is then still seen with its final status. The orders become snapshots,
// are diffed against the stored ones and stored again. Any source that fails leaves the stored
// state untouched, so a down indexer never reads as "everything vanished".
// Payments: P2PK KAS UTXOs from the node (`utxos.fundingFor`) and `owned` token UTXOs from the
// indexer. See `diffPayments` for the change heuristic.
import { readClock } from '../../app/env';
import type { Services } from '../../app/services';
import type { OrderView } from '../../data/indexer-types';
import { diffInvoice, diffOrders, diffPayments, diffVanished, isLiveStatus, isTerminalInvoice, snapshotMap, type IncomingPayment, type NotificationEvent, type NotificationStore } from '../../kob/notifications';
import type { Clock } from '../../kob/plan-types';
import type { Hex } from '../../kob/types';
import { sanitizeUntrusted } from '../../kob/registry';

export const ORDERS_POLL_MS = 15_000;
export const INVOICE_POLL_MS = 30_000;
/**
 * The newest history page looked at next to the live orders. It shows new fills of recently placed
 * orders.
 */
const RECENT_LIMIT = 100;
/**
 * Kinds that mean an own order settled. Proceeds or a refund that arrive in the same poll are then
 * not an outside payment.
 */
const SETTLES: ReadonlySet<string> = new Set(['fill', 'partial', 'triggered', 'expired', 'refunded', 'killed', 'cancelled', 'reorg']);
/**
 * At most this many live orders that fell out of the lists are asked for by id in one poll. A
 * re-org rarely takes more.
 */
const MAX_LOOKUPS = 20;
/**
 * Pages of 200 of the wallet's live orders read per poll: 4,000. An older live order past them is
 * seen only in the newest history page or by a lookup (MAX_LOOKUPS). Otherwise it keeps its stored
 * snapshot.
 */
export const ACTIVE_PAGES = 20;

async function pollOrders(s: Services, store: NotificationStore, pubkey: Hex, nowMs: number, signal: AbortSignal | undefined): Promise<NotificationEvent[]> {
  if (!s.indexer) return [];
  const sig = signal ? { signal } : {};
  const [active, recent, clock] = await Promise.all([
    s.indexer.allOrders({ maker: pubkey, status: 'active', limit: 200 }, { ...sig, maxPages: ACTIVE_PAGES }),
    s.indexer.orders({ maker: pubkey, limit: RECENT_LIMIT }, sig).then((p) => p.items),
    readClock(s).catch((): Clock | null => null),
  ]);
  const byId = new Map<Hex, OrderView>();
  for (const v of recent) byId.set(v.covenant_id, v);
  for (const v of active) byId.set(v.covenant_id, v);
  const prev = store.snapshots();
  // A live order that is in neither list is either paged out of the recent window or gone from the
  // chain, because a re-org took its placement. Ask the indexer for it by id. Only a definite
  // "not found" counts as gone. An error leaves the stored snapshot alone.
  const gone: NotificationEvent[] = [];
  const dropped = new Set<Hex>();
  if (prev) {
    const missing = [...prev].filter(([id, snap]) => isLiveStatus(snap.status) && !byId.has(id)).slice(0, MAX_LOOKUPS);
    await Promise.all(
      missing.map(async ([id, snap]) => {
        try {
          const v = await s.indexer!.order(id, sig);
          if (v) byId.set(id, v);
          else {
            gone.push(diffVanished(snap, id, nowMs));
            dropped.add(id);
          }
        } catch {
          /* Unreachable. Try again next poll. */
        }
      }),
    );
  }
  const next = snapshotMap([...byId.values()], clock);
  const events = [...diffOrders(prev, next, nowMs), ...gone];
  // Keep what the answer did not cover, such as an older order paged out of the recent window, so
  // it is not mistaken for new if it reappears.
  if (prev) for (const [id, snap] of prev) if (!next.has(id) && !dropped.has(id)) next.set(id, snap);
  store.setSnapshots(next);
  return events;
}

async function pollPayments(s: Services, store: NotificationStore, pubkey: Hex, nowMs: number, settled: boolean, signal: AbortSignal | undefined): Promise<NotificationEvent[]> {
  const [kas, tokens] = await Promise.all([
    s.utxos.fundingFor(pubkey),
    s.indexer ? s.indexer.tokenUtxos({ owner: pubkey, spent: false, maxPages: 3 }, signal ? { signal } : {}) : Promise.resolve(null),
  ]);
  const next: IncomingPayment[] = kas.map((u) => ({ key: `${u.transactionId}:${u.index}`, amount: BigInt(u.amount) }));
  for (const u of tokens ?? []) if (u.role === 'owned' && !u.spent) next.push({ key: `${u.txid}:${u.index}`, amount: BigInt(u.amount), token: u.token });
  const prev = store.paymentKeys();
  const events = diffPayments(prev, next, nowMs, settled);
  // A token list cut at its page bound may leave out holdings seen before. They are kept, or they
  // would read as new payments once listed again.
  store.setPaymentKeys(tokens?.truncated && prev ? [...new Set([...next.map((p) => p.key), ...prev])] : next.map((p) => p.key));
  return events;
}

/**
 * Polls the orders and the incoming payments of one wallet and returns every event found. The
 * events are not stored yet, so the caller `ingest`s them. The two sources fail independently,
 * and `errors` counts the failed ones.
 */
export async function pollWallet(s: Services, store: NotificationStore, pubkey: Hex, nowMs: number, signal?: AbortSignal): Promise<{ events: NotificationEvent[]; errors: number }> {
  let errors = 0;
  const orderEvents = await pollOrders(s, store, pubkey, nowMs, signal).catch(() => (errors++, [] as NotificationEvent[]));
  const settled = orderEvents.some((e) => SETTLES.has(e.kind));
  const payEvents = await pollPayments(s, store, pubkey, nowMs, settled, signal).catch(() => (errors++, [] as NotificationEvent[]));
  return { events: [...orderEvents, ...payEvents], errors };
}

export type FetchFn = (url: string, init?: RequestInit) => Promise<Response>;

/**
 * Reads `<url>/status` of every watched invoice that is not terminal. It is a plain GET with
 * nothing of the wallet in it. It stores the new statuses and returns the events.
 */
export async function pollInvoices(store: NotificationStore, nowMs: number, fetchFn: FetchFn = (u, i) => fetch(u, i)): Promise<NotificationEvent[]> {
  const out: NotificationEvent[] = [];
  for (const w of store.invoices()) {
    if (isTerminalInvoice(w.status)) continue;
    try {
      const res = await fetchFn(`${w.url}/status`, { method: 'GET', headers: { accept: 'application/json' }, redirect: 'error', credentials: 'omit', cache: 'no-store', signal: AbortSignal.timeout(10_000) });
      if (!res.ok) continue;
      const j = (await res.json()) as { status?: unknown; reference?: unknown } | null;
      if (!j || typeof j.status !== 'string' || j.status.length > 20) continue;
      // Text from the invoice server. Control and bidirectional characters are replaced, and it is
      // cut at 80 characters.
      const reference = typeof j.reference === 'string' ? sanitizeUntrusted(j.reference, 80) : null;
      const ev = diffInvoice(w, j.status, reference, nowMs);
      if (ev) out.push(ev);
      store.updateInvoice(w.id, { status: j.status, ...(reference !== null ? { reference } : {}) });
    } catch {
      /* Unreachable or not JSON. Try again next round. */
    }
  }
  return out;
}
