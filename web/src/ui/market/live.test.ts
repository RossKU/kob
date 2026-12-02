import { afterEach, describe, expect, it, vi } from 'vitest';
import { DEBOUNCE_MS, HEAVY_REFRESH_GAP_MS, LiveGate, RESYNC_SPREAD_MS, liveMode, refetchDelay } from './live';
import { Throttle } from '../shell/status';

describe('liveMode', () => {
  it('is off without an indexer, live only while the socket is open, polling otherwise', () => {
    expect(liveMode(false, 'open')).toBe('off');
    expect(liveMode(true, 'open')).toBe('live');
    for (const s of ['idle', 'connecting', 'reconnecting', 'closed'] as const) expect(liveMode(true, s)).toBe('polling');
    expect(liveMode(true, null)).toBe('polling');
  });
});

describe('LiveGate (a hidden tab does not refetch)', () => {
  it('a shown page refreshes on every notice', () => {
    const g = new LiveGate(true);
    expect(g.notice(false)).toBe(true);
    expect(g.notice(true)).toBe(true);
    expect(g.shown(true)).toBeNull(); // nothing missed
  });

  it('a hidden page skips the notices and refreshes ONCE when shown again', () => {
    const g = new LiveGate(true);
    expect(g.shown(false)).toBeNull();
    for (let i = 0; i < 50; i++) expect(g.notice(false)).toBe(false);
    expect(g.shown(true)).toEqual({ full: false });
    expect(g.shown(true)).toBeNull(); // only once
    expect(g.notice(false)).toBe(true);
  });

  it('a reorg or resync missed while hidden makes the refresh on show a full one', () => {
    const g = new LiveGate(false);
    g.notice(false);
    g.notice(true);
    g.notice(false);
    expect(g.shown(true)).toEqual({ full: true });
  });

  it('hidden with nothing missed: no refresh when shown', () => {
    const g = new LiveGate(false);
    expect(g.shown(true)).toBeNull();
  });
});

describe('refetchDelay (the refetch after a reconnect is spread)', () => {
  it('a notice waits the debounce; the resync of a reconnect a random part of RESYNC_SPREAD_MS more', () => {
    expect(refetchDelay(false, () => 0.99)).toBe(DEBOUNCE_MS);
    expect(refetchDelay(true, () => 0)).toBe(DEBOUNCE_MS);
    expect(refetchDelay(true, () => 0.5)).toBe(DEBOUNCE_MS + RESYNC_SPREAD_MS / 2);
    expect(refetchDelay(true, () => 0.9999)).toBeLessThan(DEBOUNCE_MS + RESYNC_SPREAD_MS);
    expect(RESYNC_SPREAD_MS).toBeGreaterThanOrEqual(3_000);
  });
});

describe('the heavier parts of a busy market (HEAVY_REFRESH_GAP_MS)', () => {
  afterEach(() => vi.useRealTimers());

  it('a notice every second reads them every 5 s, and once more after the last notice', () => {
    vi.useFakeTimers({ now: 0 });
    const reads: number[] = [];
    const t = new Throttle(() => reads.push(Date.now()), HEAVY_REFRESH_GAP_MS);
    for (let s = 0; s <= 12; s++) {
      t.call(); // the debounced refresh of a notice burst
      vi.advanceTimersByTime(1000);
    }
    vi.advanceTimersByTime(60_000);
    expect(HEAVY_REFRESH_GAP_MS).toBe(5000);
    expect(reads).toEqual([0, 5000, 10_000, 15_000]); // the last one is the trailing read
  });
});
