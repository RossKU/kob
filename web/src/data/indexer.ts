// Client of the KOB indexer read API (crates/kobd, `/v1`). It has typed REST access
// (`HttpIndexer`) and the WebSocket feed (`IndexerFeed`, `/v1/ws`).
//
// The indexer is a convenience and an aggregator, never an authority for anything the wallet
// signs. The pre-sign screen re-derives everything from the transaction itself. So every failure
// here is a typed, recoverable error.
//
// Conventions of the API:
// - JSON with snake_case keys. Ids and keys are lower-case hex.
// - Sompi are decimal strings (`sompi()` turns one into a bigint).
// - Errors are `{"error":{"code","message"}}`.
// - Rate limiting is a 429 and a busy database a 503, both with Retry-After. Too many reads in
//   flight from one client is a 503 `overloaded`, also with Retry-After.
import type {
  BookView, EventView, HealthView, IndexerTokenView, OrderView, Page, StrayView, TokenEventView, TokenUtxoView, WsFrame,
  FillNoticeView, BookNotice, OrderNotice, ReorgNotice, HealthCursorNotice, HealthTickNotice,
  ActivityStatsView, CandleInterval, CandlesView, DepthView, QuotesView, StatsView, TradesView, PairBookView, PairCandlesView, PairFillsView, PairSummaryView,
} from './indexer-types';
import { recordAnchor } from '../kob/chain-present';
import { adaptPairCandles, adaptPairFills, adaptPairSummaries, sanitizePairBook } from './pair-api';
import type { Hex, ProofTx } from '../kob/types';
import { dropZeroDepthLevels, dropEmptyRows } from './book-view';
import { plainUntrusted } from '../kob/registry';
import { BYPASS_PARAM, bypassValue, isLiveRoute, recentOwnAction } from './fresh';
import { adaptKasUsd, type KasUsdQuote } from './kas-price';
import { recordRead } from './poll-backoff';

/**
 * The largest indexer response body read, in bytes. A longer one is refused, not parsed. It is the
 * default of `HttpIndexerOptions.maxBodyBytes`.
 */
export const MAX_INDEXER_BODY_BYTES = 8 * 1024 * 1024;

class BodyTooLarge extends Error {}

/**
 * The body as text. One longer than `max` bytes is refused with BodyTooLarge, by Content-Length up
 * front, else while it streams.
 */
async function readCapped(res: Response, max: number): Promise<string> {
  const declared = Number(res.headers.get('content-length') ?? NaN);
  if (Number.isFinite(declared) && declared > max) {
    await res.body?.cancel().catch(() => undefined);
    throw new BodyTooLarge();
  }
  const reader = res.body?.getReader();
  if (!reader) {
    const text = await res.text();
    if (new TextEncoder().encode(text).length > max) throw new BodyTooLarge();
    return text;
  }
  const chunks: Uint8Array[] = [];
  let total = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    total += value.byteLength;
    if (total > max) {
      await reader.cancel().catch(() => undefined);
      throw new BodyTooLarge();
    }
    chunks.push(value);
  }
  const all = new Uint8Array(total);
  let at = 0;
  for (const c of chunks) {
    all.set(c, at);
    at += c.byteLength;
  }
  return new TextDecoder().decode(all);
}

// --- Errors and helpers ---

/** What kind of failure an `IndexerError` is. */
export type IndexerErrorKind = 'http' | 'network' | 'timeout' | 'aborted' | 'parse' | 'bad-request';

/** Every failure of an indexer read. */
export class IndexerError extends Error {
  readonly kind: IndexerErrorKind;
  /** The HTTP status, 0 when there was no response. */
  readonly status: number;
  /**
   * The API's error code (`not_found`, `rate_limited`, `db_busy`, ...), or a synthetic one
   * (`network`, `timeout`, `aborted`, ...).
   */
  readonly code: string;
  readonly retryAfterSec?: number;
  constructor(kind: IndexerErrorKind, status: number, code: string, message: string, retryAfterSec?: number) {
    super(message);
    this.name = 'IndexerError';
    this.kind = kind;
    this.status = status;
    this.code = code;
    this.retryAfterSec = retryAfterSec;
  }
  /**
   * Whether the request is worth retrying later, after a rate limit, a busy or overloaded server, a
   * timeout or a network failure. A request the server refused is not.
   */
  get transient(): boolean {
    return this.kind === 'network' || this.kind === 'timeout' || this.status === 429 || this.status === 503 || this.status === 504 || this.status >= 500;
  }
}

/**
 * Turns a sompi decimal string into a bigint. It throws on anything but an unsigned decimal
 * integer, and never coerces through `number`.
 */
export function sompi(v: string | number | bigint): bigint {
  if (typeof v === 'bigint') return v;
  if (typeof v === 'number') {
    if (!Number.isSafeInteger(v) || v < 0) throw new RangeError(`not a safe non-negative integer: ${v}`);
    return BigInt(v);
  }
  if (!/^\d+$/.test(v)) throw new RangeError(`not a decimal integer: ${String(v).slice(0, 24)}`);
  return BigInt(v);
}

/** `sompi` that passes null and undefined through as null. */
export const sompiOrNull = (v: string | number | bigint | null | undefined): bigint | null => (v === null || v === undefined ? null : sompi(v));

const HASH = /^[0-9a-f]{64}$/i;
function assertHash(what: string, v: string): string {
  if (!HASH.test(v)) throw new IndexerError('bad-request', 0, 'bad_request', `${what} must be 32 bytes of hex`);
  return v.toLowerCase();
}
function assertHex(what: string, v: string): string {
  if (!/^[0-9a-f]+$/i.test(v) || v.length % 2) throw new IndexerError('bad-request', 0, 'bad_request', `${what} must be hex`);
  return v.toLowerCase();
}

/**
 * An order list of `allOrders`. `truncated`: it stopped at its page bound with more pages left
 * (finding R7C2b-2).
 */
export type OrderList = OrderView[] & { truncated?: boolean };

/** The list, or null when it was cut: for a check that needs every order, a cut list is not read. */
export const incompleteAsNull = (l: OrderList): OrderView[] | null => (l.truncated ? null : l);

// --- REST client ---

/** Options of one indexer read. */
export interface RequestOptions {
  signal?: AbortSignal;
  /** Overrides the client's default timeout, in ms. */
  timeoutMs?: number;
  /**
   * The read's priority, in the page's in-flight queue and as the browser's fetch priority. `high`
   * is for the reads the order ticket and the checks before a signature make (app/env.ts,
   * app/book-verify.ts, the holdings check). `low` is for what only decorates the page, such as
   * the chart, stats, depth and tape. A waiting `high` read gets the next free place, then the
   * unmarked ones, then `low`. A read already in flight is never interrupted for it.
   */
  priority?: 'high' | 'low' | 'auto';
  /**
   * Reads past any cache between the app and the indexer, by adding the bypass parameter `_nc`. A
   * CDN keeps a live read for a second or more. Left out, a live route is read this way for a
   * while after the user's own action (data/fresh.ts), so what the action changed shows at once.
   */
  fresh?: boolean;
}

