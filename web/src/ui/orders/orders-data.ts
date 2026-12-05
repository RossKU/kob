// Loads "My orders". It reads the indexer's orders and strays for the wallet and the wallet's
// placement records. It also gets the node's verdict on every record the indexer does not know
// (`resolveRecord`). A fresh placement or an indexer outage therefore still shows the order. Each
// source fails on its own.
//
// The node never holds the list back. `loadOrders` answers once the indexer and the record store
// have. It uses the node's clock only if that came within CLOCK_WAIT_MS, and the record verdicts
// this session already has. The other records are looked up after it, each bounded by
// RESOLVE_TIMEOUT_MS (RETIRED_RESOLVE_TIMEOUT_MS for a retired template), and the list is handed
// over again with them (`onUpdate`). A verdict that the order is gone is kept for the session. A
// live one is kept for LIVE_CACHE_MS. A finished search that found nothing of a record under a
// retired template is also kept in browser storage for NOT_FOUND_KEEP_MS, so that record is not
// searched on every load. Such a record stays in Open orders as unknown: only the node's exhaustive
// search ('spent') ends it. "Search again" (`forgetVerdicts`) drops the kept verdicts of a record.
import { OWN_LIST_PAGES, readClock } from '../../app/env';
import type { Services } from '../../app/services';
import type { IndexerApi } from '../../data/indexer';
import type { EventView, OrderView, StrayView } from '../../data/indexer-types';
import { spkStringToAddress } from '../../data/kaspa-sdk';
import type { OrderSnapshot } from '../../kob/cancel';
import { snapshotFromRecord } from '../../kob/cancel';
import type { Clock } from '../../kob/plan-types';
import { groupPositions, type Position } from '../../kob/positions';
import { recordCodec, recordFromView, refreshFromResolved, refreshFromView, resolveRecord, type PlacementRecord, type RecordStore, type ResolvedRecord, type StorageLike } from '../../kob/records';
import type { Hex } from '../../kob/types';
import { toError } from '../kit/hooks';
import { buildEntries, recordsToResolve, type OrderEntry } from './orders-model';

export interface OrdersData {
  entries: OrderEntry[];
  /** The indexer's orders of the wallet, with all statuses. */
  views: OrderView[];
  /** Entries and exits grouped for display, from indexer views only. */
  positions: Position[];
  strays: StrayView[];
  /**
   * The maker-wide stray list could not be read. A cancel from the record path then says strays are
   * unknown instead of losing them silently.
   */
  straysError: Error | null;
  clock: Clock | null;
  /** Error of the indexer queries. Null means fine or not configured. */
  indexerError: Error | null;
  nodeError: Error | null;
  records: PlacementRecord[];
  /** Live orders known only from records resolved on the node. */
  snapshots: OrderSnapshot[];
  /** Records whose node lookup failed, so their status is unknown. */
  resolveFailures: number;
  /** The live orders were cut at ACTIVE_PAGES, so the list is incomplete. */
  activeCut?: boolean;
}

/** Runs `fn` over `items` with at most `n` in flight. Results keep their order. */
export async function pool<T, R>(items: readonly T[], n: number, fn: (x: T) => Promise<R>): Promise<R[]> {
  const out = new Array<R>(items.length);
  let next = 0;
  const worker = async () => {
    while (next < items.length) {
      const i = next++;
      out[i] = await fn(items[i]);
    }
  };
  await Promise.all(Array.from({ length: Math.min(n, items.length) }, worker));
  return out;
}

export const spkToAddressFor = (s: Pick<Services, 'sdk' | 'config'>) => (spk: string): string => spkStringToAddress(s.sdk, spk, s.config.network);

/**
 * How long one record's node lookup may take before it counts as failed. A slow node only delays
 * the background merge.
 */
