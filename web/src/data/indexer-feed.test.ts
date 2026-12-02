// IndexerFeed over a scripted WebSocket and fake timers: channels held by several views, and the
// reconnect backoff against a server that accepts and then closes.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { FEED_STABLE_OPEN_MS, IndexerFeed, type WebSocketCtor, type WebSocketLike } from './indexer';

const H1 = '11'.repeat(32);

class FakeWs implements WebSocketLike {
  static all: FakeWs[] = [];
  readyState = 0;
  sent: { op: string; channels?: string[] }[] = [];
  onopen: ((ev: unknown) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: { code?: number; reason?: string }) => void) | null = null;
  onerror: ((ev: unknown) => void) | null = null;
  constructor(readonly url: string) {
    FakeWs.all.push(this);
  }
  send(data: string): void {
    this.sent.push(JSON.parse(data));
  }
  close(): void {
    this.readyState = 3;
  }
  accept(): void {
    this.readyState = 1;
    this.onopen?.({});
  }
  drop(): void {
    this.readyState = 3;
    this.onclose?.({ code: 1006, reason: '' });
  }
  push(frame: unknown): void {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }
}
const last = (): FakeWs => FakeWs.all[FakeWs.all.length - 1]!;
const ops = (ws: FakeWs, op: string): string[][] => ws.sent.filter((m) => m.op === op).map((m) => m.channels ?? []);

let feeds: IndexerFeed[] = [];
const mkFeed = (o: { random?: () => number } = {}) => {
  const f = new IndexerFeed({ url: 'http://ix.test', webSocket: FakeWs as unknown as WebSocketCtor, pingIntervalMs: 0, random: o.random ?? (() => 1) });
  feeds.push(f);
  return f;
};

beforeEach(() => {
  vi.useFakeTimers();
  FakeWs.all = [];
});
afterEach(() => {
  for (const f of feeds.splice(0)) f.close();
  vi.useRealTimers();
});

describe('IndexerFeed channel holders', () => {
  it('a channel two views hold stays subscribed until both leave', () => {
    const feed = mkFeed();
    const book = `book:${H1}`;
    feed.subscribe([book]); // the token page
    feed.connect();
    const ws = last();
    ws.accept();
    expect(ops(ws, 'subscribe')).toEqual([[book]]);
    feed.subscribe([book]); // the order ticket: already on the socket, nothing is sent
    expect(ops(ws, 'subscribe')).toEqual([[book]]);
    ws.push({ type: 'subscribed', data: { channels: [book] } });
    expect(feed.liveSince([book])).not.toBeNull();

    feed.unsubscribe([book]); // the wallet disconnects: the ticket leaves
    expect(ops(ws, 'unsubscribe')).toEqual([]);
    expect(feed.channels()).toEqual([book]);
    expect(feed.liveSince([book])).not.toBeNull();

    feed.unsubscribe([book]); // the token page leaves
    expect(ops(ws, 'unsubscribe')).toEqual([[book]]);
    expect(feed.channels()).toEqual([]);
    expect(feed.liveSince([book])).toBeNull();
  });

  it('an unsubscribe without a holder changes nothing, and a later subscribe is still sent', () => {
    const feed = mkFeed();
    feed.connect();
    const ws = last();
    ws.accept();
    feed.unsubscribe(['fills']);
    expect(ws.sent).toEqual([]);
    feed.subscribe(['fills']);
    expect(ops(ws, 'subscribe')).toEqual([['fills']]);
    feed.unsubscribe(['fills']);
    feed.unsubscribe(['fills']);
    expect(ops(ws, 'unsubscribe')).toEqual([['fills']]);
    feed.subscribe(['fills']);
    expect(ops(ws, 'subscribe')).toEqual([['fills'], ['fills']]);
  });

  it('a subscribe that throws on an invalid name holds nothing', () => {
    const feed = mkFeed();
    expect(() => feed.subscribe(['fills', 'nope'])).toThrow(/invalid feed channel/);
    expect(feed.channels()).toEqual([]);
  });

  it('a reconnect sends each wanted channel once, however many hold it', () => {
    const feed = mkFeed();
    feed.subscribe(['fills', 'health']);
    feed.subscribe(['fills']);
    feed.connect();
    last().accept();
    last().drop();
    vi.advanceTimersByTime(1_000);
    const ws = last();
    expect(FakeWs.all).toHaveLength(2);
    ws.accept();
    expect(ops(ws, 'subscribe')).toEqual([['fills', 'health']]);
  });
});

describe('IndexerFeed reconnect backoff', () => {
  /** Lets the server accept and close at once, `n` times, and returns the waits between tries. */
  const flap = (feed: IndexerFeed, n: number): number[] => {
    const waits: number[] = [];
    for (let i = 0; i < n; i++) {
      const before = FakeWs.all.length;
      last().accept();
      last().drop();
      let waited = 0;
      while (FakeWs.all.length === before) {
        vi.advanceTimersByTime(50);
        waited += 50;
      }
      waits.push(waited);
    }
    return waits;
  };

  it('a server that accepts and then closes is retried at a growing delay, not every 500 ms', () => {
    const feed = mkFeed();
    feed.connect();
    const waits = flap(feed, 7);
    // 500 ms doubling, up to 15 s (random 1: the full delay).
    expect(waits).toEqual([500, 1_000, 2_000, 4_000, 8_000, 15_000, 15_000]);
  });

  it('the backoff starts again from its base once a socket stayed open for FEED_STABLE_OPEN_MS', () => {
    const feed = mkFeed();
    feed.connect();
    flap(feed, 4); // the next delay would be 8 s
    last().accept();
    vi.advanceTimersByTime(FEED_STABLE_OPEN_MS - 100);
    last().drop();
    const before = FakeWs.all.length;
    vi.advanceTimersByTime(7_999);
    expect(FakeWs.all.length).toBe(before); // not open long enough: still 8 s
    vi.advanceTimersByTime(1);
    expect(FakeWs.all.length).toBe(before + 1);
    last().accept();
    vi.advanceTimersByTime(FEED_STABLE_OPEN_MS);
    last().drop();
    vi.advanceTimersByTime(500);
    expect(FakeWs.all.length).toBe(before + 2); // stable: back to 500 ms
  });

  it('every reconnect still emits a resync, and the first open none', () => {
    const feed = mkFeed();
    const resyncs: string[] = [];
    const opens: boolean[] = [];
    feed.on('resync', (e) => resyncs.push(e.reason));
    feed.on('open', (e) => opens.push(e.reconnect));
    feed.connect();
    flap(feed, 2);
    last().accept();
    expect(opens).toEqual([false, true, true]);
    expect(resyncs).toEqual(['reconnect', 'reconnect']);
  });
});