/** The filters of `GET /v1/orders`. */
export interface OrdersQuery {
  maker?: Hex;
  token?: Hex;
  status?: string;
  limit?: number;
  cursor?: string;
}
/** The filters of `GET /v1/fills`. */
export interface FillsQuery {
  /**
   * Only the fills whose transaction this key funded: a public key in hex or a P2PK address. An
   * older indexer ignores it and answers the unfiltered list (see ui/orders/take-history.ts).
   */
  payer?: string;
  token?: Hex;
  side?: 'ask' | 'bid' | 'sell' | 'buy' | 1 | 2;
  limit?: number;
  /**
   * The previous page's `next_cursor`, passed back unchanged (with `payer` it is `<block_seq>:<id>`;
   * never built from an item's id).
   */
  before?: string;
}
/** The filters of `GET /v1/token-utxos`. */
export interface TokenUtxosQuery {
  /**
   * The x-only public key of the owner, or an order covenant id for its custody and strays.
   * Absent, every holder of `token` is listed. The indexer needs one of the two.
   */
  owner?: Hex;
  token?: Hex;
  spent?: boolean;
  limit?: number;
  /** Follow `next_cursor` up to this many pages (default 10). */
  maxPages?: number;
}

/** What `tokenUtxos` lists. `truncated` is set when it stopped at `maxPages` with more to read. */
export type TokenUtxoList = TokenUtxoView[] & { truncated?: true };

/** The paging of `GET /v1/trades/{token}` and of the pair fills. */
export interface TradesQuery {
  limit?: number;
  /** A trade id, exclusive, for paging backwards. */
  before?: number | string;
}
/** The range of a candle read. */
export interface CandlesQuery {
  interval: CandleInterval;
  /** Unix ms, inclusive. */
  from?: number;
  /** Unix ms, exclusive. */
  to?: number;
  limit?: number;
}

export const CANDLE_INTERVALS: readonly CandleInterval[] = ['1m', '5m', '1h', '1d'];

const count = (v: unknown): number | null => (typeof v === 'number' && Number.isSafeInteger(v) && v >= 0 ? v : null);
const sompiOf = (v: unknown): string | null => (typeof v === 'string' && /^\d+$/.test(v) ? v : null);

/** A signed sompi decimal string. An executor's income and net can be negative ("-1500"). */
const signedSompiOf = (v: unknown): string | null => (typeof v === 'string' && /^-?\d+$/.test(v) ? v : null);

/**
 * The activity totals as the summary reads them. A field of another shape is null, shown as a
 * dash. Without `orders` or `kas_locked` the answer is not this route's.
 */
function adaptActivity(r: Record<string, unknown>): ActivityStatsView | null {
  const orders = count(r.orders);
  const locked = sompiOf(r.kas_locked);
  if (orders === null || locked === null) return null;
  return {
    since: count(r.since),
    ts: count(r.ts),
    orders,
    traders: count(r.traders),
    executors: count(r.executors),
    fees_paid: sompiOf(r.fees_paid),
    tips_paid: sompiOf(r.tips_paid),
    executor_income: signedSompiOf(r.executor_income),
    executor_income_txs: count(r.executor_income_txs),
    executor_income_unknown_txs: count(r.executor_income_unknown_txs),
    executor_income_own_trade_txs: count(r.executor_income_own_trade_txs),
    miner_fees: sompiOf(r.miner_fees),
    miner_fee_txs: count(r.miner_fee_txs),
    miner_fee_unknown_txs: count(r.miner_fee_unknown_txs),
    executor_net: signedSompiOf(r.executor_net),
    executor_net_txs: count(r.executor_net_txs),
    kas_locked: locked,
  };
}

/**
 * HTTP answers that mean "this indexer does not serve that route", as from an older build. The
 * market-data readers resolve to null on them.
 */
const isUnsupported = (e: unknown): boolean => e instanceof IndexerError && (e.status === 404 || e.status === 405 || e.status === 501);

/** The most transaction ids one `GET /v1/txs?ids=` asks for. */
export const MAX_TXS_BATCH = 64;

/**
 * The answer of `GET /v1/txs?ids=`: the kept transactions and why each other id is missing, both
 * keyed by the lower-case id. A transaction is the index's word until its id is recomputed.
 */
export interface TxsBatchView {
  txs: Record<Hex, ProofTx>;
  /** `not_found`, `not_kept`, `spent`, or `deferred` (kept, past this answer's size: ask again). */
  missing: Record<Hex, { code: string; message: string }>;
}

/** The indexer reads the app uses. */
export interface IndexerApi {
  health(o?: RequestOptions): Promise<HealthView>;
  /**
   * `GET /v1/txs?ids=`: the transactions that created outputs the index tracks, for 1 to
   * `MAX_TXS_BATCH` distinct ids. An index that does not serve the route has no such method, or
   * throws.
   */
  txs?(ids: readonly Hex[], o?: RequestOptions): Promise<TxsBatchView>;
  /** The token list; `truncated` is set on the array when kobd cut it. */
  tokens(o?: RequestOptions): Promise<IndexerTokenView[] & { truncated?: true }>;
  /**
   * `GET /v1/tokens/{id}/declaration`: the token's KCC-23 launch proof (`kob-kcc23-proof/1`), or
   * null when the indexer holds none or does not serve the route. It is never trusted as it is.
   * The caller verifies it against the covenant id (data/token-declarations.ts).
   */
  declaration?(covenantId: Hex, o?: RequestOptions): Promise<unknown | null>;
  book(token: Hex, q?: { depth?: number; aggregate?: boolean }, o?: RequestOptions): Promise<BookView>;
  /**
   * Null when the indexer does not know the covenant id, or not yet, because a fresh placement
   * needs a few seconds.
   */
  order(id: Hex, o?: RequestOptions): Promise<OrderView | null>;
  /** The base URL it reads (absent from a test double or a source that has none). */
  readonly origin?: string;
  orders(q?: OrdersQuery, o?: RequestOptions): Promise<Page<OrderView>>;
  /**
   * Follows `next_cursor` until exhausted or `maxPages` (default 20). A page may be short or empty
   * and still carry a cursor (a status read scans a bounded stretch of the store per page), so only
   * a missing cursor ends the list. Stopped at `maxPages` with a cursor left, the list is marked
   * `truncated`: a check that needs every order treats it as not read (`incompleteAsNull`).
   */
  allOrders(q?: Omit<OrdersQuery, 'cursor'>, o?: RequestOptions & { maxPages?: number }): Promise<OrderList>;
  orderEvents(id: Hex, q?: { after?: number | string; limit?: number }, o?: RequestOptions): Promise<Page<EventView> | null>;
  fills(q?: FillsQuery, o?: RequestOptions): Promise<Page<EventView>>;
  strays(q?: { maker?: Hex; limit?: number }, o?: RequestOptions): Promise<StrayView[]>;
  tokenEvents(q?: { token?: Hex; limit?: number }, o?: RequestOptions): Promise<TokenEventView[]>;
  /**
   * `GET /v1/token-utxos?owner=&token=&spent=`, the proven token holdings of either family with
   * their decoded state. It follows `next_cursor`. An indexer without the endpoint (404, 501 or
   * 405) resolves to `null`, never an error toast, and callers fall back to the local token
   * tracker. The indexer cannot list issuance (genesis) outputs and may list a holding the chain
   * has since spent, so callers verify every UTXO on the node. A list cut at `maxPages`, with a
   * cursor still set, carries `truncated: true`: more may exist.
   */
  tokenUtxos(q: TokenUtxosQuery, o?: RequestOptions): Promise<TokenUtxoList | null>;
  /**
   * `GET /v1/creator-locks?key=`: the covenant ids of the tokens whose declaration locks a share
   * for `key`. It is a hint only. The caller loads and verifies each declaration itself
   * (data/token-declarations.ts). Null on an indexer without the route.
   */
  creatorLocks?(key: Hex, o?: RequestOptions): Promise<{ covenant_id: Hex }[] | null>;
  /**
   * Market data, `GET /v1/trades|candles|stats|depth/{token}`. Each resolves to `null` when the
   * indexer answers 404, 405 or 501, for a missing route or a token it does not know. The views
   * then show "no data" and fall back where they can, trades to `/v1/fills` and depth to the book.
   */
  trades(token: Hex, q?: TradesQuery, o?: RequestOptions): Promise<TradesView | null>;
  candles(token: Hex, q: CandlesQuery, o?: RequestOptions): Promise<CandlesView | null>;
  /**
   * `GET /v1/quotes/{token}`, the chart's mid line. Null on an indexer without the route. It is
   * optional, because other sources have no quotes.
   */
  quotes?(token: Hex, q: CandlesQuery, o?: RequestOptions): Promise<QuotesView | null>;
  stats(token: Hex, o?: RequestOptions): Promise<StatsView | null>;
  depth(token: Hex, q?: { levels?: number }, o?: RequestOptions): Promise<DepthView | null>;
  /**
   * `GET /v1/stats?since=<unix ms>`: the store's activity totals, all time without `since`. They
   * are the orders placed, the traders, what the executors earned and paid the miners, and the KAS
   * locked. It resolves to `null` on an indexer without the route (404, 405 or 501) or an answer
   * of another shape, and the Activity summary keeps its dash.
   */
  activity(q?: { since?: number }, o?: RequestOptions): Promise<ActivityStatsView | null>;
  /**
   * Token/token pairs (docs/ops/indexer.md 5.4), oriented with base A and quote B.
   * - `GET /v1/pairs/{base}/{quote}/book?depth=`: levels of source `direct` (resting KobPair
   *   orders), `entry` (KobIfdPair entries at their limit) and `route` (quotes implied through the
   *   two KAS books). Prices are quote base units per base base unit.
   * - `GET /v1/pairs?token=`: the pairs with live pair orders.
   * - `/candles`: derived from the two KAS series, because a pair fill never makes a price.
   * - `/fills`: pair-order fills, volume only, with `volume_24h`.
   * Each resolves to `null` when the indexer does not serve the route (404, 405 or 501). The pair
   * view then says "unavailable" and still lets the user place orders. Malformed rows are dropped
   * (data/pair-api.ts).
   */
  pairBook(base: Hex, quote: Hex, q?: { depth?: number }, o?: RequestOptions): Promise<PairBookView | null>;
  /**
   * The live orders of the pair A/B (kobd `GET /v1/pairs/{base}/{quote}/orders`, newest first),
   * paged up to `maxPages`; `truncated` when more remain. Null when the indexer has no such route.
   */
  allPairOrders(base: Hex, quote: Hex, o?: RequestOptions & { maxPages?: number }): Promise<OrderList | null>;
  pairs(token?: Hex, o?: RequestOptions): Promise<PairSummaryView[] | null>;
  pairCandles(base: Hex, quote: Hex, q: CandlesQuery, o?: RequestOptions): Promise<PairCandlesView | null>;
  pairFills(base: Hex, quote: Hex, q?: TradesQuery, o?: RequestOptions): Promise<PairFillsView | null>;
  /**
   * `GET /v1/price/kas-usd` (data/kas-price.ts): the KAS price in USD the indexer fetched, with
   * its time and source. It resolves to `null` when the indexer does not serve the route (404,
   * 405 or 501), as for an older build or one with `usd_price` off, or answers another shape. The
   * USD display is then unavailable, and the app shows KAS. A 503 (no price yet) and a network
   * error are errors. An `IndexerApi` without this method is also unavailable.
   */
  kasUsd?(o?: RequestOptions): Promise<KasUsdQuote | null>;
}

