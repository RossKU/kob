// Standalone mode end to end below the UI: the mode switch (settings, indexer health), the node's
// blocks read into a partial book that lists only what the node confirms, fills followed into
// trades and figures, and the indexer views the rest of the app reads (the book check included).
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { loadKobNode } from '../kob/wasm.node';
import { snapshotFromOrderView, type OrderSnapshot } from '../kob/cancel';
import { confirmSnapshotsOnNode } from '../kob/node-verify';
import type { OrderState, TokenUtxo, TxJson } from '../kob/types';
import { FakeChain, KEEPER, MAKER, OTHER, goldenTx, placeGolden, testAddress } from '../testing/chain-fixtures';
import { assessIndexerHealth } from '../ui/shell/health';
import type { StreamBlock } from './block-stream';
import type { IndexerApi } from './indexer';
import type { BookOrderView, HealthView, LevelView } from './indexer-types';
import { IndexerError } from './indexer';
import { ENTER_CHECK_MS, LAG_RETURN_SECONDS, MIN_AUTO_MS, LAG_SWITCH_SECONDS, RECHECK_MS, RETURN_CHECK_MS, StandaloneController, VERIFY_DELAY_MS, isIndexerDown, modeIndexer, type StandalonePrefs } from './standalone';
import { StreamBook, bookViewOf, listingOf, MIN_ORDER_VALUE_SOMPI, orderViewOf, tokensViewOf } from './stream-book';

const kob = loadKobNode();
const TOKEN = '70'.repeat(32);
const EMPTY = { address: null, amount: '0', scriptPublicKey: '', blockDaaScore: '0', isCoinbase: false, covenantId: null };
const asAnnounced = (tx: TxJson): TxJson => ({ ...tx, inputs: tx.inputs.map((i) => ({ ...i, utxo: { ...EMPTY } })) });
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
const health = (state: string): HealthView => ({ state, ok: true, network: 'testnet-10', cursor_daa: 1, node_daa: 1, lag_daa: 0, lag_seconds: 0, settle_depth_daa: 100 });
const lagged = (sec: number): HealthView => ({ ...health('following'), lag_seconds: sec, lag_daa: sec * 10 });
const assess = (h: HealthView) => assessIndexerHealth({ health: h, error: null, configured: true, network: 'testnet-10' });
const bad = assessIndexerHealth({ health: null, error: new Error('down'), configured: true, network: 'testnet-10' });
const good = assessIndexerHealth({ health: health('following'), error: null, configured: true, network: 'testnet-10' });

/** The resting order a golden batch leg spends, as the book holds it. */
function legSnapshot(name: string): OrderSnapshot {
  const l = (goldenTx(name).request as unknown as { legs: { kind: string; order: { transactionId: string; index: number; amount: string; covenantId: string; blockDaaScore: string; state: Record<string, string> }; custody?: TokenUtxo | null }[] }).legs[0]!;
  return {
    covenantId: l.order.covenantId,
    order: { ...l.order, state: { kind: l.kind === 'ask' ? 'KobAsk' : 'KobBid', state: l.order.state } as unknown as OrderState },
    custody: l.custody ?? null, strays: [], refundDueDaa: null, deadline: null, source: 'chain',
  };
}

function harness(prefs: Partial<StandalonePrefs> = {}) {
  const chain = new FakeChain();
  const subs: { onBlock: (b: StreamBlock) => void; onGap?: (() => void) | undefined }[] = [];
  const node = {
    getUtxosByAddresses: (a: string[]) => chain.getUtxosByAddresses(a),
    subscribeBlocks: vi.fn(async (onBlock: (b: StreamBlock) => void, onGap?: () => void) => {
      const s = { onBlock, onGap };
      subs.push(s);
      return { close: async () => void subs.splice(subs.indexOf(s), 1) };
    }),
  };
  let answer: HealthView | Error = new Error('down');
  const real = { health: vi.fn(async () => (answer instanceof Error ? Promise.reject(answer) : answer)) };
  const c = new StandaloneController({ kob, node, toAddress: testAddress, network: 'testnet-10', indexer: real, prefs });
  let n = 0;
  const block = (txs: TxJson[], daa = 1_000n): void => {
    const b: StreamBlock = { hash: (++n).toString(16).padStart(64, '0'), daaScore: daa, timestampMs: Date.now(), transactions: txs.map(asAnnounced) };
    for (const s of [...subs]) s.onBlock(b);
  };
  return { c, chain, node, real, subs, block, setHealth: (h: HealthView | Error) => void (answer = h) };
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date('2026-11-05T12:00:00Z'));
});
afterEach(() => vi.useRealTimers());