export const RESOLVE_TIMEOUT_MS = 5_000;
/**
 * The same for a record under a retired template of the cancel-only table. Its search is bounded as
 * any other: one node request for its placed and last proven states, then at most 2,000 candidate
 * continuations in requests of 100, 21 requests when nothing is found (3 more for the custodies of
 * a live order). That takes longer than RESOLVE_TIMEOUT_MS over a slow node, and only a finished
 * search gives the verdict that is kept (`NotFoundVerdicts`).
 */
export const RETIRED_RESOLVE_TIMEOUT_MS = 60_000;
/**
 * How long the list waits for the node's clock before it shows without it. The clock follows with
 * the record verdicts.
 */
export const CLOCK_WAIT_MS = 800;
/**
 * How long a verdict that a record's order is live is reused. A gone order's verdict is kept for
 * the session.
 */
export const LIVE_CACHE_MS = 15_000;

const within = <T>(p: Promise<T>, ms: number): Promise<T | null> =>
  new Promise((resolve) => {
    const timer = setTimeout(() => resolve(null), ms);
    p.then(
      (v) => (clearTimeout(timer), resolve(v)),
      () => (clearTimeout(timer), resolve(null)),
    );
  });

/** How long the node lookup of one record may take (RESOLVE_TIMEOUT_MS or RETIRED_RESOLVE_TIMEOUT_MS). */
export function resolveTimeoutOf(kob: Services['kob'], r: PlacementRecord): number {
  try {
    return recordCodec(kob, r)?.retired ? RETIRED_RESOLVE_TIMEOUT_MS : RESOLVE_TIMEOUT_MS;
  } catch {
    return RESOLVE_TIMEOUT_MS;
  }
}

/**
 * Resolves records on the node, 4 at a time and each within RESOLVE_TIMEOUT_MS. A failed or
 * timed-out lookup yields `null` for that record.
 */
export async function resolveRecords(s: Pick<Services, 'kob' | 'node' | 'sdk' | 'config'>, records: readonly PlacementRecord[], spkToAddress?: (spk: string) => string): Promise<Map<Hex, ResolvedRecord | null>> {
  const spk = spkToAddress ?? spkToAddressFor(s);
  const results = await pool(records, 4, (r) => within(resolveRecord(s.kob, s.node, r, spk), resolveTimeoutOf(s.kob, r)));
  return new Map(records.map((r, i) => [r.covenantId, results[i]]));
}

/**
 * The verdicts of this session for one node, by covenant id and the record's state. A record that
 * learns a new state is looked up again. A gone order's verdict is kept for the session and a live
 * one's for LIVE_CACHE_MS, but not past a cancel sent since. A failed lookup is not kept.
 */
type Verdicts = Map<string, { res: ResolvedRecord; at: number }>;
const sessions = new WeakMap<object, Verdicts>();
const verdictsOf = (node: object): Verdicts => {
  let v = sessions.get(node);
  if (!v) sessions.set(node, (v = new Map()));
  return v;
};
const verdictKey = (r: PlacementRecord): string => `${r.covenantId}:${r.state}`;
const cachedVerdict = (verdicts: Verdicts, r: PlacementRecord, now: number): ResolvedRecord | null => {
  const v = verdicts.get(verdictKey(r));
  if (!v) return null;
  if (v.res.status === 'live' && now - v.at > LIVE_CACHE_MS) return null;
  // a live verdict from before the record's cancel was sent is out of date (atUnix is whole seconds)
  if (v.res.status === 'live' && r.cancelling && v.at < (Number(r.cancelling.atUnix) + 1) * 1000) return null;
  return v.res;
};

export interface LoadOrdersOptions {
  signal?: AbortSignal;
  /**
   * Called with the list again once the record verdicts the first answer did not have came from the
   * node, and its clock if it was late. It is not called when there was nothing to add. Without it
   * `loadOrders` waits for them, as tests and callers that need the node's view do.
   */
  onUpdate?(data: OrdersData): void;
  /**
   * Script public key to address, for tests. The default is the SDK's, for the configured network.
   */
  spkToAddress?: (spk: string) => string;
  /**
   * Where the kept verdicts of retired records live (`NotFoundVerdicts`). The default is this
   * browser's localStorage. Null keeps none.
   */
  verdictStorage?: StorageLike | null;
}