/** Options of `HttpIndexer`. */
export interface HttpIndexerOptions {
  /** The base URL, such as `https://kob.example`. A trailing slash is not needed. */
  baseUrl: string;
  fetch?: typeof fetch;
  /** The default per-request timeout in ms (default 10 s). */
  timeoutMs?: number;
  /** Retries after a 429, or a 503 with Retry-After (default 2). A 503 `overloaded` has its own `OVERLOADED_RETRIES`. */
  maxRetries?: number;
  /** The upper bound of one backoff wait in ms (default 10 s). */
  maxBackoffMs?: number;
  sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
  /** How long a "token-utxos is unsupported" answer is remembered, in ms (default 5 min). */
  unsupportedTtlMs?: number;
  now?: () => number;
  /** The largest response body read, in bytes (default `MAX_INDEXER_BODY_BYTES`). */
  maxBodyBytes?: number;
  /** A number in [0, 1), for the jitter of the `overloaded` retry (default `Math.random`). */
  random?: () => number;
}

/**
 * The most reads one page has in flight to one indexer. kobd admits 8 per client and answers the
 * rest `503 overloaded`, and a page burst is 12-20 reads. The rest wait here, in order within
 * their priority (`RequestOptions.priority`).
 */
export const INDEXER_MAX_IN_FLIGHT = 6;
/**
 * The same over `http:`, which a browser speaks only as HTTP/1.1, with about six sockets per host:
 * one stays free for the health probe, which skips this queue but not the browser's.
 * Over `https:` the protocol is not known to the page; it is HTTP/2 behind the public CDN.
 */
export const INDEXER_MAX_IN_FLIGHT_HTTP1 = 5;
/** Retries of a `503 overloaded`, apart from the other retries. */
export const OVERLOADED_RETRIES = 3;

const cancelled = () => new IndexerError('aborted', 0, 'aborted', 'The request was cancelled.');

/**
 * A limit of requests in flight, with one FIFO per priority: `high`, then unmarked, then `low`.
 * A waiter whose signal aborts leaves its queue at once.
 */
class InFlightLimit {
  private open = 0;
  private readonly waiting: [(() => void)[], (() => void)[], (() => void)[]] = [[], [], []];
  constructor(private readonly max: number) {}

  private next(): void {
    for (const q of this.waiting) {
      const go = q.shift();
      if (go) return go();
    }
  }

  acquire(signal?: AbortSignal, priority?: RequestOptions['priority']): Promise<() => void> {
    if (signal?.aborted) return Promise.reject(cancelled());
    const take = () => {
      this.open++;
      let done = false;
      return () => {
        if (done) return;
        done = true;
        this.open--;
        this.next();
      };
    };
    if (this.open < this.max) return Promise.resolve(take());
    const queue = this.waiting[priority === 'high' ? 0 : priority === 'low' ? 2 : 1];
    return new Promise((resolve, reject) => {
      const go = () => {
        signal?.removeEventListener('abort', onAbort);
        resolve(take());
      };
      const onAbort = () => {
        const i = queue.indexOf(go);
        if (i >= 0) queue.splice(i, 1);
        reject(cancelled());
      };
      signal?.addEventListener('abort', onAbort, { once: true });
      queue.push(go);
    });
  }
}

// One limit per base URL for the whole page, so every client of one indexer (the failover builds
// several) shares it.
const inFlightLimits = new Map<string, InFlightLimit>();
function inFlightLimitOf(base: string): InFlightLimit {
  let l = inFlightLimits.get(base);
  if (!l) inFlightLimits.set(base, (l = new InFlightLimit(/^http:/i.test(base) ? INDEXER_MAX_IN_FLIGHT_HTTP1 : INDEXER_MAX_IN_FLIGHT)));
  return l;
}

const abortableSleep = (ms: number, signal?: AbortSignal) =>
  new Promise<void>((resolve, reject) => {
    if (signal?.aborted) return reject(new IndexerError('aborted', 0, 'aborted', 'The request was cancelled.'));
    const t = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(t);
      reject(new IndexerError('aborted', 0, 'aborted', 'The request was cancelled.'));
    };
    signal?.addEventListener('abort', onAbort, { once: true });
  });