describe('the mode', () => {
  it('starts when the indexer stays bad (asked once more), ends when it stays usable (asked once more)', async () => {
    const h = harness();
    h.c.report(bad);
    expect(h.c.state.active).toBe(false);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.real.health).toHaveBeenCalledTimes(1);
    expect(h.c.state).toMatchObject({ active: true, reason: 'auto', phase: 'live', sinceMs: Date.parse('2026-11-05T12:00:01.000Z') });
    expect(h.node.subscribeBlocks).toHaveBeenCalledTimes(1);
    h.setHealth(health('following'));
    h.c.report(good);
    expect(h.c.state.active).toBe(true);
    await vi.advanceTimersByTimeAsync(RETURN_CHECK_MS + 10);
    // not before MIN_AUTO_MS after it started
    expect(h.c.state.active).toBe(true);
    await vi.advanceTimersByTimeAsync(MIN_AUTO_MS);
    expect(h.c.state).toMatchObject({ active: false, reason: null, phase: 'off' });
    expect(h.subs).toHaveLength(0);
  });

  it('an indexer that goes up and down every 10 s switches the page at most twice a minute each way', async () => {
    const h = harness();
    let starts = 0;
    let was = false;
    h.c.subscribe((s) => {
      if (s.active && !was) starts++;
      was = s.active;
    });
    for (let t = 0; t < 3_600_000; t += 10_000) {
      const up = (t / 10_000) % 2 === 1;
      h.setHealth(up ? health('following') : new Error('down'));
      h.c.report(up ? good : bad);
      await vi.advanceTimersByTimeAsync(10_000);
    }
    expect(starts).toBeGreaterThan(0);
    expect(starts).toBeLessThanOrEqual(120);
  });

  it('re-entries back off: each one soon after an exit stays twice as long, up to 5 min; 10 calm minutes reset it', async () => {
    const h = harness();
    const stays: number[] = [];
    let since = 0;
    let was = false;
    h.c.subscribe((s) => {
      if (s.active && !was) since = Date.now();
      if (!s.active && was) stays.push(Date.now() - since);
      was = s.active;
    });
    for (let t = 0; t < 3_600_000; t += 10_000) {
      const up = (t / 10_000) % 2 === 1;
      h.setHealth(up ? health('following') : new Error('down'));
      h.c.report(up ? good : bad);
      await vi.advanceTimersByTimeAsync(10_000);
    }
    // a 10 s flap: about 13 entries in the hour instead of 90 (each entry is one block subscription and
    // up to 20 node reads of the carried orders)
    expect(stays.length).toBeLessThanOrEqual(15);
    expect(stays[0]).toBeGreaterThanOrEqual(MIN_AUTO_MS);
    expect(stays[1]).toBeGreaterThanOrEqual(2 * MIN_AUTO_MS);
    expect(stays[2]).toBeGreaterThanOrEqual(4 * MIN_AUTO_MS);
    expect(Math.min(...stays.slice(5))).toBeGreaterThanOrEqual(300_000);
    expect(Math.max(...stays)).toBeLessThan(300_000 + 30_000);
    // 10 calm minutes: the next stay is the first one's again
    h.setHealth(health('following'));
    h.c.report(good);
    await vi.advanceTimersByTimeAsync(400_000);
    expect(h.c.state.active).toBe(false);
    await vi.advanceTimersByTimeAsync(600_000);
    const n = stays.length;
    h.setHealth(new Error('down'));
    h.c.report(bad);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state.active).toBe(true);
    h.setHealth(health('following'));
    for (let t = 0; t < 60_000 && h.c.state.active; t += 5_000) {
      h.c.report(good);
      await vi.advanceTimersByTimeAsync(5_000);
    }
    expect(stays.length).toBe(n + 1);
    expect(stays[n]).toBeLessThan(2 * MIN_AUTO_MS);
  });

  it('a flickering indexer does not end the mode: a bad look before the second one keeps it', async () => {
    const h = harness();
    h.c.report(bad);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    h.c.report(good);
    h.c.report(bad);
    h.setHealth(health('following'));
    await vi.advanceTimersByTimeAsync(RETURN_CHECK_MS + 10);
    expect(h.c.state.active).toBe(true);
    // the mode looks at the indexer itself: usable twice in a row, it ends without the status poll
    // (once MIN_AUTO_MS has passed)
    await vi.advanceTimersByTimeAsync(MIN_AUTO_MS + 5_000 + RETURN_CHECK_MS + 10);
    expect(h.c.state.active).toBe(false);
  });

  it('the first market read that finds the indexer down starts it and is answered from it; a refusal or a missing route does not', async () => {
    const h = harness();
    const down = new IndexerError('http', 503, 'unavailable', 'down');
    const real = {
      health: vi.fn(async () => Promise.reject(down)),
      book: vi.fn(async () => Promise.reject(down)),
      stats: vi.fn(async () => Promise.reject(new IndexerError('http', 404, 'not_found', 'no such token'))),
    } as unknown as IndexerApi;
    const ix = modeIndexer(real, h.c);
    await expect(ix.stats(TOKEN)).rejects.toMatchObject({ status: 404 });
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state.active).toBe(false);
    const p = ix.book(TOKEN);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    await expect(p).resolves.toMatchObject({ asks: [], bids: [] });
    expect(h.c.state).toMatchObject({ active: true, reason: 'auto' });
    expect(isIndexerDown(down)).toBe(true);
    expect(isIndexerDown(new IndexerError('aborted', 0, 'aborted', 'cancelled'))).toBe(false);
    expect(isIndexerDown(new IndexerError('http', 429, 'rate_limited', 'slow down'))).toBe(false);
  });

  it('a blip does not start it: the indexer answers the second look', async () => {
    const h = harness();
    h.c.report(bad);
    h.setHealth(health('following'));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state.active).toBe(false);
    // a usable report in between cancels the look
    h.setHealth(new Error('down'));
    h.c.report(bad);
    h.c.report(good);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state.active).toBe(false);
  });

  it('without automatic fallback it never starts by itself', async () => {
    const h = harness({ auto: false });
    h.c.report(bad);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS * 3);
    expect(h.c.state.active).toBe(false);
  });

  it('without automatic return it stays and says the indexer is back; the user switches back', async () => {
    const h = harness({ autoReturn: false });
    h.c.report(bad);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    h.c.report(good);
    expect(h.c.state).toMatchObject({ active: true, indexerBack: true });
    h.c.report(bad);
    expect(h.c.state.indexerBack).toBe(false);
    h.c.report(good);
    h.c.returnToIndexer();
    expect(h.c.state.active).toBe(false);
  });

  it('switched on in Settings: on from the start, the indexer reports change nothing, health is not routed to the indexer; switched off it ends', async () => {
    const h = harness({ manual: true });
    expect(h.c.state).toMatchObject({ active: true, reason: 'manual' });
    h.c.report(good);
    expect(h.c.state.active).toBe(true);
    const real = { health: vi.fn(async () => health('following')), book: vi.fn() } as unknown as IndexerApi;
    const ix = modeIndexer(real, h.c);
    await expect(ix.health()).rejects.toThrow(/Standalone mode/);
    expect((real.health as unknown as ReturnType<typeof vi.fn>)).not.toHaveBeenCalled();
    await ix.book(TOKEN);
    expect(real.book).not.toHaveBeenCalled();
    h.c.setPrefs({ manual: false });
    expect(h.c.state.active).toBe(false);
    await ix.health();
    expect(real.health).toHaveBeenCalledTimes(1);
  });

  it('routes to the indexer while the mode is off, to the standalone views (unavailable where the indexer is needed) while on', async () => {
    const h = harness();
    const real = { book: vi.fn(async () => ({ asks: [], bids: [] })), pairs: vi.fn(), health: vi.fn(async () => health('following')) } as unknown as IndexerApi;
    const ix = modeIndexer(real, h.c);
    await ix.book(TOKEN);
    expect(real.book).toHaveBeenCalledTimes(1);
    h.c.setPrefs({ manual: true });
    await expect(ix.pairs()).rejects.toMatchObject({ code: 'standalone_mode' });
    await expect(ix.allOrders({ maker: 'aa'.repeat(32) })).rejects.toMatchObject({ code: 'standalone_mode' });
    await expect(ix.order('bb'.repeat(32))).rejects.toMatchObject({ code: 'standalone_mode' });
    expect((await ix.book(TOKEN)).asks).toEqual([]);
    expect(real.book).toHaveBeenCalledTimes(1);
  });

  it('a hung follower (stale) and a stopped one start it as a down indexer does (finding C-M1)', async () => {
    for (const h0 of [{ ...health('following'), ok: false, stale: true }, { ...health('stopped'), ok: false, halt_reason: 'follower died' }] as HealthView[]) {
      const h = harness();
      h.setHealth(h0);
      h.c.report(assess(h0));
      await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
      expect(h.c.state).toMatchObject({ active: true, reason: 'auto' });
      h.c.dispose();
    }
  });
});

