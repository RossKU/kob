// The wallet's direct fills from the book ("Fill from the book", kob/take.ts): every attempt the
// wallet signed and sent, with what became of it. The indexer lists a take's trade under the
// resting orders' makers, never under the taker, so the wallet keeps its own list.
//
// - `takeAttemptOf` reads what a take transaction trades from the built transaction with the
//   pre-sign decoder (kob/decode.ts), so nothing is trusted from the planner.
// - `TakeStore` keeps the attempts per (network, wallet key) under `kob.takes.v1:<network>:<maker>`,
//   newest first, at most TAKES_CAP. Every storage access is guarded: when the storage throws or
//   holds corrupt data the store keeps working from memory.
// - A status moves `accepted` (the node took the transaction) to `confirmed` (the indexer lists
//   its txid). `failed` is a send the node refused, with the reason. `dropped` is read from
//   stores of earlier builds and is treated as `accepted` (ui/orders/take-history.ts decides what an
//   unconfirmed take shows).
import { decodeSigning } from './decode';
import type { BuiltTx, Hex, U64 } from './types';
import type { KobWasm } from './wasm';

/** What became of one attempt. */
export type TakeStatus = 'accepted' | 'confirmed' | 'failed' | 'dropped';

/**
 * Why an attempt did not fill: 'race' means a resting order it spent was taken by another
 * transaction first. 'other' carries the readable error text in `reasonText`.
 */
export type TakeReason = 'race' | 'other';

/** One direct fill attempt of the wallet. Amounts are decimal strings of base units and sompi. */
export interface TakeEntry {
  version: 1;
  txid: Hex;
  /** The token's covenant id (a take trades one token against KAS). */
  token: Hex;
  /** The wallet's side: a buy takes asks, a sell takes bids. */
  side: 'buy' | 'sell';
  /** Base units of the token traded (tried, for an attempt that did not fill). */
  amount: U64;
  /** KAS the wallet pays (buy) or gets (sell) for them, in sompi, the network fee left out. */
  kas: U64;
  /** The network fee, in sompi. */
  fee: U64;
  /** Base units per whole token of the orders' prices: `kas x scale / amount` is the price. */
  scale: U64;
  /** Covenant ids of the resting orders it fills. */
  orders: Hex[];
  /** The node's DAA score when it was sent, when known. */
  daa: U64 | null;
  /** Unix seconds when it was sent, when known. */
  atUnix: U64 | null;
  status: TakeStatus;
  reason?: TakeReason | null;
  /** The readable error text of a 'failed' attempt whose reason is 'other'. */
  reasonText?: string | null;
  /** The key that sent it (the wallet's x-only key). A backup's attempts are imported only for it. */
  payer?: Hex | null;
  /** Imported from a backup: shown as unverified until the indexer lists it. */
  imported?: boolean;
  /**
   * Known from the indexer without the scale of the orders it filled: the amount is exact, the KAS
   * and the price are unknown (`kas` and `scale` are '0').
   */
  priceUnknown?: boolean;
  /** Known only from the indexer's list of the wallet's fills (confirmed, kept as a cache). */
  fromIndexer?: boolean;
}

/** Longest reason text kept. */
export const TAKE_REASON_MAX = 200;

/** Most attempts kept per wallet and network. */
export const TAKES_CAP = 500;
/** Failed and dropped attempts older than this go first when the cap is hit. */
export const TAKE_FAILED_KEEP_SECONDS = 30n * 86_400n;

const isHex = (v: unknown, bytes?: number): v is string => typeof v === 'string' && /^([0-9a-f]{2})*$/.test(v) && (bytes === undefined || v.length === bytes * 2);
const isDec = (v: unknown): v is string => typeof v === 'string' && /^[0-9]+$/.test(v);
const STATUSES: readonly string[] = ['accepted', 'confirmed', 'failed', 'dropped'];