/** How long a kept verdict of a retired record stands before the record is searched again. */
export const NOT_FOUND_KEEP_MS = 24 * 3600 * 1000;

/**
 * Finished node searches that found nothing of a record under a retired template of the cancel-only
 * table, kept in browser storage so that such a record is not searched on every load. The verdict
 * proves nothing: the record stays 'unknown' (in Open orders, with "Search again").
 *
 * One entry per order under `kob.notfound.v1:<network>:<covenant id>` holds the record's placed
 * state and last proven state it was searched from, and when. It applies only while the record
 * still has both, and for NOT_FOUND_KEEP_MS. A record that changed, an expired entry and `forget`
 * drop it, and the record is searched again. Every storage access is guarded, and without storage
 * nothing is kept.
 */
export class NotFoundVerdicts {
  constructor(private storage: StorageLike | null, private network: string, private now: () => number = Date.now) {}
  /** Drops the kept verdict of this order. */
  forget(covenantId: Hex): void {
    try {
      this.storage?.removeItem(this.keyOf(covenantId));
    } catch {
      /* Nothing kept then. */
    }
  }
  keyOf(covenantId: Hex): string {
    return `kob.notfound.v1:${this.network}:${covenantId}`;
  }
  /** The kept verdict of this record, or null. A verdict of another state of the record is dropped. */
  get(r: PlacementRecord): ResolvedRecord | null {
    if (!this.storage) return null;
    const key = this.keyOf(r.covenantId);
    try {
      const raw = this.storage.getItem(key);
      if (raw === null) return null;
      const v: unknown = JSON.parse(raw);
      const o = (typeof v === 'object' && v !== null ? v : {}) as Record<string, unknown>;
      const at = typeof o.at === 'number' && Number.isFinite(o.at) ? o.at : null;
      const fresh = at !== null && this.now() - at >= 0 && this.now() - at < NOT_FOUND_KEEP_MS;
      if (!fresh || o.state !== r.state || o.last !== (r.last?.state ?? null) || typeof o.retired !== 'string' || !/^[0-9a-f]{64}$/.test(o.retired)) {
        this.storage.removeItem(key);
        return null;
      }
      const checked = typeof o.checked === 'number' && Number.isInteger(o.checked) && o.checked >= 0 ? o.checked : 0;
      return { status: 'unknown', covenantId: r.covenantId, order: null, custody: null, strays: [], stateChanged: false, checked, retired: o.retired };
    } catch {
      return null;
    }
  }
  /** Keeps a finished search's verdict when it found nothing of a retired record. Anything else is not kept. */
  put(r: PlacementRecord, res: ResolvedRecord): void {
    if (!this.storage || res.status !== 'unknown' || !res.retired || res.covenantId !== r.covenantId) return;
    try {
      this.storage.setItem(this.keyOf(r.covenantId), JSON.stringify({ state: r.state, last: r.last?.state ?? null, retired: res.retired, checked: res.checked, at: this.now() }));
    } catch {
      /* Quota or blocked storage: the verdict is kept for the session only. */
    }
  }
}

/**
 * "Search again" of one record: drops its verdict of this session and its kept one, so the next
 * load asks the node again.
 */
export function forgetVerdicts(s: Pick<Services, 'node' | 'config'>, r: Pick<PlacementRecord, 'covenantId'>, storage: StorageLike | null = browserStorage()): void {
  const v = verdictsOf(s.node);
  for (const k of [...v.keys()]) if (k.startsWith(`${r.covenantId}:`)) v.delete(k);
  new NotFoundVerdicts(storage, s.config.network).forget(r.covenantId);
}