describe('an indexer that falls behind the chain', () => {
  it('over the threshold switches (the second look agrees), and says it is behind', async () => {
    const h = harness();
    h.setHealth(lagged(LAG_SWITCH_SECONDS + 60));
    h.c.report(assess(lagged(LAG_SWITCH_SECONDS + 60)));
    expect(h.c.state.active).toBe(false);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state).toMatchObject({ active: true, reason: 'auto', behind: true });
  });

  it('a lag given in DAA only counts (10 DAA per second); at the threshold it does not switch', async () => {
    const h = harness();
    // an older indexer: no lag_seconds key at all
    const daaOnly = (sec: number, state = 'following'): HealthView => {
      const { lag_seconds: _gone, ...rest } = health(state);
      return { ...rest, lag_daa: sec * 10 } as HealthView;
    };
    h.setHealth(daaOnly(LAG_SWITCH_SECONDS));
    h.c.report(assess(daaOnly(LAG_SWITCH_SECONDS)));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS * 3);
    expect(h.c.state.active).toBe(false);
    h.setHealth(daaOnly(LAG_SWITCH_SECONDS + 30, 'catching_up'));
    h.c.report(assess(daaOnly(LAG_SWITCH_SECONDS + 30, 'catching_up')));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state).toMatchObject({ active: true, behind: true });
  });

  it('a second look that finds it caught up cancels the switch', async () => {
    const h = harness();
    h.setHealth(lagged(0));
    h.c.report(assess(lagged(500)));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state.active).toBe(false);
  });

  it('returns only once caught up, on two looks; in between it stays (no flapping)', async () => {
    const h = harness();
    h.setHealth(lagged(500));
    h.c.report(assess(lagged(500)));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state.active).toBe(true);
    // under the switch threshold but over the return bound: stays, however long
    h.setHealth(lagged(LAG_SWITCH_SECONDS - 10));
    h.c.report(assess(lagged(LAG_SWITCH_SECONDS - 10)));
    await vi.advanceTimersByTimeAsync(RETURN_CHECK_MS * 6);
    expect(h.c.state.active).toBe(true);
    // caught up once, then behind again: the two looks start over
    h.setHealth(lagged(LAG_RETURN_SECONDS - 5));
    h.c.report(assess(lagged(LAG_RETURN_SECONDS - 5)));
    h.setHealth(lagged(LAG_SWITCH_SECONDS - 10));
    await vi.advanceTimersByTimeAsync(RETURN_CHECK_MS + 10);
    expect(h.c.state.active).toBe(true);
    // caught up on two looks in a row: it ends (once MIN_AUTO_MS has passed)
    h.setHealth(lagged(LAG_RETURN_SECONDS - 5));
    await vi.advanceTimersByTimeAsync(RETURN_CHECK_MS * 3 + MIN_AUTO_MS);
    expect(h.c.state).toMatchObject({ active: false, behind: false });
  });

  it('a steady 30 s cursor age (a host clock that runs fast) still lets an automatic mode end', async () => {
    expect(LAG_RETURN_SECONDS).toBe(100);
    expect(LAG_SWITCH_SECONDS).toBe(120);
    const h = harness();
    h.setHealth(lagged(500));
    h.c.report(assess(lagged(500)));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state.active).toBe(true);
    h.setHealth(lagged(30));
    h.c.report(assess(lagged(30)));
    await vi.advanceTimersByTimeAsync(RETURN_CHECK_MS * 3 + MIN_AUTO_MS);
    expect(h.c.state).toMatchObject({ active: false, behind: false });
  });

  it("a steady lag of 90 s (kobd's lasting keep-up tolerance) ends an automatic mode; one of 110 s does not (finding R6B-M1)", async () => {
    for (const [sec, ends] of [[90, true], [110, false]] as const) {
      const h = harness();
      h.setHealth(lagged(130));
      h.c.report(assess(lagged(130)));
      await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
      expect(h.c.state).toMatchObject({ active: true, reason: 'auto', behind: true });
      // the status poll every 15 s for 10 minutes, the mode's own looks in between
      h.setHealth(lagged(sec));
      for (let t = 0; t < 600_000; t += 15_000) {
        h.c.report(assess(lagged(sec)));
        await vi.advanceTimersByTimeAsync(15_000);
      }
      expect(h.c.state.active).toBe(!ends);
      h.c.dispose();
    }
  });

  /** Entries and time in the mode while `lagAt(t)` drives the status poll every 15 s for `ms`. */
  async function lagRun(lagAt: (t: number) => number, ms: number): Promise<{ starts: number; onMs: number }> {
    const h = harness();
    let starts = 0;
    let since = 0;
    let onMs = 0;
    let was = false;
    h.c.subscribe((s) => {
      if (s.active && !was) (starts++, (since = Date.now()));
      if (!s.active && was) onMs += Date.now() - since;
      was = s.active;
    });
    for (let t = 0; t < ms; t += 5_000) {
      // the mode's own looks see the lag of the moment; the status poll reports every 15 s
      h.setHealth(lagged(lagAt(t)));
      if (t % 15_000 === 0) h.c.report(assess(lagged(lagAt(t))));
      await vi.advanceTimersByTimeAsync(5_000);
    }
    if (was) onMs += Date.now() - since;
    h.c.dispose();
    return { starts, onMs };
  }

  it('a node that spends its whole budget on climbs (lag 90 s, a 16 s spell at 130 s every 10 minutes) holds a tab in the mode about 6 % of the time, not half', async () => {
    const r = await lagRun((t) => (t % 600_000 >= 300_000 && t % 600_000 < 316_000 ? 130 : 90), 7_200_000);
    expect(r.starts).toBe(12);
    // each stay is the fixed shortest one, plus the second look: no back-off for a lag entry
    expect(r.onMs).toBeLessThanOrEqual(12 * (MIN_AUTO_MS + RETURN_CHECK_MS + 10_000));
    expect(r.onMs / 7_200_000).toBeLessThan(0.07);
  });

  it('a lag that wanders between 95 s and 125 s every 15 s: each entry ends at the fixed shortest stay, at most one a minute', async () => {
    const r = await lagRun((t) => (Math.floor(t / 15_000) % 2 === 0 ? 125 : 95), 3_600_000);
    expect(r.starts).toBeGreaterThan(1);
    expect(r.starts).toBeLessThanOrEqual(60);
  });

  it('an indexer that goes down keeps its back-off, and a lag entry in between does not reset or raise it', async () => {
    const h = harness();
    const stays: number[] = [];
    let since = 0;
    let was = false;
    h.c.subscribe((s) => {
      if (s.active && !was) since = Date.now();
      if (!s.active && was) stays.push(Date.now() - since);
      was = s.active;
    });
    const cycle = async (down: boolean) => {
      h.setHealth(down ? new Error('down') : lagged(130));
      h.c.report(down ? bad : assess(lagged(130)));
      await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
      h.setHealth(health('following'));
      for (let t = 0; t < 400_000 && h.c.state.active; t += 5_000) {
        h.c.report(good);
        await vi.advanceTimersByTimeAsync(5_000);
      }
    };
    await cycle(true);
    await cycle(true);
    await cycle(false);
    await cycle(true);
    expect(stays).toHaveLength(4);
    expect(stays[1]).toBeGreaterThanOrEqual(2 * MIN_AUTO_MS);
    expect(stays[2]).toBeLessThan(2 * MIN_AUTO_MS);
    expect(stays[3]).toBeGreaterThanOrEqual(4 * MIN_AUTO_MS);
  });

  it('lag_seconds sent as null (the cursor time not known yet) neither starts nor ends the mode, whatever the DAA lag claims', async () => {
    const h = harness();
    const unknown = { ...health('following'), lag_seconds: null, lag_daa: 13_000 } as HealthView;
    h.setHealth(unknown);
    h.c.report(assess(unknown));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS * 3);
    expect(h.c.state.active).toBe(false);
    // in an automatic mode it does not end on it
    h.setHealth(lagged(500));
    h.c.report(assess(lagged(500)));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state.active).toBe(true);
    h.setHealth(unknown);
    for (let t = 0; t < 120_000; t += 15_000) {
      h.c.report(assess(unknown));
      await vi.advanceTimersByTimeAsync(15_000);
    }
    expect(h.c.state.active).toBe(true);
  });

  it('with automatic fallback off it never switches on lag', async () => {
    const h = harness({ auto: false });
    h.setHealth(lagged(900));
    h.c.report(assess(lagged(900)));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS * 5);
    expect(h.c.state.active).toBe(false);
  });

  it('an indexer that is down is not "behind"', async () => {
    const h = harness();
    h.c.report(bad);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state).toMatchObject({ active: true, behind: false });
  });

  it('the reason follows the indexer while the mode is on: behind, then down, then behind again', async () => {
    const h = harness();
    h.setHealth(lagged(500));
    h.c.report(assess(lagged(500)));
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 10);
    expect(h.c.state).toMatchObject({ active: true, behind: true });
    h.c.report(bad);
    expect(h.c.state).toMatchObject({ active: true, behind: false });
    h.c.report(assess(lagged(LAG_SWITCH_SECONDS - 10)));
    expect(h.c.state).toMatchObject({ active: true, behind: true });
  });
});