/** The REST client of one indexer. */
export class HttpIndexer implements IndexerApi {
  private readonly base: string;
  private readonly f: typeof fetch;
  private readonly timeoutMs: number;
  private readonly maxRetries: number;
  private readonly maxBackoffMs: number;
  private readonly sleep: (ms: number, signal?: AbortSignal) => Promise<void>;
  private readonly unsupportedTtlMs: number;
  private readonly now: () => number;
  private readonly maxBodyBytes: number;
  private readonly random: () => number;
  private readonly limit: InFlightLimit;
  private tokenUtxosUnsupportedUntil = 0;

  /** The base URL it reads, without trailing slashes (what the take store names an indexer by). */
  get origin(): string {
    return this.base;
  }

  constructor(o: HttpIndexerOptions) {
    this.base = o.baseUrl.trim().replace(/\/+$/, '');
    this.f = o.fetch ?? ((...a) => fetch(...a));
    this.timeoutMs = o.timeoutMs ?? 10_000;
    this.maxRetries = o.maxRetries ?? 2;
    this.maxBackoffMs = o.maxBackoffMs ?? 10_000;
    this.sleep = o.sleep ?? abortableSleep;
    this.unsupportedTtlMs = o.unsupportedTtlMs ?? 5 * 60_000;
    this.now = o.now ?? Date.now;
    this.maxBodyBytes = o.maxBodyBytes ?? MAX_INDEXER_BODY_BYTES;
    this.random = o.random ?? Math.random;
    this.limit = inFlightLimitOf(this.base);
  }

  /** Base URL of the WebSocket feed derived from this client's base. */
  get feedUrl(): string {
    return toFeedUrl(this.base);
  }

  private url(path: string, query: Record<string, string | number | boolean | undefined> = {}): string {
    const q = new URLSearchParams();
    for (const [k, v] of Object.entries(query)) if (v !== undefined) q.set(k, String(v));
    const s = q.toString();
    return `${this.base}${path}${s ? '?' + s : ''}`;
  }

  /**
   * One GET with a timeout, caller cancellation and backoff on 429 and 503. Returns the status and
   * the parsed body.
   *
   * Each attempt first takes a place in the base URL's in-flight limit, and its timeout starts only
   * then: time spent behind the page's own reads is not the indexer being slow. The place is given
   * back before a backoff wait. `unlimited` (the health probe) skips the limit, because a probe
   * held behind data reads must never look like a dead indexer.
   */
  private async request(url: string, o: RequestOptions = {}, unlimited = false): Promise<{ status: number; body: unknown }> {
    let retries = 0;
    let overloadedRetries = 0;
    for (;;) {
      const release = unlimited ? () => undefined : await this.limit.acquire(o.signal, o.priority);
      const ctl = new AbortController();
      const timeoutMs = o.timeoutMs ?? this.timeoutMs;
      let timedOut = false;
      const timer = setTimeout(() => {
        timedOut = true;
        ctl.abort();
      }, timeoutMs);
      const onCallerAbort = () => ctl.abort();
      if (o.signal?.aborted) {
        clearTimeout(timer);
        release();
        throw cancelled();
      }
      o.signal?.addEventListener('abort', onCallerAbort, { once: true });
      let res: Response;
      let text: string;
      try {
        res = await this.f(url, { headers: { accept: 'application/json' }, signal: ctl.signal, ...(o.priority ? { priority: o.priority } : {}) });
        text = await readCapped(res, this.maxBodyBytes);
      } catch (e) {
        if (e instanceof BodyTooLarge) throw new IndexerError('parse', 0, 'too_large', `The indexer answered more than ${Math.round(this.maxBodyBytes / 1024)} KiB: not read.`);
        if (o.signal?.aborted) throw new IndexerError('aborted', 0, 'aborted', 'The request was cancelled.');
        // The poll loops back off while the indexer's reads fail (data/poll-backoff.ts).
        recordRead(this.base, true, this.now());
        if (timedOut) throw new IndexerError('timeout', 0, 'timeout', `The indexer did not answer within ${Math.round(timeoutMs / 1000)}s.`);
        throw new IndexerError('network', 0, 'network', `The indexer is unreachable: ${e instanceof Error ? e.message : String(e)}`);
      } finally {
        clearTimeout(timer);
        o.signal?.removeEventListener('abort', onCallerAbort);
        release();
      }
      let body: unknown = null;
      if (text) {
        try {
          body = JSON.parse(text);
        } catch {
          body = null;
          if (res.ok) throw new IndexerError('parse', res.status, 'parse', 'The indexer answered something that is not JSON.');
        }
      }
      const retryAfter = parseRetryAfter(res.headers.get('retry-after'));
      // `overloaded` goes to every read of a burst at once. Its retries wait a random 1-1.5 x
      // Retry-After, so they do not all come back in the same instant, and have their own budget.
      const overloaded = res.status === 503 && retryAfter !== undefined && errorCodeOf(body) === 'overloaded';
      if (overloaded && overloadedRetries < OVERLOADED_RETRIES) {
        overloadedRetries++;
        await this.sleep(Math.min(this.maxBackoffMs, retryAfter * 1000 * (1 + 0.5 * this.random())), o.signal);
        continue;
      }
      // kobd's per-second read budget (read_budget) refuses the same computation again: a retry a
      // second later only spends another budget.
      const retryable = !overloaded && errorCodeOf(body) !== 'read_budget' && (res.status === 429 || (res.status === 503 && retryAfter !== undefined));
      if (retryable && retries < this.maxRetries) {
        const wait = Math.min(this.maxBackoffMs, retryAfter !== undefined ? retryAfter * 1000 : 500 * 2 ** retries);
        retries++;
        await this.sleep(wait, o.signal);
        continue;
      }
      recordRead(this.base, res.status >= 500 || res.status === 429, this.now(), retryAfter);
      if (!res.ok) throw httpError(res.status, body, retryAfter);
      return { status: res.status, body };
    }
  }

  private async get<T>(path: string, query: Record<string, string | number | boolean | undefined>, o?: RequestOptions): Promise<T> {
    const bypass = o?.fresh ?? (isLiveRoute(path) && recentOwnAction());
    return (await this.request(this.url(path, bypass ? { ...query, [BYPASS_PARAM]: bypassValue() } : query), o, path === '/v1/health')).body as T;
  }

  /** GET that maps 404 to null (unknown resource). */
  private async getOrNull<T>(path: string, query: Record<string, string | number | boolean | undefined>, o?: RequestOptions): Promise<T | null> {
    try {
      return await this.get<T>(path, query, o);
    } catch (e) {
      if (e instanceof IndexerError && e.status === 404) return null;
      throw e;
    }
  }

  async health(o?: RequestOptions) {
    const h = await this.get<HealthView>('/v1/health', {}, o);
    // the last verified present, the chain-time witness while the indexer is down (kob/chain-present.ts)
    recordAnchor(h, Date.now());
    return h;
  }

  async tokens(o?: RequestOptions) {
    const r = await this.get<{ tokens?: IndexerTokenView[]; truncated?: boolean }>('/v1/tokens', {}, o);
    const list: IndexerTokenView[] & { truncated?: true } = Array.isArray(r?.tokens) ? r.tokens.filter((v) => typeof v?.covenant_id === 'string' && /^[0-9a-f]{64}$/.test(v.covenant_id)).map(normalizeTokenView) : [];
    if (r?.truncated === true) list.truncated = true;
    return list;
  }

  /** One token's view (`GET /v1/tokens/{id}`), or null when the indexer does not know it. */
  async tokenById(covenantId: Hex, o?: RequestOptions): Promise<IndexerTokenView | null> {
    const v = await this.getOrNull<IndexerTokenView>(`/v1/tokens/${assertHash('covenant id', covenantId)}`, {}, o);
    return v && typeof v.covenant_id === 'string' && /^[0-9a-f]{64}$/.test(v.covenant_id) ? normalizeTokenView(v) : null;
  }