/**
 * "Search again" of one record: its kept verdicts go; the indexer's single-order view is read
 * first, and a proven state it shows becomes the record's last one (`refreshFromView`), where the
 * node search starts; then the node is asked (RESOLVE_TIMEOUT_MS or RETIRED_RESOLVE_TIMEOUT_MS). The
 * answer is this session's verdict, so the list's next load uses it. Null when the node did not
 * answer in time.
 */
export async function searchAgain(
  s: Pick<Services, 'kob' | 'node' | 'sdk' | 'config' | 'indexer'>, store: RecordStore, record: PlacementRecord,
  o: { spkToAddress?: (spk: string) => string; storage?: StorageLike | null } = {},
): Promise<ResolvedRecord | null> {
  const storage = o.storage === undefined ? browserStorage() : o.storage;
  forgetVerdicts(s, record, storage);
  let rec = record;
  if (s.indexer) {
    try {
      const v = await s.indexer.order(record.covenantId);
      if (v) rec = refreshFromView(s.kob, rec, v);
      if (rec !== record) await store.put(rec);
    } catch {
      /* the node search alone then */
    }
  }
  const res = (await resolveRecords(s, [rec], o.spkToAddress)).get(rec.covenantId) ?? null;
  if (!res) return null;
  verdictsOf(s.node).set(verdictKey(rec), { res, at: Date.now() });
  const kept = new NotFoundVerdicts(storage, s.config.network);
  if (res.status === 'unknown') kept.put(rec, res);
  return res;
}

function browserStorage(): StorageLike | null {
  try {
    return typeof localStorage === 'undefined' ? null : localStorage;
  } catch {
    return null;
  }
}

/**
 * Pages of the unfiltered order history, newest first, loaded next to every live order. It is
 * enough for "done" rows and bounded.
 */
export const HISTORY_PAGES = 5;
/**
 * Pages of 200 of the wallet's live orders: 10,000, as many as the ticket reads of one token
 * (app/env.ts OWN_LIST_PAGES). A list cut there is shown as incomplete.
 */
export const ACTIVE_PAGES = OWN_LIST_PAGES;
/**
 * A cancel whose order is still seen at the outpoint it spent this long after submission did not
 * happen, because it was rejected or reorged. A cancel not proven final by then is un-marked, so
 * its order shows again instead of staying hidden.
 */
export const CANCEL_PENDING_SECONDS = 3600n;

/**
 * Every live order of the maker (`status=active`, up to ACTIVE_PAGES) plus a bounded window of
 * recent history, merged with the active answer winning. The indexer pages newest first, and the
 * oldest live order of a busy repeat, its entry, must not fall off the list. `truncated` is set
 * when the live orders were cut.
 */
export async function loadMakerOrders(indexer: Pick<IndexerApi, 'allOrders'>, maker: Hex, sig: { signal?: AbortSignal }): Promise<OrderView[] & { truncated?: true }> {
  const [active, recent] = await Promise.all([
    indexer.allOrders({ maker, status: 'active', limit: 200 }, { ...sig, maxPages: ACTIVE_PAGES }),
    indexer.allOrders({ maker, limit: 200 }, { ...sig, maxPages: HISTORY_PAGES }),
  ]);
  const byId = new Map<Hex, OrderView>();
  for (const v of recent) byId.set(v.covenant_id, v);
  for (const v of active) byId.set(v.covenant_id, v);
  const all: OrderView[] & { truncated?: true } = [...byId.values()];
  if (active.truncated) all.truncated = true;
  return all;
}

const TERMINAL_VIEW = new Set(['filled', 'cancelled', 'refunded', 'killed', 'closed']);
const isLiveView = (v: OrderView): boolean => v.status === 'open' || v.status === 'partial';

/**
 * Keeps the record store current. Every own live order the indexer proves gets a record. If-done
 * exits have none, because their entry's fill creates them. Every record learns the last proven
 * state. A record marked `cancelling` is dropped once that is final, meaning the order is terminal
 * or spent. It is un-marked when the order lives on at another outpoint, because a fill won the
 * race, or when nothing proves the cancel final CANCEL_PENDING_SECONDS after it was sent. Returns the records as they are now. Store failures are
 * ignored, because the store is a convenience.
 */
