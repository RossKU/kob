import { describe, expect, it } from 'vitest';
import type { HealthView } from '../../data/indexer-types';
import { assessIndexerHealth, formatLag, healthyLag, LAG_OK_SECONDS, LAG_STALE_SECONDS, LAG_WARN_SECONDS } from './health';

const view = (over: Partial<HealthView> = {}): HealthView => ({
  state: 'following', ok: true, network: 'testnet-10', cursor_daa: 100, node_daa: 100, lag_daa: 0, lag_seconds: 0, settle_depth_daa: 100, ...over,
});
const base = { error: null, configured: true, network: 'testnet-10' };

/** An older indexer's answer: no `lag_seconds` key at all. */
const older = (over: Partial<HealthView> = {}): HealthView => {
  const v = view(over) as Partial<HealthView>;
  delete v.lag_seconds;
  return v as HealthView;
};

describe('lag_seconds sent as null is unknown, never read from the node\'s DAA claim', () => {
  it('a current indexer that does not know its cursor time yet: no lag estimate, marked unknown', () => {
    const a = assessIndexerHealth({ ...base, health: view({ lag_seconds: null, lag_daa: 13_000 }) });
    expect(a.lagEstimate).toBeNull();
    expect(a.lagUnknown).toBe(true);
    const b = assessIndexerHealth({ ...base, health: older({ lag_daa: 13_000 }) });
    expect(b.lagEstimate).toBe(1_300);
    expect(b.lagUnknown).toBeUndefined();
  });
});