  async declaration(covenantId: Hex, o?: RequestOptions) {
    try {
      return await this.getOrNull<unknown>(`/v1/tokens/${assertHash('covenant id', covenantId)}/declaration`, {}, o);
    } catch (e) {
      if (isUnsupported(e)) return null;
      throw e;
    }
  }

  async book(token: Hex, q: { depth?: number; aggregate?: boolean } = {}, o?: RequestOptions) {
    // Bids that can no longer fund one base unit come back with amount 0. They are not liquidity
    // and never enter the book, but they stay in the maker's orders.
    return dropEmptyRows(await this.get<BookView>(`/v1/books/${assertHash('token', token)}`, { depth: q.depth, aggregate: q.aggregate }, o));
  }

  async order(id: Hex, o?: RequestOptions) {
    return this.getOrNull<OrderView>(`/v1/orders/${assertHash('covenant id', id)}`, {}, o);
  }

  async orders(q: OrdersQuery = {}, o?: RequestOptions) {
    return this.get<Page<OrderView>>(
      '/v1/orders',
      {
        maker: q.maker && assertHex('maker', q.maker),
        token: q.token && assertHash('token', q.token),
        status: q.status,
        limit: q.limit,
        cursor: q.cursor,
      },
      o,
    );
  }

  async allOrders(q: Omit<OrdersQuery, 'cursor'> = {}, o: RequestOptions & { maxPages?: number } = {}): Promise<OrderList> {
    const out: OrderList = [];
    let cursor: string | undefined;
    for (let page = 0; page < (o.maxPages ?? 20); page++) {
      const p = await this.orders({ ...q, cursor }, o);
      out.push(...p.items);
      if (!p.next_cursor) return out;
      cursor = p.next_cursor;
    }
    out.truncated = true;
    return out;
  }

  async orderEvents(id: Hex, q: { after?: number | string; limit?: number } = {}, o?: RequestOptions) {
    return this.getOrNull<Page<EventView>>(`/v1/orders/${assertHash('covenant id', id)}/events`, { after: q.after, limit: q.limit }, o);
  }

  async fills(q: FillsQuery = {}, o?: RequestOptions) {
    return this.get<Page<EventView>>(
      '/v1/fills',
      { payer: q.payer, token: q.token && assertHash('token', q.token), side: q.side, limit: q.limit, before: q.before },
      o,
    );
  }

  async strays(q: { maker?: Hex; limit?: number } = {}, o?: RequestOptions) {
    const r = await this.get<{ items?: StrayView[] }>('/v1/strays', { maker: q.maker && assertHex('maker', q.maker), limit: q.limit }, o);
    return Array.isArray(r?.items) ? r.items : [];
  }

  async tokenEvents(q: { token?: Hex; limit?: number } = {}, o?: RequestOptions) {
    const r = await this.get<{ items?: TokenEventView[] }>('/v1/token-events', { token: q.token && assertHash('token', q.token), limit: q.limit }, o);
    return Array.isArray(r?.items) ? r.items : [];
  }

  async tokenUtxos(q: TokenUtxosQuery, o?: RequestOptions): Promise<TokenUtxoList | null> {
    if (this.now() < this.tokenUtxosUnsupportedUntil) return null;
    const out: TokenUtxoList = [];
    let cursor: string | undefined;
    try {
      for (let page = 0; page < (q.maxPages ?? 10); page++) {
        const r = await this.get<{ items?: TokenUtxoView[]; next_cursor?: string | null } | TokenUtxoView[]>(
          '/v1/token-utxos',
          { owner: q.owner ? assertHex('owner', q.owner) : undefined, token: q.token && assertHash('token', q.token), spent: q.spent ?? false, limit: q.limit, cursor },
          o,
        );
        if (Array.isArray(r)) return [...out, ...r];
        if (Array.isArray(r?.items)) out.push(...r.items);
        cursor = typeof r?.next_cursor === 'string' && r.next_cursor !== '' ? r.next_cursor : undefined;
        if (cursor === undefined) break;
      }
    } catch (e) {
      if (e instanceof IndexerError && (e.status === 404 || e.status === 501 || e.status === 405)) {
        this.tokenUtxosUnsupportedUntil = this.now() + this.unsupportedTtlMs;
        return null;
      }
      throw e;
    }
    // Stopped at `maxPages` with more to read: the caller must not take the list as complete.
    if (cursor !== undefined) out.truncated = true;
    return out;
  }

  async txs(ids: readonly Hex[], o?: RequestOptions): Promise<TxsBatchView> {
    const want = [...new Set(ids.map((id) => assertHash('id', id)))];
    if (want.length === 0 || want.length > MAX_TXS_BATCH) throw new IndexerError('bad-request', 0, 'bad_request', `1 to ${MAX_TXS_BATCH} transaction ids are asked for at once, not ${want.length}`);
    const r = await this.get<{ txs?: unknown; missing?: unknown }>('/v1/txs', { ids: want.join(',') }, o);
    const obj = (v: unknown): Record<string, unknown> => (v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : {});
    const asked = new Set(want);
    const txs: Record<Hex, ProofTx> = {};
    const missing: Record<Hex, { code: string; message: string }> = {};
    for (const [id, tx] of Object.entries(obj(obj(r).txs))) if (asked.has(id) && tx && typeof tx === 'object') txs[id] = tx as ProofTx;
    for (const [id, m] of Object.entries(obj(obj(r).missing))) {
      const e = obj(m);
      if (asked.has(id) && !(id in txs)) missing[id] = { code: typeof e.code === 'string' ? e.code : 'other', message: typeof e.message === 'string' ? e.message : '' };
    }
    return { txs, missing };
  }

  async creatorLocks(key: Hex, o?: RequestOptions): Promise<{ covenant_id: Hex }[] | null> {
    const r = await this.getOptional<{ items?: { covenant_id?: unknown }[] }>('/v1/creator-locks', { key: assertHash('key', key) }, o);
    if (!r) return null;
    return (Array.isArray(r.items) ? r.items : [])
      .map((i) => i?.covenant_id)
      .filter((c): c is string => typeof c === 'string' && /^[0-9a-f]{64}$/.test(c))
      .map((covenant_id) => ({ covenant_id }));
  }

  /** GET that maps "route not served" (404, 405 or 501) to null. */
  private async getOptional<T>(path: string, query: Record<string, string | number | boolean | undefined>, o?: RequestOptions): Promise<T | null> {
    try {
      return await this.get<T>(path, query, o);
    } catch (e) {
      if (isUnsupported(e)) return null;
      throw e;
    }
  }

  async trades(token: Hex, q: TradesQuery = {}, o?: RequestOptions): Promise<TradesView | null> {
    const r = await this.getOptional<TradesView>(`/v1/trades/${assertHash('token', token)}`, { limit: q.limit, before: q.before }, o);
    return r && Array.isArray(r.items) ? { ...r, next_cursor: r.next_cursor ?? null } : null;
  }

  async candles(token: Hex, q: CandlesQuery, o?: RequestOptions): Promise<CandlesView | null> {
    if (!CANDLE_INTERVALS.includes(q.interval)) throw new IndexerError('bad-request', 0, 'bad_request', `unknown candle interval ${String(q.interval)}`);
    const r = await this.getOptional<CandlesView>(`/v1/candles/${assertHash('token', token)}`, { interval: q.interval, from: q.from, to: q.to, limit: q.limit }, o);
    return r && Array.isArray(r.items) ? r : null;
  }