export async function syncRecords(
  s: Pick<Services, 'kob' | 'config'>,
  pubkey: Hex,
  store: RecordStore,
  records: readonly PlacementRecord[],
  views: readonly OrderView[],
  resolved: ReadonlyMap<Hex, ResolvedRecord>,
  nowUnix: bigint | null,
): Promise<PlacementRecord[]> {
  const byId = new Map(records.map((r) => [r.covenantId, r]));
  const viewById = new Map(views.map((v) => [v.covenant_id, v]));
  const write = async (r: PlacementRecord) => {
    byId.set(r.covenantId, r);
    try {
      await store.put(r);
    } catch {
      /* Memory copy only. */
    }
  };
  const drop = async (id: Hex) => {
    byId.delete(id);
    try {
      await store.remove(id);
    } catch {
      /* Ignore. */
    }
  };
  for (const v of views) {
    if (!isLiveView(v) || byId.has(v.covenant_id)) continue;
    const r = recordFromView(s.kob, v, pubkey, s.config.network);
    if (r) await write(r);
  }
  for (const rec of [...byId.values()]) {
    const v = viewById.get(rec.covenantId);
    const res = resolved.get(rec.covenantId);
    let next = rec;
    if (rec.cancelling) {
      const c = rec.cancelling;
      const where = v && v.state_known && v.current ? `${v.current.txid}:${v.current.index}` : res?.status === 'live' && res.order ? `${res.order.transactionId}:${res.order.index}` : null;
      const gone = (!!v && TERMINAL_VIEW.has(v.status)) || (!v && res?.status === 'spent');
      const stale = nowUnix !== null && nowUnix >= BigInt(c.atUnix) + CANCEL_PENDING_SECONDS;
      // Only a final answer drops it: a terminal indexer view, or the node's 'spent'. A lookup that
      // failed or answered 'unknown' proves nothing, however old the mark.
      if (gone) {
        await drop(rec.covenantId);
        continue;
      }
      // The order lives on, or nothing says it is gone. Either a fill won the race, leaving another
      // outpoint, or the cancel is still not final long after: the order shows again, with its
      // status as the sources give it, and its Cancel.
      if ((where !== null && where !== c.spends) || stale) next = { ...next, cancelling: null };
    }
    if (v && isLiveView(v)) next = refreshFromView(s.kob, next, v);
    if (res && (!v || !v.state_known)) next = refreshFromResolved(s.kob, next, res);
    if (next !== rec) await write(next);
  }
  return [...byId.values()];
}