describe('assessIndexerHealth', () => {
  it('reports an unconfigured indexer as unknown, not as a failure', () => {
    expect(assessIndexerHealth({ ...base, health: null, configured: false })).toMatchObject({ level: 'unknown', code: 'not-configured', fresh: false });
  });

  it('is loading until the first answer, unreachable after a failure (even with an old answer)', () => {
    expect(assessIndexerHealth({ ...base, health: null }).code).toBe('loading');
    expect(assessIndexerHealth({ ...base, health: null, error: new Error('x') })).toMatchObject({ level: 'bad', code: 'unreachable' });
    expect(assessIndexerHealth({ ...base, health: view(), error: new Error('x') }).code).toBe('unreachable');
  });

  it('grades a following indexer by its lag at the exact thresholds', () => {
    expect(assessIndexerHealth({ ...base, health: view({ lag_seconds: 0 }) })).toMatchObject({ level: 'ok', fresh: true });
    expect(assessIndexerHealth({ ...base, health: view({ lag_seconds: LAG_WARN_SECONDS }) }).level).toBe('ok');
    expect(assessIndexerHealth({ ...base, health: view({ lag_seconds: LAG_WARN_SECONDS + 1 }) })).toMatchObject({ level: 'warn', code: 'lagging', fresh: false });
    expect(assessIndexerHealth({ ...base, health: view({ lag_seconds: LAG_STALE_SECONDS }) }).code).toBe('lagging');
    expect(assessIndexerHealth({ ...base, health: view({ lag_seconds: LAG_STALE_SECONDS + 1 }) })).toMatchObject({ level: 'bad', code: 'stale' });
    expect(assessIndexerHealth({ ...base, health: view({ lag_seconds: null }) }).level).toBe('ok');
  });

  it('a following indexer that says it is not ok (its chain authority failing) is lagging under the warning bound too', () => {
    expect(assessIndexerHealth({ ...base, health: view({ ok: false, lag_seconds: 20 }) })).toMatchObject({ level: 'warn', code: 'lagging', lagSeconds: 20, fresh: false, healthy: false });
    expect(assessIndexerHealth({ ...base, health: view({ ok: false, lag_seconds: LAG_WARN_SECONDS }) }).code).toBe('lagging');
    expect(assessIndexerHealth({ ...base, health: view({ ok: true, lag_seconds: 20 }) })).toMatchObject({ level: 'ok', code: 'ok', healthy: true });
    expect(assessIndexerHealth({ ...base, health: view({ ok: false, lag_seconds: 95 }) })).toMatchObject({ code: 'lagging', healthy: false });
    expect(assessIndexerHealth({ ...base, health: view({ ok: false, lag_seconds: LAG_STALE_SECONDS + 1 }) }).code).toBe('stale');
  });

  it('announces nothing until the indexer is more than 30 s behind, in every state', () => {
    expect(LAG_WARN_SECONDS).toBe(30);
    expect(assessIndexerHealth({ ...base, health: view({ lag_seconds: 30 }) })).toMatchObject({ level: 'ok', fresh: true });
    expect(assessIndexerHealth({ ...base, health: view({ lag_seconds: 31 }) })).toMatchObject({ level: 'warn', code: 'lagging' });
    // A follower that says catching_up / starting but is within 30 s is fine (seconds, else the
    // DAA lag at ~10 DAA per second).
    expect(assessIndexerHealth({ ...base, health: view({ state: 'catching_up', lag_seconds: 5, lag_daa: 52 }) })).toMatchObject({ level: 'ok', code: 'ok' });
    expect(assessIndexerHealth({ ...base, health: view({ state: 'catching_up', lag_seconds: 36 }) })).toMatchObject({ level: 'warn', code: 'catching-up' });
    // an older indexer that sends no lag_seconds at all is judged by its DAA lag
    expect(assessIndexerHealth({ ...base, health: older({ state: 'catching_up', lag_daa: 299 }) }).level).toBe('ok');
    expect(assessIndexerHealth({ ...base, health: older({ state: 'catching_up', lag_daa: 301 }) })).toMatchObject({ level: 'warn', code: 'catching-up' });
    expect(assessIndexerHealth({ ...base, health: view({ state: 'starting', lag_seconds: 12 }) }).level).toBe('ok');
    // a node outage or a gap is not a lag question: always announced
    expect(assessIndexerHealth({ ...base, health: view({ state: 'gap', lag_seconds: 1 }) }).level).toBe('bad');
  });

  it('the switches keep their 2 min bound: healthy up to LAG_OK_SECONDS, though announced from 30 s', () => {
    expect(LAG_OK_SECONDS).toBe(120);
    for (const h of [view({ lag_seconds: 120 }), view({ state: 'catching_up', lag_seconds: 90 }), older({ state: 'catching_up', lag_daa: 1199 }), view({ state: 'starting', lag_seconds: 60 })]) {
      const a = assessIndexerHealth({ ...base, health: h });
      expect(a.level, JSON.stringify(h)).toBe('warn');
      expect(a.healthy, JSON.stringify(h)).toBe(true);
      expect(healthyLag(a)).toBe(true);
    }
    for (const h of [view({ lag_seconds: 121 }), older({ state: 'catching_up', lag_daa: 1201 }), view({ state: 'gap', lag_seconds: 1 })]) {
      expect(assessIndexerHealth({ ...base, health: h }).healthy, JSON.stringify(h)).toBe(false);
    }
    expect(assessIndexerHealth({ ...base, health: null, error: new Error('x') }).healthy).toBe(false);
    // An assessment made without the field reads as its level.
    expect(healthyLag({ level: 'ok' })).toBe(true);
    expect(healthyLag({ level: 'warn' })).toBe(false);
  });

  it('maps the follower states', () => {
    expect(assessIndexerHealth({ ...base, health: view({ state: 'starting', lag_seconds: null, lag_daa: null }) })).toMatchObject({ level: 'warn', code: 'starting' });
    expect(assessIndexerHealth({ ...base, health: view({ state: 'catching_up', lag_seconds: LAG_WARN_SECONDS + 1 }) })).toMatchObject({ level: 'warn', code: 'catching-up', lagSeconds: LAG_WARN_SECONDS + 1 });
    expect(assessIndexerHealth({ ...base, health: view({ state: 'node_unavailable' }) })).toMatchObject({ level: 'bad', code: 'node-unavailable' });
    expect(assessIndexerHealth({ ...base, health: view({ state: 'gap' }) })).toMatchObject({ level: 'bad', code: 'gap' });
    expect(assessIndexerHealth({ ...base, health: view({ state: 'weird', ok: false }) })).toMatchObject({ level: 'warn', code: 'unknown-state' });
  });

  it('a hung follower (stale) and a stopped one are as unusable as an unreachable indexer (finding C-M1)', () => {
    // Still says following, a lag of 0, but no progress for 10 minutes.
    expect(assessIndexerHealth({ ...base, health: view({ ok: false, stale: true }) })).toMatchObject({ level: 'bad', code: 'hung', fresh: false });
    expect(assessIndexerHealth({ ...base, health: view({ state: 'catching_up', stale: true, lag_seconds: 3 }) })).toMatchObject({ level: 'bad', code: 'hung' });
    expect(assessIndexerHealth({ ...base, health: view({ state: 'stopped', ok: false, halt_reason: 'follower panicked' }) })).toMatchObject({ level: 'bad', code: 'stopped', fresh: false });
    // An older indexer sends no `stale`: absent is false.
    expect(assessIndexerHealth({ ...base, health: view() })).toMatchObject({ level: 'ok', code: 'ok' });
    expect(assessIndexerHealth({ ...base, health: view({ stale: false }) }).code).toBe('ok');
  });

  it('flags an indexer on another network (spelling differences do not count)', () => {
    expect(assessIndexerHealth({ ...base, health: view({ network: 'mainnet' }) })).toMatchObject({ level: 'bad', code: 'wrong-network' });
    expect(assessIndexerHealth({ ...base, health: view({ network: 'kaspa_testnet_10' }) }).code).toBe('ok');
  });
});

describe('formatLag', () => {
  it('picks a readable unit', () => {
    expect(formatLag(null)).toBe('-');
    expect(formatLag(4.4)).toBe('4 s');
    expect(formatLag(89)).toBe('89 s');
    expect(formatLag(180)).toBe('3 min');
    expect(formatLag(7200)).toBe('2 h');
    expect(formatLag(-3)).toBe('0 s');
  });
});