  async quotes(token: Hex, q: CandlesQuery, o?: RequestOptions): Promise<QuotesView | null> {
    const r = await this.getOptional<QuotesView>(`/v1/quotes/${assertHash('token', token)}`, { interval: q.interval, from: q.from, to: q.to, limit: q.limit }, o);
    return r && Array.isArray(r.items) && typeof r.price_basis === 'string' ? r : null;
  }

  async stats(token: Hex, o?: RequestOptions): Promise<StatsView | null> {
    const r = await this.getOptional<StatsView>(`/v1/stats/${assertHash('token', token)}`, {}, o);
    return r && typeof r === 'object' && typeof r.price_basis === 'string' ? r : null;
  }

  async activity(q: { since?: number } = {}, o?: RequestOptions): Promise<ActivityStatsView | null> {
    const r = await this.getOptional<Record<string, unknown>>('/v1/stats', { since: q.since === undefined ? undefined : Math.max(0, Math.floor(q.since)) }, o);
    return r && typeof r === 'object' ? adaptActivity(r) : null;
  }

  async depth(token: Hex, q: { levels?: number } = {}, o?: RequestOptions): Promise<DepthView | null> {
    const r = await this.getOptional<DepthView>(`/v1/depth/${assertHash('token', token)}`, { levels: q.levels }, o);
    return r && Array.isArray(r.bids) && Array.isArray(r.asks) ? dropZeroDepthLevels(r) : null;
  }

  /**
   * The path of a pair route, with both ids hex32 and different. The server answers 400 for
   * `base == quote`, so that is refused here already.
   */
  private pairPath(base: Hex, quote: Hex, tail: string): string {
    const b = assertHash('base', base);
    const q = assertHash('quote', quote);
    if (b === q) throw new IndexerError('bad-request', 0, 'bad_request', 'a pair needs two different tokens');
    return `/v1/pairs/${b}/${q}/${tail}`;
  }

  async allPairOrders(base: Hex, quote: Hex, o: RequestOptions & { maxPages?: number } = {}): Promise<OrderList | null> {
    const out: OrderList = [];
    let cursor: string | undefined;
    for (let page = 0; page < (o.maxPages ?? 20); page++) {
      const p = await this.getOptional<Page<OrderView>>(this.pairPath(base, quote, 'orders'), { limit: 200, cursor }, o);
      if (!p || !Array.isArray(p.items)) return page === 0 ? null : Object.assign(out, { truncated: true as const });
      out.push(...p.items);
      if (!p.next_cursor) return out;
      cursor = p.next_cursor;
    }
    out.truncated = true;
    return out;
  }

  async pairBook(base: Hex, quote: Hex, q: { depth?: number } = {}, o?: RequestOptions): Promise<PairBookView | null> {
    const r = await this.getOptional<PairBookView>(this.pairPath(base, quote, 'book'), { depth: q.depth }, o);
    return r && typeof r === 'object' && Array.isArray(r.asks) && Array.isArray(r.bids) ? sanitizePairBook(r) : null;
  }

  async pairs(token?: Hex, o?: RequestOptions): Promise<PairSummaryView[] | null> {
    return adaptPairSummaries(await this.getOptional<unknown>('/v1/pairs', { token: token && assertHash('token', token) }, o));
  }

  async pairCandles(base: Hex, quote: Hex, q: CandlesQuery, o?: RequestOptions): Promise<PairCandlesView | null> {
    if (!CANDLE_INTERVALS.includes(q.interval)) throw new IndexerError('bad-request', 0, 'bad_request', `unknown candle interval ${String(q.interval)}`);
    return adaptPairCandles(await this.getOptional<unknown>(this.pairPath(base, quote, 'candles'), { interval: q.interval, from: q.from, to: q.to, limit: q.limit }, o));
  }

  async kasUsd(o?: RequestOptions): Promise<KasUsdQuote | null> {
    return adaptKasUsd(await this.getOptional<unknown>('/v1/price/kas-usd', {}, o));
  }

  async pairFills(base: Hex, quote: Hex, q: TradesQuery = {}, o?: RequestOptions): Promise<PairFillsView | null> {
    return adaptPairFills(await this.getOptional<unknown>(this.pairPath(base, quote, 'fills'), { limit: q.limit, before: q.before }, o));
  }
}

export { sanitizePairBook } from './pair-api';

const POWER = /^[a-z0-9-]{1,32}$/;
const WARNING = /^[a-z0-9_-]{1,32}$/;

/**
 * Makes a `/v1/tokens` item safe to render.
 * - `powers` and `warnings` become lists of short lower-case words, and anything else is dropped.
 * - `ticker` becomes a string, empty when the token is not in the registry.
 * - An older executor's `standing`, a registry judgement KOB does not make, is dropped, because
 *   nothing acts on it.
 */
export function normalizeTokenView(v: IndexerTokenView): IndexerTokenView {
  const out: IndexerTokenView = { ...v };
  if (typeof v.ticker !== 'string') out.ticker = '';
  delete (out as { standing?: unknown }).standing;
  if (v.declaration !== undefined && v.declaration !== true) delete out.declaration;
  if (v.powers !== undefined) out.powers = Array.isArray(v.powers) ? [...new Set(v.powers.filter((p): p is string => typeof p === 'string' && POWER.test(p)))] : [];
  // Warnings are short lower-case words too. The UI renders the ones it knows.
  if (v.warnings !== undefined) out.warnings = Array.isArray(v.warnings) ? [...new Set(v.warnings.filter((p): p is string => typeof p === 'string' && WARNING.test(p)))] : [];
  return out;
}

function parseRetryAfter(v: string | null): number | undefined {
  if (v === null) return undefined;
  const n = Number(v.trim());
  return Number.isFinite(n) && n >= 0 ? n : undefined;
}

function errorCodeOf(body: unknown): string | undefined {
  const code = (body as { error?: { code?: unknown } } | null)?.error?.code;
  return typeof code === 'string' ? code : undefined;
}

function httpError(status: number, body: unknown, retryAfterSec?: number): IndexerError {
  const err = (body as { error?: { code?: unknown; message?: unknown } } | null)?.error;
  // The indexer's own words are shown to the user. They are a short plain code, and a message
  // without control, bidi or zero-width characters.
  const code = typeof err?.code === 'string' && /^[A-Za-z0-9_.-]{1,64}$/.test(err.code) ? err.code : `http_${status}`;
  const said = typeof err?.message === 'string' ? plainUntrusted(err.message) : '';
  const message = said || `The indexer answered HTTP ${status}.`;
  return new IndexerError('http', status, code, message, retryAfterSec);
}

/**
 * Turns `https://host/base` into `wss://host/base/v1/ws`, and http into ws. A ws or wss URL just
 * gets the path appended.
 */
export function toFeedUrl(base: string): string {
  const b = base.trim().replace(/\/+$/, '');
  const ws = b.replace(/^http(s?):/i, (_m, s: string) => `ws${s}:`);
  return `${ws}/v1/ws`;
}

// --- WebSocket feed ---

/** Channel names accepted by the server (`api/ws.rs`). */
export function isValidChannel(c: string): boolean {
  return c === 'health' || c === 'reorg' || c === 'fills' || /^(fills|book|order):[0-9a-f]{64}$/i.test(c);
}

/** Structural subset of the browser / `ws` WebSocket the feed needs. */
export interface WebSocketLike {
  readonly readyState: number;
  send(data: string): void;
  close(code?: number, reason?: string): void;
  onopen: ((ev: unknown) => void) | null;
  onmessage: ((ev: { data: unknown }) => void) | null;
  onclose: ((ev: { code?: number; reason?: string }) => void) | null;
  onerror: ((ev: unknown) => void) | null;
}
export type WebSocketCtor = new (url: string) => WebSocketLike;