describe('the book from the node', () => {
  it('lists a placement seen in a block once the node holds it; the book check confirms the view it gives', async () => {
    const h = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    const ask = placeGolden(kob, 'create.ask');
    const bid = placeGolden(kob, 'create.bid');
    h.block([ask.signed.tx, bid.signed.tx]);
    await vi.advanceTimersByTimeAsync(10);
    // seen, not yet on the node: not listed
    expect(h.c.bookView(TOKEN).asks).toEqual([]);
    h.chain.applyTx(ask.signed.tx);
    h.chain.applyTx(bid.signed.tx);
    await vi.advanceTimersByTimeAsync(VERIFY_DELAY_MS + 10);
    const book = h.c.bookView(TOKEN);
    expect(book.asks.map((r) => (r as BookOrderView).covenant_id)).toEqual([ask.recovered[0]!.covenantId]);
    expect(book.bids.map((r) => (r as BookOrderView).covenant_id)).toEqual([bid.recovered[0]!.covenantId]);
    expect(book.asks[0]).toMatchObject({ price: '250000000', amount_left: '10000', amount_estimated: false, scale: 1000, cur_value: '1000000000' });
    expect((book.bids[0] as BookOrderView).amount_estimated).toBe(true);
    expect(h.c.state.orders).toBe(2);
    // the order view the book check reads becomes the snapshot it confirms on the node, exactly
    const view = h.c.orderView(ask.recovered[0]!.covenantId)!;
    const snap = snapshotFromOrderView(view);
    const [confirmed] = await confirmSnapshotsOnNode(kob, h.chain, [{ ...snap, strays: [] }], testAddress);
    expect(confirmed).toMatchObject({ covenantId: ask.recovered[0]!.covenantId, custody: { state: { amount: '10000' } } });
    // the token list: one token with an ask and a bid, no decimals of its own
    expect(h.c.tokensView()).toEqual([expect.objectContaining({ covenant_id: TOKEN, open_asks: 1, open_bids: 1, decimals: null, scale: null, template_hash: '173ca6a796c2c05f171c31b9a73aaca161a3226a9e8f57d2f3d833ff18dbe41b' })]);
    // aggregated: levels
    expect((h.c.bookView(TOKEN, { aggregate: true }).asks[0] as LevelView)).toMatchObject({ price: '250000000', amount: '10000', orders: 1, scale: 1000 });
  });

  it('placements in consecutive blocks are checked on the node together, at most once a second', async () => {
    const h = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    const reads = vi.spyOn(h.node, 'getUtxosByAddresses');
    const placed = [MAKER, OTHER, KEEPER].flatMap((k) => [placeGolden(kob, 'create.ask', k), placeGolden(kob, 'create.bid', k)]);
    for (const p of placed) h.chain.applyTx(p.signed.tx);
    for (const p of placed) {
      h.block([p.signed.tx]);
      await vi.advanceTimersByTimeAsync(100);
    }
    await vi.advanceTimersByTimeAsync(VERIFY_DELAY_MS + 1_500);
    expect(h.c.state.orders).toBe(6);
    expect(reads.mock.calls.length).toBeLessThanOrEqual(2);
  });

  it('a placement the node never shows is dropped after a few looks', async () => {
    const h = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    const ask = placeGolden(kob, 'create.ask');
    h.block([ask.signed.tx]);
    await vi.advanceTimersByTimeAsync(VERIFY_DELAY_MS + 2_000 + 4_000 + 8_000 + 16_000 + 2_000);
    expect(h.c.orderView(ask.recovered[0]!.covenantId)).toBeNull();
    // seen in a later block (the same transaction): not read twice
    h.chain.applyTx(ask.signed.tx);
    h.block([ask.signed.tx]);
    await vi.advanceTimersByTimeAsync(VERIFY_DELAY_MS + 10);
    expect(h.c.bookView(TOKEN).asks).toEqual([]);
  });

  it('follows a fill: the continuation replaces the order, the fill becomes a trade once the node shows its transaction', async () => {
    const h = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    const ask = legSnapshot('take.ask.partial');
    h.c.adopt([ask], 1_000n);
    expect(h.c.bookView(TOKEN).asks).toHaveLength(1);
    const take = clone(goldenTx('take.ask.partial').signed.tx) as TxJson;
    h.block([take], 1_200n);
    await vi.advanceTimersByTimeAsync(10);
    // the continuation waits for the node; the spent order is gone
    expect(h.c.bookView(TOKEN).asks).toEqual([]);
    h.chain.applyTx(take);
    await vi.advanceTimersByTimeAsync(VERIFY_DELAY_MS + 10);
    expect(h.c.bookView(TOKEN).asks[0]).toMatchObject({ covenant_id: ask.covenantId, amount_left: '6000', status: 'partial' });
    const trades = h.c.tradesView(TOKEN);
    expect(trades.price_basis).toBe('1000');
    expect(trades.items).toEqual([expect.objectContaining({ txid: take.id, price: '250000000', amount: '4000', quote: '1000000000', side: 'buy', fills: 1 })]);
    const stats = h.c.statsView(TOKEN);
    expect(stats).toMatchObject({ last: '250000000', last_side: 'buy', trades_24h: 1, volume_24h: '4000', best_ask: '250000000', best_bid: null, open_asks: 1 });
    const candles = h.c.candlesView(TOKEN, { interval: '1m' });
    expect(candles.items).toEqual([expect.objectContaining({ o: '250000000', c: '250000000', volume: '4000', trades: 1 })]);
    expect(h.c.depthView(TOKEN).asks[0]).toMatchObject({ price: '250000000', amount: '6000', cum_quote: '1500000000' });
  });

  it('a confirmed order the node no longer holds (a spend the stream missed) leaves at the next recheck', async () => {
    const h = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    const ask = placeGolden(kob, 'create.ask');
    h.chain.applyTx(ask.signed.tx);
    h.block([ask.signed.tx]);
    await vi.advanceTimersByTimeAsync(VERIFY_DELAY_MS + 10);
    expect(h.c.bookView(TOKEN).asks).toHaveLength(1);
    // spent elsewhere: gone from the UTXO set
    h.chain.applyTx({ ...ask.signed.tx, id: 'cd'.repeat(32), inputs: [{ ...ask.signed.tx.inputs[0]!, transactionId: ask.signed.tx.id, index: ask.recovered[0]!.output }], outputs: [] });
    await vi.advanceTimersByTimeAsync(RECHECK_MS + 6_000);
    expect(h.c.bookView(TOKEN).asks).toEqual([]);
  });

  it('the wallet own orders: resolved receipts are listed at once and offered to the own-order check', async () => {
    const h = harness({ manual: true });
    const own = legSnapshot('take.ask.partial');
    h.c.adopt([own], 1_000n);
    const maker = (own.order.state.state as unknown as { maker: string }).maker;
    expect(h.c.ownOrders(maker, TOKEN).map((v) => v.covenant_id)).toEqual([own.covenantId]);
    expect(h.c.ownOrders('aa'.repeat(32))).toEqual([]);
    expect(h.c.orderView(own.covenantId)!.origin).toBe('receipt');
  });

  it('leaving the mode forgets everything: a new mode starts empty', async () => {
    const h = harness({ manual: true });
    h.c.adopt([legSnapshot('take.ask.partial')], 1_000n);
    h.c.setPrefs({ manual: false });
    h.c.setPrefs({ manual: true });
    expect(h.c.bookView(TOKEN).asks).toEqual([]);
  });

  it('answers the previous transactions of the blocks it read, with no node request of its own', async () => {
    const h = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    const reads = vi.spyOn(h.node, 'getUtxosByAddresses');
    const ask = placeGolden(kob, 'create.ask');
    const ix = modeIndexer({ health: async () => health('following') } as unknown as IndexerApi, h.c);
    const unseen = 'ab'.repeat(32);
    await expect(ix.txs!([ask.txid, unseen])).resolves.toEqual({ txs: {}, missing: { [ask.txid]: expect.objectContaining({ code: 'not_seen' }), [unseen]: expect.objectContaining({ code: 'not_seen' }) } });
    h.block([ask.signed.tx]);
    await vi.advanceTimersByTimeAsync(0);
    const before = reads.mock.calls.length;
    const answer = await ix.txs!([ask.txid]);
    expect(answer.missing).toEqual({});
    expect(kob.prevOutput(answer.txs[ask.txid]!, 0).transactionId).toBe(ask.txid);
    // the answer reads the node for nothing
    expect(reads.mock.calls.length).toBe(before);
    // a transaction under an id never changes, so it is kept when the mode ends and starts again
    h.c.setPrefs({ manual: false });
    h.c.setPrefs({ manual: true });
    expect(Object.keys((await ix.txs!([ask.txid])).txs)).toEqual([ask.txid]);
  });

  it("keeps only the transactions it reads as KOB, and the connected key's apart from the others", async () => {
    const h = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    h.c.setOwnKey(MAKER.pk.toUpperCase());
    const note = vi.spyOn(h.c.prevTxs, 'note');
    const mine = placeGolden(kob, 'create.ask');
    const theirs = placeGolden(kob, 'create.bid', OTHER);
    // Any other traffic with an output spent without a signature, here a P2SH payment.
    const other: TxJson = { ...theirs.signed.tx, id: 'ab'.repeat(32), payload: '', outputs: [{ value: '100000000', scriptPublicKey: `0000aa20${'cc'.repeat(32)}87`, covenant: null }] };
    h.block([other, mine.signed.tx, theirs.signed.tx]);
    await vi.advanceTimersByTimeAsync(0);
    expect(note.mock.calls.map(([tx, tier]) => [tx.id, tier])).toEqual([
      [mine.txid, 'own'],
      [theirs.txid, 'tracked'],
    ]);
    const ix = modeIndexer({ health: async () => health('following') } as unknown as IndexerApi, h.c);
    const answer = await ix.txs!([mine.txid, theirs.txid, other.id]);
    expect(Object.keys(answer.txs).sort()).toEqual([mine.txid, theirs.txid].sort());
    expect(answer.missing).toEqual({ [other.id]: expect.objectContaining({ code: 'not_seen' }) });
  });

  it("keeps the transaction of the key's live order through a flood of own entries, 12 large and 512 small", async () => {
    const h = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    h.c.setOwnKey(MAKER.pk);
    const mine = placeGolden(kob, 'create.ask');
    h.block([mine.signed.tx]);
    await vi.advanceTimersByTimeAsync(0);
    // Stand-ins whose id the recompute gives back as the first outpoint's, so many are cheap.
    const real = kob.prevOutput.bind(kob);
    const spy = vi.spyOn(kob, 'prevOutput').mockImplementation((tx, i) => (tx.inputs[0]!.transactionId.startsWith('f1') ? { ...real(tx, i), transactionId: tx.inputs[0]!.transactionId } : real(tx, i)));
    try {
      const base = mine.signed.tx;
      const flood = (i: number, payload: string): TxJson => {
        const id = `f1${i.toString(16).padStart(62, '0')}`;
        return { ...base, id, inputs: [{ ...base.inputs[0]!, transactionId: id }], outputs: [{ value: '100000000', scriptPublicKey: `0000aa20${'cc'.repeat(32)}87`, covenant: null }], payload };
      };
      for (let i = 0; i < 12; i++) h.c.prevTxs.note(flood(i, 'ff'.repeat(90_000)), 'own');
      for (let i = 12; i < 12 + 512; i++) h.c.prevTxs.note(flood(i, ''), 'own');
    } finally {
      spy.mockRestore();
    }
    const ix = modeIndexer({ health: async () => health('following') } as unknown as IndexerApi, h.c);
    expect(Object.keys((await ix.txs!([mine.txid])).txs)).toEqual([mine.txid]);
  });
});

