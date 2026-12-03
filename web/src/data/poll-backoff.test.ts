import { describe, expect, it } from 'vitest';
import { HttpIndexer } from './indexer';
import { POLL_BACKOFF_MAX_MS, PollBackoff, RETRY_AFTER_MAX_MS, readTrouble, recordRead } from './poll-backoff';

/** Ticks a loop every `ms` from `from` to `to` and returns the times it read. */
function reads(b: PollBackoff, ms: number, from: number, to: number, trouble: (t: number) => ReturnType<typeof readTrouble>, onRead: (t: number) => void = () => {}): number[] {
  const out: number[] = [];
  for (let t = from; t <= to; t += ms) {
    if (b.due(trouble(t), ms, t)) {
      out.push(t);
      onRead(t);
    }
  }
  return out;
}

describe('PollBackoff', () => {
  it('a healthy indexer: every tick reads', () => {
    const b = new PollBackoff(() => 1);
    expect(reads(b, 5_000, 5_000, 30_000, () => null)).toEqual([5_000, 10_000, 15_000, 20_000, 25_000, 30_000]);
  });

  it('each failed read doubles the wait, up to POLL_BACKOFF_MAX_MS; a success brings the normal interval back', () => {
    const b = new PollBackoff(() => 1);
    let trouble: { failedAt: number; retryUntil: number } | null = { failedAt: 0, retryUntil: 0 };
    let healthyFrom = Infinity;
    const got = reads(b, 5_000, 5_000, 400_000, (t) => (t >= healthyFrom ? null : trouble), (t) => {
      if (t < healthyFrom) trouble = { failedAt: t, retryUntil: 0 }; // every read fails
    });
    const gaps = got.slice(1).map((t, i) => t - got[i]!);
    expect(got[0]).toBe(10_000); // the first tick after the failure waits
    expect(gaps.slice(0, 4)).toEqual([20_000, 40_000, 60_000, 60_000]);
    expect(Math.max(...gaps)).toBe(POLL_BACKOFF_MAX_MS);

    healthyFrom = 400_000;
    const after = reads(b, 5_000, 400_000, 420_000, (t) => (t >= healthyFrom ? null : trouble));
    expect(after).toEqual([400_000, 405_000, 410_000, 415_000, 420_000]);
  });

  it('the jitter shortens the wait by at most a quarter and never below the normal interval', () => {
    const b = new PollBackoff(() => 0);
    const trouble = { failedAt: 0, retryUntil: 0 };
    expect(b.due(trouble, 5_000, 5_000)).toBe(false);
    expect(b.due(trouble, 5_000, 7_499)).toBe(false);
    expect(b.due(trouble, 5_000, 7_500)).toBe(true); // 10 s x 0.75
  });

  it('a longer Retry-After is waited out; a shorter one changes nothing', () => {
    const b = new PollBackoff(() => 1);
    expect(b.due({ failedAt: 0, retryUntil: 45_000 }, 5_000, 40_000)).toBe(false);
    expect(b.due({ failedAt: 0, retryUntil: 45_000 }, 5_000, 45_000)).toBe(true);
    const c = new PollBackoff(() => 1);
    expect(c.due({ failedAt: 0, retryUntil: 2_000 }, 5_000, 5_000)).toBe(false);
    expect(c.due({ failedAt: 0, retryUntil: 2_000 }, 5_000, 10_000)).toBe(true);
  });

  it('a Retry-After longer than the cap is waited out only up to the cap', () => {
    const base = 'https://capped.example';
    recordRead(base, true, 1_000, 86_400);
    expect(readTrouble(base)).toEqual({ failedAt: 1_000, retryUntil: 1_000 + RETRY_AFTER_MAX_MS });
    recordRead(base, false, 2_000);
    expect(readTrouble(base)).toBeNull();
  });

  it('a slow loop keeps its own interval: the wait never shortens it', () => {
    const b = new PollBackoff(() => 1);
    expect(b.due({ failedAt: 0, retryUntil: 0 }, 120_000, 120_000)).toBe(true); // 60 s cap, already passed
  });
});

describe('HttpIndexer records each read for the backoff', () => {
  const base = 'http://backoff.test';
  const answer = (status: number, headers: Record<string, string> = {}) => new Response(JSON.stringify({}), { status, headers: { 'content-type': 'application/json', ...headers } });
  const indexer = (respond: () => Response | Promise<Response>) => new HttpIndexer({ baseUrl: `${base}/`, fetch: (async () => respond()) as typeof fetch, maxRetries: 0, sleep: async () => {}, now: () => 1_000 });

  it('a 5xx, a 429 and a network error are failures; a 404 or a 200 clears them', async () => {
    await expect(indexer(() => answer(500)).health()).rejects.toThrow();
    expect(readTrouble(base)).toEqual({ failedAt: 1_000, retryUntil: 0 });
    await indexer(() => answer(200)).tokens();
    expect(readTrouble(base)).toBeNull();
    await expect(indexer(() => answer(429, { 'retry-after': '30' })).tokens()).rejects.toThrow();
    expect(readTrouble(base)).toEqual({ failedAt: 1_000, retryUntil: 31_000 });
    await expect(indexer(() => answer(404)).tokens()).rejects.toThrow();
    expect(readTrouble(base)).toBeNull();
    await expect(indexer(() => Promise.reject(new TypeError('fetch failed'))).tokens()).rejects.toThrow(/unreachable/);
    expect(readTrouble(`${base}//`)).not.toBeNull(); // the same base, spelled with slashes
    recordRead(base, false, 2_000);
    expect(readTrouble(base)).toBeNull();
  });
});