/** The connection state of an `IndexerFeed`. */
export type FeedStatus = 'idle' | 'connecting' | 'open' | 'reconnecting' | 'closed';

/** Notices were missed, so the app must read again what it shows. */
export interface ResyncEvent {
  /**
   * `server` when the server said the client fell behind, `reconnect` when the socket was down and
   * events were missed.
   */
  reason: 'server' | 'reconnect';
  missedEvents?: number;
}

/** The events an `IndexerFeed` emits, by name. */
export interface FeedEventMap {
  status: { status: FeedStatus; attempt: number };
  open: { reconnect: boolean };
  close: { code: number | null; reason: string; willReconnect: boolean };
  /** Every well-formed frame, before dispatch. */
  frame: WsFrame;
  health: { type: string; data: HealthCursorNotice | HealthTickNotice };
  reorg: ReorgNotice;
  fill: { channel: string; fill: FillNoticeView };
  book: BookNotice;
  order: OrderNotice;
  resync: ResyncEvent;
  subscribed: { channels: string[]; errors: string[] };
  /** Socket errors and server `error` frames. The feed keeps running. */
  error: { message: string };
}

/** Options of `IndexerFeed`. */
export interface IndexerFeedOptions {
  /** The indexer's base URL (http, https, ws or wss). `/v1/ws` is appended. */
  url: string;
  webSocket?: WebSocketCtor;
  backoffBaseMs?: number;
  backoffMaxMs?: number;
  /** The jitter source, in [0,1). */
  random?: () => number;
  /**
   * The client keepalive `{"op":"ping"}` interval in ms. The server drops sockets idle for 60 s.
   * 0 disables it.
   */
  pingIntervalMs?: number;
  /** How long a socket stays open before the reconnect backoff starts again from its base. */
  stableOpenMs?: number;
}

/**
 * The reconnect backoff starts again from its base only after a socket stayed open this long. A
 * server that accepts and then closes the socket is retried at the growing delay.
 */
export const FEED_STABLE_OPEN_MS = 30_000;

const WS_OPEN = 1;
const CHANNELS_PER_MESSAGE = 24; // the server caps one message at 4 KiB; a channel name is at most 71 chars

/** The indexer's WebSocket feed, which reconnects and re-subscribes by itself. */
export class IndexerFeed {
  private wsUrl: string;
  private readonly Ctor: WebSocketCtor;
  private readonly baseMs: number;
  private readonly maxMs: number;
  private readonly random: () => number;
  private readonly pingMs: number;
  private readonly stableMs: number;
  private ws: WebSocketLike | null = null;
  private state: FeedStatus = 'idle';
  private attempt = 0;
  private everOpened = false;
  /** The wanted channels, each with its number of holders (`subscribe` calls not yet undone). */
  private wanted = new Map<string, number>();
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private pingTimer: ReturnType<typeof setInterval> | null = null;
  private stableTimer: ReturnType<typeof setTimeout> | null = null;
  private readonly handlers = new Map<string, Set<(v: never) => void>>();
  /**
   * For each channel, since when the server has confirmed it on the open socket without a gap
   * (`liveSince`).
   */
  private readonly live = new Map<string, number>();

  constructor(o: IndexerFeedOptions) {
    this.wsUrl = toFeedUrl(o.url);
    const Ctor = o.webSocket ?? (globalThis as { WebSocket?: WebSocketCtor }).WebSocket;
    if (!Ctor) throw new Error('IndexerFeed: no WebSocket implementation available');
    this.Ctor = Ctor;
    this.baseMs = o.backoffBaseMs ?? 500;
    this.maxMs = o.backoffMaxMs ?? 15_000;
    this.random = o.random ?? Math.random;
    this.pingMs = o.pingIntervalMs ?? 25_000;
    this.stableMs = o.stableOpenMs ?? FEED_STABLE_OPEN_MS;
  }

  get status(): FeedStatus {
    return this.state;
  }

  get url(): string {
    return this.wsUrl;
  }

  /** The channels wanted now. */
  channels(): string[] {
    return [...this.wanted.keys()].sort();
  }

  on<E extends keyof FeedEventMap>(event: E, cb: (v: FeedEventMap[E]) => void): () => void {
    let set = this.handlers.get(event);
    if (!set) this.handlers.set(event, (set = new Set()));
    set.add(cb as (v: never) => void);
    return () => set!.delete(cb as (v: never) => void);
  }

  private emit<E extends keyof FeedEventMap>(event: E, v: FeedEventMap[E]): void {
    for (const cb of [...(this.handlers.get(event) ?? [])]) {
      try {
        (cb as (x: FeedEventMap[E]) => void)(v);
      } catch {
        /* A subscriber's bug must not tear the feed down. */
      }
    }
  }

  private setStatus(s: FeedStatus): void {
    this.state = s;
    if (s !== 'open') this.live.clear();
    this.emit('status', { status: s, attempt: this.attempt });
  }

  /** Starts or resumes the connection. It is idempotent. */
  connect(): void {
    if (this.state === 'closed') this.state = 'idle';
    if (this.ws || this.retryTimer || this.state === 'connecting' || this.state === 'open') return;
    this.open();
  }