/** Structural check of a stored or imported attempt. */
export function isTakeEntry(x: unknown): x is TakeEntry {
  if (typeof x !== 'object' || x === null || Array.isArray(x)) return false;
  const o = x as Record<string, unknown>;
  return (
    o.version === 1 && isHex(o.txid, 32) && isHex(o.token, 32) && (o.side === 'buy' || o.side === 'sell') && isDec(o.amount) && isDec(o.kas) && isDec(o.fee) &&
    isDec(o.scale) && Array.isArray(o.orders) && o.orders.every((id) => isHex(id, 32)) && (o.daa === null || isDec(o.daa)) && (o.atUnix === null || isDec(o.atUnix)) &&
    typeof o.status === 'string' && STATUSES.includes(o.status) && (o.reason === undefined || o.reason === null || o.reason === 'race' || o.reason === 'other') &&
    (o.reasonText === undefined || o.reasonText === null || typeof o.reasonText === 'string') &&
    (o.payer === undefined || o.payer === null || isHex(o.payer, 32) || isHex(o.payer, 33)) &&
    (o.imported === undefined || typeof o.imported === 'boolean') && (o.priceUnknown === undefined || typeof o.priceUnknown === 'boolean') &&
    (o.fromIndexer === undefined || typeof o.fromIndexer === 'boolean')
  );
}

/** A take that filled, or may have: accepted by the node or listed by the indexer. */
export const takeFilled = (e: Pick<TakeEntry, 'status'>): boolean => e.status === 'accepted' || e.status === 'confirmed';

/**
 * What a take transaction trades, read from the built transaction (`decodeSigning`, without node
 * facts: the input values the transaction carries). Null when it takes no resting order.
 */
export function takeAttemptOf(kob: KobWasm, built: BuiltTx, maker: Hex): Pick<TakeEntry, 'txid' | 'token' | 'side' | 'amount' | 'kas' | 'fee' | 'scale' | 'orders'> | null {
  try {
    const s = decodeSigning({ kob, built, maker });
    const tk = s.take;
    if (!tk || tk.amount <= 0n) return null;
    const kas = tk.kas < 0n ? 0n : tk.kas;
    return {
      txid: built.tx.id.toLowerCase(), token: tk.ref.covenantId.toLowerCase(), side: tk.side, amount: tk.amount.toString(), kas: kas.toString(), fee: s.fee.sompi.toString(),
      scale: tk.scale.toString(), orders: tk.fills.map((f) => f.covenantId).filter((id): id is Hex => !!id).map((id) => id.toLowerCase()),
    };
  } catch {
    return null;
  }
}

/** The part of the Web Storage interface the store uses. */
export interface TakeStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

const atOf = (e: TakeEntry): bigint => (e.atUnix !== null ? BigInt(e.atUnix) : 0n);

/**
 * The list kept within TAKES_CAP. Above it, failed and dropped attempts older than
 * TAKE_FAILED_KEEP_SECONDS go first, oldest first, then the oldest of any status.
 */
export function capTakes(list: readonly TakeEntry[], nowUnix: bigint, cap = TAKES_CAP): TakeEntry[] {
  if (list.length <= cap) return [...list];
  let over = list.length - cap;
  const old = new Set<string>();
  for (let i = list.length - 1; i >= 0 && over > 0; i--) {
    const e = list[i]!;
    if ((e.status === 'failed' || e.status === 'dropped') && nowUnix - atOf(e) > TAKE_FAILED_KEEP_SECONDS) {
      old.add(e.txid);
      over--;
    }
  }
  const kept = list.filter((e) => !old.has(e.txid));
  return kept.slice(0, cap);
}

/** The entry with its reason text cut to TAKE_REASON_MAX characters. */
const capReason = (e: TakeEntry): TakeEntry => (typeof e.reasonText === 'string' && e.reasonText.length > TAKE_REASON_MAX ? { ...e, reasonText: e.reasonText.slice(0, TAKE_REASON_MAX) } : e);

/** Newest first by time sent; an attempt without a time keeps its place after those with one. */
const newestFirst = (a: TakeEntry, b: TakeEntry): number => (atOf(a) === atOf(b) ? 0 : atOf(a) > atOf(b) ? -1 : 1);

/**
 * The wallet's attempts of one network. Reads and writes are synchronous, guarded, and fall back to
 * memory.
 */
