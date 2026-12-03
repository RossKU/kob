// The backoff of the poll loops that read the indexer.
//
// HttpIndexer records the outcome of each read per base URL (`recordRead`). A failed read is a
// network error, a timeout, a 5xx or a 429. Any read the indexer answered otherwise clears it.
// While the indexer's latest outcome is a failure, each poll loop (`PollBackoff`) skips its ticks
// for a wait that doubles with each failure it sees, up to POLL_BACKOFF_MAX_MS, with jitter. A
// longer `Retry-After` the indexer sent is waited out, up to RETRY_AFTER_MAX_MS. The first tick after any read succeeded
// polls again at the normal interval. Healthy operation keeps every interval as it is. The gate of
// a view's loop is `usePollGate` (ui/kit/poll-gate.ts).

/** The longest wait of a poll loop after failed reads. */
export const POLL_BACKOFF_MAX_MS = 60_000;

/**
 * The longest `Retry-After` a poll loop waits out. The health probe is one of the loops, so a
 * longer wait would leave the page on old data with no sign for as long as an answer asked.
 */
export const RETRY_AFTER_MAX_MS = 300_000;

/** The indexer's latest read failed. */
export interface ReadTrouble {
  /** When it failed (ms). */
  failedAt: number;
  /** Until when the indexer asked not to be read (`Retry-After`, ms), else 0. */
  retryUntil: number;
}

const troubleByBase = new Map<string, ReadTrouble>();

/** The key of an indexer base URL, as HttpIndexer spells it. */
export const baseKey = (url: string): string => url.trim().replace(/\/+$/, '');

/**
 * Records the outcome of one read of the indexer at `base`. `failed` is a network error, a
 * timeout, a 5xx or a 429. `retryAfterSec` is the `Retry-After` of that answer.
 */
export function recordRead(base: string, failed: boolean, now: number, retryAfterSec?: number): void {
  const key = baseKey(base);
  if (!failed) {
    troubleByBase.delete(key);
    return;
  }
  const retryUntil = retryAfterSec !== undefined ? now + Math.min(retryAfterSec * 1000, RETRY_AFTER_MAX_MS) : 0;
  troubleByBase.set(key, { failedAt: now, retryUntil: Math.max(retryUntil, troubleByBase.get(key)?.retryUntil ?? 0) });
}

/** The indexer's latest read failed, or null. */
export function readTrouble(base: string): ReadTrouble | null {
  return troubleByBase.get(baseKey(base)) ?? null;
}

/**
 * One poll loop's backoff. It is pure apart from `random`. A failure it has not seen yet doubles
 * its wait. The wait counts from that failure.
 */
export class PollBackoff {
  private level = 0;
  private seen: number | null = null;
  private until = 0;

  constructor(private readonly random: () => number = Math.random) {}

  /** Whether the tick at `now` of a loop polling every `normalMs` reads. */
  due(trouble: ReadTrouble | null, normalMs: number, now: number): boolean {
    if (!trouble) {
      this.level = 0;
      this.seen = null;
      this.until = 0;
      return true;
    }
    if (trouble.failedAt !== this.seen) {
      this.seen = trouble.failedAt;
      this.level = Math.min(this.level + 1, 20);
      const wait = Math.min(POLL_BACKOFF_MAX_MS, normalMs * 2 ** this.level) * (0.75 + 0.25 * this.random());
      this.until = Math.max(trouble.failedAt + wait, trouble.retryUntil);
    }
    return now >= this.until;
  }
}