  private open(): void {
    this.setStatus(this.everOpened ? 'reconnecting' : 'connecting');
    let ws: WebSocketLike;
    try {
      ws = new this.Ctor(this.wsUrl);
    } catch (e) {
      this.emit('error', { message: `cannot open the feed: ${e instanceof Error ? e.message : String(e)}` });
      this.scheduleReconnect();
      return;
    }
    this.ws = ws;
    ws.onopen = () => {
      if (this.ws !== ws) return;
      const reconnect = this.everOpened;
      this.everOpened = true;
      this.setStatus('open');
      this.sendSubscribe([...this.wanted.keys()]);
      this.startPing();
      this.clearStable();
      this.stableTimer = setTimeout(() => {
        this.stableTimer = null;
        if (this.ws === ws) this.attempt = 0;
      }, this.stableMs);
      this.emit('open', { reconnect });
      // Events published while the socket was down are gone, so the app must refetch what it
      // shows.
      if (reconnect) this.emit('resync', { reason: 'reconnect' });
    };
    ws.onmessage = (ev) => {
      if (this.ws === ws) this.onMessage(ev.data);
    };
    ws.onerror = () => {
      if (this.ws === ws) this.emit('error', { message: 'WebSocket error' });
    };
    ws.onclose = (ev) => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.stopPing();
      this.clearStable();
      const willReconnect = this.state !== 'closed';
      this.emit('close', { code: ev?.code ?? null, reason: ev?.reason ?? '', willReconnect });
      if (willReconnect) this.scheduleReconnect();
    };
  }

  private scheduleReconnect(): void {
    if (this.state === 'closed') return;
    const exp = Math.min(this.maxMs, this.baseMs * 2 ** Math.min(this.attempt, 20));
    const delay = Math.round(exp * (0.5 + 0.5 * this.random()));
    this.attempt++;
    this.setStatus('reconnecting');
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      if (this.state !== 'closed') this.open();
    }, delay);
  }

  private startPing(): void {
    this.stopPing();
    if (this.pingMs > 0) this.pingTimer = setInterval(() => this.send({ op: 'ping' }), this.pingMs);
  }

  private stopPing(): void {
    if (this.pingTimer) clearInterval(this.pingTimer);
    this.pingTimer = null;
  }

  private clearStable(): void {
    if (this.stableTimer) clearTimeout(this.stableTimer);
    this.stableTimer = null;
  }

  private send(msg: unknown): boolean {
    const ws = this.ws;
    if (!ws || ws.readyState !== WS_OPEN) return false;
    try {
      ws.send(JSON.stringify(msg));
      return true;
    } catch {
      return false;
    }
  }

  private sendSubscribe(channels: string[]): void {
    for (let i = 0; i < channels.length; i += CHANNELS_PER_MESSAGE) {
      this.send({ op: 'subscribe', channels: channels.slice(i, i + CHANNELS_PER_MESSAGE) });
    }
  }

  /**
   * Adds a holder to each channel. A channel without a holder before is sent now if the socket is
   * open. Every wanted channel is sent once after every reconnect. It throws on an invalid name,
   * and then holds nothing.
   *
   * Each call is undone by one `unsubscribe` of the same channels. Views that want the same channel
   * each hold it, so one of them leaving does not end the notices of the others.
   */
  subscribe(channels: string[]): void {
    for (const c of channels) if (!isValidChannel(c)) throw new Error(`invalid feed channel: ${c}`);
    const fresh: string[] = [];
    for (const c of channels.map((x) => x.toLowerCase())) {
      const holders = this.wanted.get(c) ?? 0;
      if (holders === 0) fresh.push(c);
      this.wanted.set(c, holders + 1);
    }
    if (fresh.length) this.sendSubscribe(fresh);
  }

  /**
   * Removes a holder from each channel. A channel is sent as unsubscribed when its last holder
   * leaves. A channel without a holder is left alone.
   */
  unsubscribe(channels: string[]): void {
    const had: string[] = [];
    for (const c of channels.map((x) => x.toLowerCase())) {
      const holders = this.wanted.get(c);
      if (holders === undefined) continue;
      if (holders > 1) this.wanted.set(c, holders - 1);
      else {
        this.wanted.delete(c);
        had.push(c);
      }
    }
    for (const c of had) this.live.delete(c);
    for (let i = 0; i < had.length; i += CHANNELS_PER_MESSAGE) this.send({ op: 'unsubscribe', channels: had.slice(i, i + CHANNELS_PER_MESSAGE) });
  }

  /**
   * Since when every one of `channels` has been delivering its notices without a gap.
   *
   * The server confirmed each on the socket that is open now and has not reported dropped notices
   * since. A resync restarts the time. Null while the socket is not open or a channel is not
   * confirmed. A read started after this moment is current until the next notice of these
   * channels.
   */
  liveSince(channels: readonly string[]): number | null {
    if (this.state !== 'open') return null;
    let since = 0;
    for (const c of channels) {
      const t = this.live.get(c.toLowerCase());
      if (t === undefined) return null;
      since = Math.max(since, t);
    }
    return since;
  }

  /** Resolves once the socket is open, at once if it already is. */
  whenOpen(timeoutMs = 10_000): Promise<void> {
    if (this.state === 'open') return Promise.resolve();
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => {
        off();
        reject(new Error('feed did not open in time'));
      }, timeoutMs);
      const off = this.on('open', () => {
        clearTimeout(t);
        off();
        resolve();
      });
    });
  }

  private onMessage(data: unknown): void {
    let frame: WsFrame;
    try {
      const text = typeof data === 'string' ? data : data instanceof ArrayBuffer ? new TextDecoder().decode(data) : String(data);
      const v: unknown = JSON.parse(text);
      if (typeof v !== 'object' || v === null || typeof (v as WsFrame).type !== 'string') return;
      frame = v as WsFrame;
    } catch {
      return;
    }
    this.emit('frame', frame);
    const ch = frame.channel ?? '';
    switch (frame.type) {
      case 'resync': {
        // Notices were dropped, so nothing is known to be complete before now.
        const now = Date.now();
        for (const c of this.live.keys()) this.live.set(c, now);
        const missed = (frame.data as { missed_events?: number } | undefined)?.missed_events;
        this.emit('resync', { reason: 'server', missedEvents: typeof missed === 'number' ? missed : undefined });
        return;
      }
      case 'subscribed': {
        const d = (frame.data ?? {}) as { channels?: string[]; errors?: string[] };
        // The server lists every channel of the session. The first listing on this socket starts
        // its unbroken run of notices.
        for (const c of d.channels ?? []) if (typeof c === 'string' && !this.live.has(c.toLowerCase())) this.live.set(c.toLowerCase(), Date.now());
        this.emit('subscribed', { channels: d.channels ?? [], errors: d.errors ?? [] });
        return;
      }
      case 'error':
        this.emit('error', { message: String((frame.data as { message?: unknown } | undefined)?.message ?? 'server error') });
        return;
      case 'fill':
        this.emit('fill', { channel: ch, fill: frame.data as FillNoticeView });
        return;
      case 'book':
        this.emit('book', frame.data as BookNotice);
        return;
      case 'order':
        this.emit('order', frame.data as OrderNotice);
        return;
      case 'reorg':
        this.emit('reorg', frame.data as ReorgNotice);
        return;
      case 'cursor':
      case 'health':
        if (ch === 'health') this.emit('health', { type: frame.type, data: frame.data as HealthCursorNotice | HealthTickNotice });
        return;
      default:
        return; // pong, unsubscribed, unknown: nothing to do
    }
  }

  /**
   * Points the feed at another indexer, for failover (data/indexer-failover.ts).
   *
   * The socket to the old one is dropped without a reconnect attempt to it. The wanted channels
   * are subscribed on the new one. The first open there reports a reconnect with a resync, because
   * what the app shows came from another indexer, so every live view reads again. Before
   * `connect()` only the address changes.
   */
  retarget(url: string): void {
    const next = toFeedUrl(url);
    if (next === this.wsUrl) return;
    this.wsUrl = next;
    this.live.clear();
    const started = this.ws !== null || this.retryTimer !== null || this.state === 'connecting' || this.state === 'open' || this.state === 'reconnecting';
    if (!started) return;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    this.stopPing();
    this.clearStable();
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      ws.onopen = ws.onmessage = ws.onerror = ws.onclose = null;
      try {
        ws.close(1000, 'indexer changed');
      } catch {
        /* Already closed. */
      }
    }
    this.attempt = 0;
    this.everOpened = true; // the open on the new indexer is a reconnect: the views read again
    this.open();
  }

  /** Stops reconnecting and closes the socket. The instance can be `connect()`ed again. */
  close(): void {
    this.state = 'closed';
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    this.stopPing();
    this.clearStable();
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      ws.onopen = ws.onmessage = ws.onerror = ws.onclose = null;
      try {
        ws.close(1000, 'client closed');
      } catch {
        /* Already closed. */
      }
    }
    this.setStatus('closed');
  }
}

/**
 * The token list with `ids` in it: kobd cuts `/v1/tokens` (`truncated`), and a token missing from a
 * cut list is read by its id (`GET /v1/tokens/{id}`), so a token opened by its id or a link is still
 * tradable. An id the indexer does not know (404) stays out.
 */
export async function tokensWith(ix: Pick<IndexerApi, 'tokens'> & { tokenById?: (id: Hex, o?: RequestOptions) => Promise<IndexerTokenView | null> }, ids: readonly string[], o?: RequestOptions): Promise<IndexerTokenView[]> {
  const list = await ix.tokens(o);
  if (!list.truncated || typeof ix.tokenById !== 'function') return list;
  const have = new Set(list.map((t) => t.covenant_id.toLowerCase()));
  const missing = [...new Set(ids.map((x) => x.toLowerCase()))].filter((x) => /^[0-9a-f]{64}$/.test(x) && !have.has(x));
  if (!missing.length) return list;
  const extra = await Promise.all(missing.map((id) => ix.tokenById!(id as Hex, o).catch(() => null)));
  return Object.assign([...list, ...extra.filter((t): t is IndexerTokenView => !!t)], { truncated: true as const });
}