export class TakeStore {
  private mem: TakeEntry[] = [];
  private degraded: boolean;
  readonly key: string;
  constructor(private storage: TakeStorage | null, network: string, readonly maker: Hex, private now: () => bigint = () => BigInt(Math.floor(Date.now() / 1000))) {
    this.key = `kob.takes.v1:${network}:${maker}`;
    this.degraded = storage === null;
  }
  /** False when the attempts live in memory only (storage blocked, full or unreadable). */
  persistent(): boolean {
    return !this.degraded;
  }
  /** Every attempt, newest first. */
  list(): TakeEntry[] {
    if (!this.storage) return [...this.mem];
    try {
      const raw = this.storage.getItem(this.key);
      if (raw === null) return [...this.mem];
      const parsed: unknown = JSON.parse(raw);
      if (!Array.isArray(parsed)) return [...this.mem];
      const seen = new Set<string>();
      this.mem = parsed.filter((e): e is TakeEntry => isTakeEntry(e) && !seen.has(e.txid) && !!seen.add(e.txid));
    } catch {
      this.degraded = true;
    }
    return [...this.mem];
  }
  private save(list: TakeEntry[]): void {
    this.mem = capTakes(list, this.now());
    if (!this.storage) return;
    try {
      if (this.mem.length === 0) this.storage.removeItem(this.key);
      else this.storage.setItem(this.key, JSON.stringify(this.mem));
      this.degraded = false;
    } catch {
      this.degraded = true;
    }
  }
  /** Adds an attempt, or replaces the one with its txid. The list stays newest first. */
  put(e0: TakeEntry): void {
    const e = capReason(e0);
    if (!isTakeEntry(e)) return;
    const rest = this.list().filter((x) => x.txid !== e.txid);
    this.save([e, ...rest].sort(newestFirst));
  }
  /**
   * Imports a backup's attempts: only those the wallet of this store sent (`payer`), not kept yet,
   * marked imported (unverified until the indexer lists them). Returns how many were added and how
   * many were another key's or had none.
   */
  merge(entries: readonly TakeEntry[]): { added: number; skipped: number } {
    const have = this.list();
    const ids = new Set(have.map((e) => e.txid));
    const me = this.maker.toLowerCase();
    let skipped = 0;
    const add: TakeEntry[] = [];
    for (const e0 of entries) {
      const e = capReason(e0);
      if (!isTakeEntry(e)) continue;
      if (!e.payer || e.payer.toLowerCase() !== me) {
        skipped++;
        continue;
      }
      if (ids.has(e.txid)) continue;
      ids.add(e.txid);
      add.push({ ...e, imported: true });
    }
    if (add.length) this.save([...have, ...add].sort(newestFirst));
    return { added: add.length, skipped };
  }
  /**
   * Keeps confirmed takes the indexer lists that the store does not have, marked `fromIndexer`:
   * confirmed fills never change, so the views render them from the store. Returns how many were
   * added.
   */
  remember(entries: readonly TakeEntry[]): number {
    const have = this.list();
    const ids = new Set(have.map((e) => e.txid));
    const add = entries.filter((e) => e.status === 'confirmed' && isTakeEntry(e) && !ids.has(e.txid) && !!ids.add(e.txid)).map((e) => ({ ...e, fromIndexer: true, payer: this.maker.toLowerCase() }));
    if (add.length) this.save([...have, ...add].sort(newestFirst));
    return add.length;
  }
  /**
   * Moves the status of the attempt `txid` when `from` allows it. Returns true when something
   * changed.
   */
  setStatus(txid: Hex, status: TakeStatus, from: readonly TakeStatus[], extra: Partial<Pick<TakeEntry, 'reason' | 'reasonText'>> = {}): boolean {
    const list = this.list();
    const i = list.findIndex((e) => e.txid === txid.toLowerCase());
    if (i < 0 || !from.includes(list[i]!.status) || list[i]!.status === status) return false;
    list[i] = { ...list[i]!, status, ...extra };
    this.save(list);
    return true;
  }
}

/** The store of a wallet without storage (not connected): memory only. */
export const memoryTakeStore = (network: string, maker: Hex): TakeStore => new TakeStore(null, network, maker);