export async function loadOrders(s: Services, pubkey: Hex, store: RecordStore, o: LoadOrdersOptions = {}): Promise<OrdersData> {
  const signal = o.signal;
  const sig = signal ? { signal } : {};
  let indexerError: Error | null = null;
  let nodeError: Error | null = null;
  let straysError: Error | null = null;

  const clockP: Promise<Clock | null> = readClock(s).catch((e) => ((nodeError = toError(e)), null));
  const viewsP: Promise<OrderView[] & { truncated?: true }> = s.indexer
    ? loadMakerOrders(s.indexer, pubkey, sig).catch((e) => ((indexerError = toError(e)), [] as OrderView[]))
    : Promise.resolve([]);
  const straysP: Promise<StrayView[]> = s.indexer
    ? s.indexer.strays({ maker: pubkey, limit: 500 }, sig).catch((e) => ((straysError = toError(e)), [] as StrayView[]))
    : Promise.resolve([]);
  const recordsP = store.list();
  const background = !!o.onUpdate;
  // The node's clock is not waited for long when the list may follow later.
  const [clock0, views, strays, stored] = await Promise.all([background ? within(clockP, CLOCK_WAIT_MS) : clockP, viewsP, straysP, recordsP]);

  // Records the indexer does not list, or lists live without a proven state. Ask the node what
  // became of them, as for fresh placements and an indexer that is down.
  const unknown = recordsToResolve(views, stored);
  const at = Date.now();
  const verdicts = verdictsOf(s.node);
  const kept = new NotFoundVerdicts(o.verdictStorage === undefined ? browserStorage() : o.verdictStorage, s.config.network);
  const known = new Map<Hex, ResolvedRecord>();
  const pending: PlacementRecord[] = [];
  // A record the indexer now settles needs no kept verdict.
  const searched = new Set(unknown.map((r) => r.covenantId));
  for (const r of stored) if (!searched.has(r.covenantId) && recordCodec(s.kob, r)?.retired) kept.forget(r.covenantId);
  for (const r of unknown) {
    const v = cachedVerdict(verdicts, r, at) ?? kept.get(r);
    if (v) known.set(r.covenantId, v);
    else pending.push(r);
  }

  const assemble = async (resolved: ReadonlyMap<Hex, ResolvedRecord>, failures: number, clock: Clock | null, base: readonly PlacementRecord[]): Promise<OrdersData> => {
    const err = failures > 0 && pending.length === failures && !nodeError ? new Error('the node could not resolve the placement records') : nodeError;
    const records = await syncRecords(s, pubkey, store, base, views, resolved, clock ? clock.unixSeconds : null);
    const snapshots: OrderSnapshot[] = [];
    for (const r of resolved.values()) {
      if (r.status !== 'live') continue;
      try {
        snapshots.push(snapshotFromRecord(r));
      } catch {
        /* Not spendable after all. */
      }
    }
    return {
      entries: buildEntries(views, records, resolved), views, positions: groupPositions(views), strays, straysError, clock, indexerError, nodeError: err, records, snapshots, resolveFailures: failures, activeCut: views.truncated === true,
    };
  };
  const lookUp = async (): Promise<{ resolved: Map<Hex, ResolvedRecord>; failures: number }> => {
    const resolved = new Map(known);
    let failures = 0;
    const found = pending.length ? await resolveRecords(s, pending, o.spkToAddress) : new Map<Hex, ResolvedRecord | null>();
    const now = Date.now();
    for (const r of pending) {
      const res = found.get(r.covenantId) ?? null;
      if (!res) {
        failures++;
        continue;
      }
      resolved.set(r.covenantId, res);
      verdicts.set(verdictKey(r), { res, at: now });
      if (res.status === 'unknown') kept.put(r, res);
      else kept.forget(r.covenantId);
    }
    return { resolved, failures };
  };

  if (!background) {
    const { resolved, failures } = await lookUp();
    return assemble(resolved, failures, clock0, stored);
  }
  // The list now, from the indexer, the records and the verdicts on hand. The node's answers
  // follow.
  const first = await assemble(known, 0, clock0, stored);
  if (pending.length || !clock0) {
    void (async () => {
      const [{ resolved, failures }, clock] = await Promise.all([lookUp(), clock0 ? Promise.resolve(clock0) : clockP]);
      if (signal?.aborted) return;
      const next = await assemble(resolved, failures, clock, first.records);
      if (!signal?.aborted) o.onUpdate!(next);
    })().catch(() => undefined);
  }
  return first;
}

/**
 * Every event of one order (`/v1/orders/{id}/events`), following the cursor for at most 10 pages of
 * 100. An unknown order has none.
 */
export async function loadOrderEvents(indexer: Pick<IndexerApi, 'orderEvents'>, id: Hex, signal?: AbortSignal): Promise<EventView[]> {
  const out: EventView[] = [];
  let after: string | undefined;
  for (let page = 0; page < 10; page++) {
    const r = await indexer.orderEvents(id, { limit: 100, ...(after !== undefined ? { after } : {}) }, signal ? { signal } : {});
    if (!r) break;
    out.push(...r.items);
    if (!r.next_cursor || r.items.length === 0) break;
    after = r.next_cursor;
  }
  return out;
}