describe('the book starts from the resting orders the indexer gave', () => {
  /** the views the indexer gave of an ask and a bid (the views of a book that saw them placed) */
  async function restingViews() {
    const src = harness({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    const ask = placeGolden(kob, 'create.ask');
    const bid = placeGolden(kob, 'create.bid');
    for (const p of [ask, bid]) src.chain.applyTx(p.signed.tx);
    src.block([ask.signed.tx, bid.signed.tx]);
    await vi.advanceTimersByTimeAsync(VERIFY_DELAY_MS + 10);
    const askId = ask.recovered[0]!.covenantId;
    const bidId = bid.recovered[0]!.covenantId;
    return { ask, askId, bidId, views: [src.c.orderView(askId)!, src.c.orderView(bidId)!] };
  }

  it('listed at once and asked on the node at once: one spent before the switch leaves, one a block spends leaves', async () => {
    const { ask, askId, bidId, views } = await restingViews();
    const h = harness();
    // this node holds the ask; the bid was spent after the indexer's last answer
    h.chain.applyTx(ask.signed.tx);
    const down = new IndexerError('network', 0, 'network', 'unreachable');
    let up = true;
    const real = {
      health: vi.fn(async () => Promise.reject(down)),
      allOrders: vi.fn(async () => (up ? views : Promise.reject(down))),
      book: vi.fn(async () => (up ? { token: TOKEN, aggregated: true, node_daa: 1, asks: [], bids: [] } : Promise.reject(down))),
    } as unknown as IndexerApi;
    const ix = modeIndexer(real, h.c);
    // a read of the book has the market's resting orders read beside it (once a minute at most)
    await ix.book(TOKEN, { aggregate: true });
    await ix.book(TOKEN, { aggregate: true });
    await vi.advanceTimersByTimeAsync(0);
    expect(real.allOrders).toHaveBeenCalledTimes(1);
    expect(real.allOrders).toHaveBeenCalledWith({ token: TOKEN, status: 'active', limit: 200 }, expect.objectContaining({ maxPages: 3 }));
    expect(h.c.carry.orders().map((v) => v.covenant_id).sort()).toEqual([askId, bidId].sort());

    up = false;
    const p = ix.book(TOKEN);
    await vi.advanceTimersByTimeAsync(ENTER_CHECK_MS + 5);
    const first = await p;
    expect(first.asks.map((r) => (r as BookOrderView).covenant_id)).toEqual([askId]);
    expect(first.bids.map((r) => (r as BookOrderView).covenant_id)).toEqual([bidId]);
    // The node check of the kept orders: the spent bid leaves, the ask stays (as the node holds it:
    // what the book check confirms).
    await vi.advanceTimersByTimeAsync(10);
    expect(h.c.bookView(TOKEN).bids).toEqual([]);
    expect(h.c.bookView(TOKEN).asks).toHaveLength(1);
    const [confirmed] = await confirmSnapshotsOnNode(kob, h.chain, [{ ...snapshotFromOrderView(h.c.orderView(askId)!), strays: [] }], testAddress);
    expect(confirmed).toMatchObject({ covenantId: askId });
    // a block spends the ask: out at once
    const spend = { ...ask.signed.tx, id: 'cd'.repeat(32), inputs: [{ ...ask.signed.tx.inputs[0]!, transactionId: ask.signed.tx.id, index: ask.recovered[0]!.output }], outputs: [] };
    h.block([spend]);
    await vi.advanceTimersByTimeAsync(10);
    expect(h.c.bookView(TOKEN).asks).toEqual([]);
  });

  it('an order the node does not hold is listed for a moment at most, and the book check never confirms it', async () => {
    const { askId, views } = await restingViews();
    const h = harness();
    h.c.carry.recordOrders(TOKEN, views);
    h.c.setPrefs({ manual: true });
    // listed before the node answered: the book check still asks the node, which does not hold it
    const [r] = await confirmSnapshotsOnNode(kob, h.chain, [{ ...snapshotFromOrderView(h.c.orderView(askId)!), strays: [] }], testAddress);
    expect(r).toBeInstanceOf(Error);
    await vi.advanceTimersByTimeAsync(10);
    expect(h.c.bookView(TOKEN).asks).toEqual([]);
    expect(h.c.orderView(askId)).toBeNull();
  });
});

describe('listing rules (stream-book)', () => {
  const ctx = { kob, daa: 1_000n, nowUnix: 1_790_000_000n };
  const put = (snap: OrderSnapshot) => {
    const b = new StreamBook();
    b.put(snap, { origin: 'stream', nowMs: 1, confirmed: true });
    return b;
  };
  const askSnap = () => legSnapshot('take.ask.partial');
  const withState = (s: OrderSnapshot, f: Record<string, string>): OrderSnapshot => ({ ...s, order: { ...s.order, state: { ...s.order.state, state: { ...s.order.state.state, ...f } } as OrderState } });

  it('lists a confirmed, live, plain limit order; an unconfirmed one is not listed', () => {
    const b = new StreamBook();
    const e = b.put(askSnap(), { origin: 'stream', nowMs: 1 });
    expect(listingOf(e, ctx)).toBeNull();
    expect(listingOf(put(askSnap()).get(askSnap().covenantId)!, ctx)).toMatchObject({ side: 'sell', price: 250000000n, amount: 10000n });
  });

  it('leaves out IOC / FOK, auctions, inactive, expired and past-deadline orders, and dust', () => {
    const cases: [string, OrderSnapshot][] = [
      ['ioc', withState(askSnap(), { tif: '1' })],
      ['auction', withState(askSnap(), { slope: '5', priceEnd: '1', interval: '10' })],
      ['inactive', withState(askSnap(), { activeFrom: '5000' })],
      ['expired', withState(askSnap(), { expiryDaa: '900' })],
      ['deadline', { ...askSnap(), deadline: 1_700_000_000n }],
      ['dust', withState(askSnap(), { price: '1' })],
      ['no custody', { ...askSnap(), custody: null }],
    ];
    for (const [what, s] of cases) expect(listingOf(put(s).get(s.covenantId)!, ctx), what).toBeNull();
    // the order view says so too, instead of claiming every entry listed
    for (const [what, s] of cases) expect(orderViewOf(put(s).get(s.covenantId)!, ctx), what).toMatchObject({ listed: false, in_book: false });
    expect(orderViewOf(put(withState(askSnap(), { expiryDaa: '900' })).get(askSnap().covenantId)!, ctx).expired).toBe(true);
    expect(orderViewOf(put({ ...askSnap(), deadline: 1_700_000_000n }).get(askSnap().covenantId)!, ctx).expired).toBe(true);
    expect(orderViewOf(put(askSnap()).get(askSnap().covenantId)!, ctx)).toMatchObject({ listed: true, in_book: true, expired: false });
    expect(MIN_ORDER_VALUE_SOMPI).toBe(100_000_000n);
  });

  it('an order of a registry token is listed only with the registry program, commitment and scale', () => {
    const s = askSnap();
    const e = put(s).get(s.covenantId)!;
    const reg = { templateHash: '173ca6a796c2c05f171c31b9a73aaca161a3226a9e8f57d2f3d833ff18dbe41b', extensionCommitment: 'ee'.repeat(32), scale: 1000n };
    expect(listingOf(e, { ...ctx, registry: () => reg })).not.toBeNull();
    expect(listingOf(e, { ...ctx, registry: () => ({ ...reg, scale: 100n }) })).toBeNull();
    expect(listingOf(e, { ...ctx, registry: () => ({ ...reg, templateHash: '00'.repeat(32) }) })).toBeNull();
    expect(listingOf(e, { ...ctx, registry: () => ({ ...reg, extensionCommitment: '11'.repeat(32) }) })).toBeNull();
  });

  it('sorts asks up and bids down by price per base unit, then by arrival', () => {
    const b = new StreamBook();
    const a1 = askSnap();
    const a2 = { ...withState(askSnap(), { price: '240000000' }), covenantId: 'a2'.repeat(32) };
    const a3 = { ...askSnap(), covenantId: 'a3'.repeat(32) };
    b.put(a1, { origin: 'stream', nowMs: 1, confirmed: true });
    b.put(a2, { origin: 'stream', nowMs: 2, confirmed: true });
    b.put(a3, { origin: 'stream', nowMs: 3, confirmed: true });
    const v = bookViewOf(b.entries(), TOKEN, ctx);
    expect(v.asks.map((r) => (r as BookOrderView).covenant_id)).toEqual([a2.covenantId, a1.covenantId, a3.covenantId]);
    expect(bookViewOf(b.entries(), TOKEN, ctx, { depth: 1 }).asks).toHaveLength(1);
    expect((bookViewOf(b.entries(), TOKEN, ctx, { aggregate: true }).asks as LevelView[]).map((l) => [l.price, l.orders])).toEqual([['240000000', 1], ['250000000', 2]]);
    expect(tokensViewOf(b.entries(), ctx)[0]).toMatchObject({ open_asks: 3, open_bids: 0 });
    expect(orderViewOf(b.get(a2.covenantId)!, ctx)).toMatchObject({ state_known: true, status: 'open', side: 1, price: '240000000' });
  });
});

describe('a full stream book', () => {
  const askSnap = () => legSnapshot('take.ask.partial');
  const at = (id: string, price: string, token?: string): OrderSnapshot => {
    const s0 = askSnap();
    return { ...s0, covenantId: id.repeat(32), order: { ...s0.order, transactionId: id.repeat(32), state: { ...s0.order.state, state: { ...s0.order.state.state, price, ...(token ? { tokenCovId: token } : {}) } } as OrderState } };
  };

  it('still takes a new placement: the entry put is never the one forgotten, the oldest confirmed one goes', () => {
    const b = new StreamBook(3);
    for (const [i, id] of ['a1', 'a2', 'a3'].entries()) b.put(at(id, '250000000'), { origin: 'stream', nowMs: i, confirmed: true });
    b.put(at('a4', '250000000'), { origin: 'stream', nowMs: 10 });
    expect(b.get('a4'.repeat(32))).toBeDefined();
    expect(b.get('a1'.repeat(32))).toBeUndefined();
    expect(b.size).toBe(3);
    // a continuation of a kept entry replaces it and is kept
    b.put(at('a2', '240000000'), { origin: 'stream', nowMs: 11 });
    expect(b.get('a2'.repeat(32))?.confirmed).toBe(false);
    expect(b.size).toBe(3);
  });

  it('forgets the markets no view looks at first, then the orders farthest from the best price', () => {
    const OTHER = '72'.repeat(32);
    const b = new StreamBook(3);
    b.focus = (t) => t === TOKEN;
    b.put(at('b1', '250000000'), { origin: 'stream', nowMs: 1, confirmed: true });
    b.put(at('b2', '900000000'), { origin: 'stream', nowMs: 2, confirmed: true });
    b.put(at('b3', '250000000', OTHER), { origin: 'stream', nowMs: 3, confirmed: true });
    b.put(at('b4', '260000000'), { origin: 'stream', nowMs: 4 });
    expect(b.get('b3'.repeat(32))).toBeUndefined();
    b.put(at('b5', '255000000'), { origin: 'stream', nowMs: 5 });
    expect(b.get('b2'.repeat(32))).toBeUndefined();
    expect([...b.entries()].map((e) => e.snap.covenantId.slice(0, 2)).sort()).toEqual(['b1', 'b4', 'b5']);
  });

  it('unlisted entries at an extreme price do not make the honest best go: they go first', () => {
    const b = new StreamBook(3);
    b.focus = (t) => t === TOKEN;
    b.listing = () => ({ kob, daa: 1_000n, nowUnix: 1_790_000_000n });
    const expired = (id: string, nowMs: number) => {
      const s = at(id, '100');
      return { ...s, order: { ...s.order, state: { ...s.order.state, state: { ...s.order.state.state, expiryDaa: '900' } } as OrderState } };
    };
    b.put(at('b1', '250000000'), { origin: 'stream', nowMs: 1, confirmed: true });
    b.put(expired('j1', 2), { origin: 'stream', nowMs: 2, confirmed: true });
    b.put(expired('j2', 3), { origin: 'stream', nowMs: 3, confirmed: true });
    b.put(expired('j3', 4), { origin: 'stream', nowMs: 4 });
    expect(b.get('b1'.repeat(32))).toBeDefined();
    // an unconfirmed honest order is judged by its terms, not evicted for waiting on the node
    b.put(at('b2', '260000000'), { origin: 'stream', nowMs: 5 });
    b.put(expired('j4', 6), { origin: 'stream', nowMs: 6 });
    expect(b.get('b1'.repeat(32))).toBeDefined();
    expect(b.get('b2'.repeat(32))).toBeDefined();
  });
});

describe('what the indexer gave before the mode is kept', () => {
  const OTHER = '71'.repeat(32);
  const TEMPLATE = '173ca6a796c2c05f171c31b9a73aaca161a3226a9e8f57d2f3d833ff18dbe41b';
  const row = (id: string, over: Record<string, unknown> = {}) => ({ ticker: id === TOKEN ? 'TUSD' : '', covenant_id: id, template_hash: TEMPLATE, extension_commitment: null, decimals: null, scale: null, market_scale: 1000, open_asks: 5, open_bids: 2, family: 'kcc20', ...over });
  const OLD_BAR = Date.parse('2026-11-05T11:00:00Z');
  /**
   * An indexer that has loaded a market: two tokens, one hour bar, trades and 24 h figures priced
   * per 1000 base units.
   */
  function loaded(scaleOfToken = 1000) {
    return {
      health: vi.fn(async () => health('following')),
      tokens: vi.fn(async () => [row(TOKEN, { market_scale: scaleOfToken }), row(OTHER)]),
      candles: vi.fn(async (token: string, q: { interval: string }) => ({ token, interval: q.interval, price_basis: '1000', items: [{ t: OLD_BAR, o: '230000000', h: '250000000', l: '220000000', c: '240000000', volume: '1000', quote_volume: '100', trades: 4 }] })),
      trades: vi.fn(async (token: string) => ({ token, price_basis: '1000', next_cursor: null, items: [{ id: 777, txid: 'cc'.repeat(32), ts: OLD_BAR, daa: 5, price: '240000000', amount: '1000', quote: '100', side: 'sell', fills: 1, confirmations: 30, settled: true }] })),
      stats: vi.fn(async (token: string) => ({
        token, price_basis: '1000', ts: Date.now(), last: '240000000', last_ts: OLD_BAR, last_side: 'sell', open_24h: '230000000', high_24h: '250000000', low_24h: '220000000', change_24h_bps: 434, volume_24h: '1000',
        quote_volume_24h: '100', trades_24h: 4, best_bid: null, best_ask: null, mid: null, spread_bps: null, open_asks: 5, open_bids: 2,
      })),
      book: vi.fn(async () => ({ asks: [], bids: [] })),
    } as unknown as IndexerApi;
  }

  it('the token list, candles, trades and 24 h figures read before the mode stay, with the node fills added; the book is the node one', async () => {
    const h = harness();
    const real = loaded();
    const ix = modeIndexer(real, h.c);
    await ix.tokens();
    await ix.candles(TOKEN, { interval: '1h' });
    await ix.candles(TOKEN, { interval: '1m' });
    await ix.trades(TOKEN, { limit: 50 });
    await ix.stats(TOKEN);
    h.c.setPrefs({ manual: true });
    await vi.advanceTimersByTimeAsync(0);
    const calls = (real.stats as unknown as ReturnType<typeof vi.fn>).mock.calls.length;

    // The tokens: both stay with the facts the indexer gave (TUSD, its scale), no orders known on
    // the node.
    const tokens = await ix.tokens();
    expect(tokens.map((t) => [t.covenant_id, t.ticker, t.market_scale, t.open_asks])).toEqual([[TOKEN, 'TUSD', 1000, 0], [OTHER, '', 1000, 0]]);
    expect(h.c.carry.tokenAt(TOKEN)).not.toBeNull();
    // The market figures as read, before the node showed anything. The book is the node one
    // (empty), a stale indexer book is not offered.
    expect((await ix.candles(TOKEN, { interval: '1h' }))!.items.map((b) => b.t)).toEqual([OLD_BAR]);
    expect(await ix.stats(TOKEN)).toMatchObject({ last: '240000000', volume_24h: '1000', trades_24h: 4, price_basis: '1000' });
    expect((await ix.trades(TOKEN, { limit: 50 }))!.items.map((t) => t.id)).toEqual([777]);
    expect((await ix.book(TOKEN)).asks).toEqual([]);
    expect((real.stats as unknown as ReturnType<typeof vi.fn>).mock.calls.length).toBe(calls);
    expect(real.book).not.toHaveBeenCalled();

    // a fill the node shows: added to the kept bars, the trades and the figures
    const ask = legSnapshot('take.ask.partial');
    h.c.adopt([ask], 1_000n);
    const take = clone(goldenTx('take.ask.partial').signed.tx) as TxJson;
    h.block([take], 1_200n);
    await vi.advanceTimersByTimeAsync(10);
    h.chain.applyTx(take);
    await vi.advanceTimersByTimeAsync(VERIFY_DELAY_MS + 10);
    expect((await ix.tokens()).find((t) => t.covenant_id === TOKEN)).toMatchObject({ ticker: 'TUSD', open_asks: 1 });
    const bars = (await ix.candles(TOKEN, { interval: '1h' }))!.items;
    expect(bars.map((b) => b.t)).toEqual([OLD_BAR, Math.floor(Date.now() / 3_600_000) * 3_600_000]);
    expect(bars[1]).toMatchObject({ o: '250000000', c: '250000000', volume: '4000', trades: 1 });
    // an incremental read from the newest bar on screen gets the merged bars from there
    expect((await ix.candles(TOKEN, { interval: '1h', from: bars[1]!.t }))!.items.map((b) => b.t)).toEqual([bars[1]!.t]);
    expect((await ix.trades(TOKEN, { limit: 50 }))!.items.map((t) => t.id === 777 ? 'kept' : t.txid)).toEqual([take.id, 'kept']);
    expect(await ix.stats(TOKEN)).toMatchObject({ last: '250000000', last_side: 'buy', open_24h: '230000000', high_24h: '250000000', low_24h: '220000000', volume_24h: '5000', trades_24h: 5, price_basis: '1000' });
    // What the node saw is priced on the indexer's basis, and the order listed is of the token as
    // the indexer gave it.
    expect(h.c.bookView(TOKEN).asks).toHaveLength(1);

    // Back to the indexer: its data is used again, what the mode collected is dropped, the carry
    // goes on recording.
    h.c.setPrefs({ manual: false });
    expect(h.c.state.active).toBe(false);
    expect((await ix.candles(TOKEN, { interval: '1h' }))!.items.map((b) => b.t)).toEqual([OLD_BAR]);
    expect(h.c.tradesView(TOKEN).items.map((t) => t.id)).toEqual([777]);
  });

  it('an order of a token is listed against the facts the indexer gave for it: another scale or program is not', async () => {
    const h = harness();
    const ix = modeIndexer(loaded(100), h.c);
    await ix.tokens();
    h.c.setPrefs({ manual: true });
    h.c.adopt([legSnapshot('take.ask.partial')], 1_000n);
    // the golden order prices per 1000 base units: not the scale 100 the indexer gave this market
    expect(h.c.bookView(TOKEN).asks).toEqual([]);
    expect(h.c.carry.scaleOf(TOKEN)).toBe(100);
  });

  it('a token the page never read from the indexer is not listed and has no kept figures; nothing is kept when the mode is on from the start', async () => {
    const h = harness({ manual: true });
    const ix = modeIndexer(loaded(), h.c);
    expect(await ix.tokens()).toEqual([]);
    expect(h.c.carry.tokenAt(TOKEN)).toBeNull();
    expect(h.c.carry.marketAt(TOKEN)).toBeNull();
    expect((await ix.candles(TOKEN, { interval: '1h' }))!.items).toEqual([]);
    expect((await ix.stats(TOKEN))!.last).toBeNull();
  });
});
