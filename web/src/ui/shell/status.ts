// Live system status for the status bar and the banners: node reachability (with the virtual DAA),
// indexer health (polled and pushed by the feed) and the feed's connection state. Every failure is
// data (`error`), never an exception. A down node or indexer degrades the UI and does not blank it.
//
// `/v1/health` is read in these cases.
// - Every HEALTH_POLL_MS on a shown page. A background tab pauses, and catches up when shown.
// - On a reconnect of the feed.
// - At most once per HEALTH_PUSH_GAP_MS, when the feed reports a reorg, a resync or a new state in
//   its periodic `health` frame.
//
// The per-block `cursor` frames never trigger a read. A busy chain pushes one per block, which
// would be one read per second per open tab.
import { useCallback, useEffect, useRef, useState } from 'preact/hooks';
import type { Services } from '../../app/services';
import type { IndexerFailover } from '../../data/indexer-failover';
import type { StandaloneController } from '../../data/standalone';
import type { FeedStatus } from '../../data/indexer';
import type { HealthTickNotice, HealthView } from '../../data/indexer-types';
import { Coalescer, pageVisible, toError, useInterval } from '../kit/hooks';
import { usePollGate } from '../kit/poll-gate';
import { assessIndexerHealth, type HealthAssessment } from './health';
import { isDeepReorg } from './reorg-notice';
import { useStandalone } from './standalone';

export const HEALTH_POLL_MS = 15_000;
/** Feed-triggered health reads (reorg, resync, a state change) are at least this far apart. */
export const HEALTH_PUSH_GAP_MS = 10_000;

export interface IndexerStatus {
  health: HealthView | null;
  error: Error | null;
  assessment: HealthAssessment;
  refresh(): void;
}

/**
 * Runs `fn` at most once per `gapMs`. It is pure apart from the timer. A call inside the gap is
 * deferred to its end, and one run covers however many calls came in.
 */
export class Throttle {
  private last = -Infinity;
  private timer: ReturnType<typeof setTimeout> | null = null;
  constructor(
    private readonly fn: () => void,
    private readonly gapMs: number,
    private readonly now: () => number = Date.now,
  ) {}

  call(): void {
    if (this.timer) return;
    const wait = this.last + this.gapMs - this.now();
    if (wait <= 0) return this.fire();
    this.timer = setTimeout(() => {
      this.timer = null;
      this.fire();
    }, wait);
  }

  /** `fn` ran by other means (the poll), so the gap starts again from now. */
  ran(): void {
    this.last = this.now();
  }

  cancel(): void {
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
  }

  private fire(): void {
    this.last = this.now();
    this.fn();
  }
}

/**
 * Whether a frame of the feed's `health` channel calls for a `/v1/health` read. Only the periodic
 * `health` frame whose state differs from the one on screen does. A per-block `cursor` frame never
 * does, as the REST poll keeps the lag current.
 */
export function healthPushDue(frame: { type: string; data: unknown }, held: HealthView | null): boolean {
  if (frame.type !== 'health') return false;
  const d = frame.data as Partial<HealthTickNotice> | null;
  return !!d && typeof d.state === 'string' && (held === null || d.state !== held.state);
}

/**
 * Polls `indexer.health()`, coalesced so there are never two reads in flight, and re-reads it on
 * the feed's pushes that matter (see the head of this file).
 */
export function useIndexerStatus(s: Pick<Services, 'indexer' | 'feed' | 'config'> & { failover?: IndexerFailover | null; standalone?: StandaloneController | null }): IndexerStatus {
  const [health, setHealth] = useState<HealthView | null>(null);
  const [error, setError] = useState<Error | null>(null);
  const alive = useRef(true);
  const runs = useRef(new Coalescer());
  const held = useRef<HealthView | null>(null);
  held.current = health;
  const seenEpoch = useRef(s.failover ? s.failover.epoch : 0);
  const standalone = useStandalone(s.standalone);
  const manual = standalone?.reason === 'manual';

  const refresh = useCallback(() => {
    const indexer = s.indexer;
    // Standalone mode switched on in Settings: the indexer is not asked, not even for its health.
    if (!indexer || s.standalone?.manual || !runs.current.request()) return;
    const failover = s.failover ?? null;
    const network = s.config.network;
    const sa = s.standalone ?? null;
    const once = (): void => {
      runs.current.started();
      // The answer belongs to the indexer that was active when the read was made. After a switch it
      // is dropped.
      const epoch = failover ? failover.epoch : 0;
      const current = (): boolean => !failover || failover.epoch === epoch;
      indexer.health().then(
        (h) => {
          if (!alive.current) return;
          if (current()) {
            setHealth(h);
            setError(null);
            failover?.report(epoch, { health: h, error: null });
            sa?.report(assessIndexerHealth({ health: h, error: null, configured: true, network }));
          }
          if (runs.current.settled() || !current()) once();
        },
        (e) => {
          if (!alive.current) return;
          if (current()) {
            setError(toError(e));
            failover?.report(epoch, { health: null, error: toError(e) });
            sa?.report(assessIndexerHealth({ health: null, error: toError(e), configured: true, network }));
          }
          if (runs.current.settled() || !current()) once();
        },
      );
    };
    once();
  }, [s.indexer, s.failover, s.standalone, s.config.network]);

  // Another indexer is in use now, so the answer of the old one says nothing about it.
  useEffect(() => {
    if (!s.failover) return;
    return s.failover.subscribe((st) => {
      if (st.epoch === seenEpoch.current) return;
      seenEpoch.current = st.epoch;
      setHealth(null);
      setError(null);
      refresh();
    });
  }, [s.failover, refresh]);

  useEffect(() => {
    alive.current = true;
    refresh();
    return () => {
      alive.current = false;
    };
  }, [refresh]);
  // A failing indexer is asked less often (ui/kit/poll-gate.ts). Any read that succeeds, or a
  // reconnect of the feed, brings the probe back to HEALTH_POLL_MS.
  const due = usePollGate(s, HEALTH_POLL_MS);
  useInterval(() => due() && refresh(), HEALTH_POLL_MS, !!s.indexer);

  useEffect(() => {
    if (!s.feed) return;
    const pushed = new Throttle(refresh, HEALTH_PUSH_GAP_MS);
    pushed.ran(); // the mount just read it
    const onPush = () => {
      if (pageVisible()) pushed.call();
    };
    const offs = [
      s.feed.on('health', (f) => healthPushDue(f, held.current) && onPush()),
      s.feed.on('reorg', onPush),
      // A resync the server sent, because the client fell behind. The resync of a reconnect is the
      // `open` below.
      s.feed.on('resync', (e) => e.reason !== 'reconnect' && onPush()),
      // The socket was down. Whatever happened meanwhile, read it now, once.
      s.feed.on('open', (e) => {
        if (e.reconnect && pageVisible()) {
          pushed.ran();
          refresh();
        }
      }),
    ];
    return () => {
      offs.forEach((off) => off());
      pushed.cancel();
    };
  }, [s.feed, refresh]);

  // Back from a manual standalone mode: read the health at once.
  const wasManual = useRef(manual);
  useEffect(() => {
    if (wasManual.current && !manual) refresh();
    wasManual.current = manual;
  }, [manual]);
  const assessment = manual ? standaloneAssessment : assessIndexerHealth({ health, error, configured: !!s.indexer, network: s.config.network });
  return { health, error, assessment, refresh };
}

/**
 * The indexer's status while standalone mode is on by the setting: not asked, so neither good nor
 * bad.
 */
const standaloneAssessment: HealthAssessment = { level: 'unknown', code: 'standalone', lagSeconds: null, fresh: false };

export interface NodeStatus {
  /** Undefined until the first answer. */
  reachable: boolean | undefined;
  daa: bigint | null;
  error: Error | null;
}

/**
 * The longest the status waits for the node's answer. The node client has its own timeouts (about
 * 20 s to connect). A hung connect or resolver lookup must still end as "unreachable" with a
 * reason, never as "checking..." for ever. The SDK's public resolver answers a browser with 404
 * and no CORS headers on testnet-10.
 */
export const NODE_WAIT_MS = 25_000;

/**
 * One read of the node clock, ended by `waitMs` at the latest. The status it makes says what failed
 * in `error`, a timeout included.
 */
export async function readNodeStatus(node: Pick<Services['node'], 'getClock'>, waitMs: number, prev: NodeStatus | null = null): Promise<NodeStatus> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const limit = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`The node did not answer within ${Math.round(waitMs / 1000)} s`)), waitMs);
  });
  try {
    const c = await Promise.race([node.getClock(), limit]);
    return { reachable: true, daa: c.daa, error: null };
  } catch (e) {
    return { reachable: false, daa: prev?.daa ?? null, error: toError(e) };
  } finally {
    clearTimeout(timer);
  }
}

/**
 * The node is known to be unreachable. A read that has not answered yet (`reachable` undefined) is
 * not "down" (NodeDownNote.tsx).
 */
export const nodeIsDown = (node: Pick<NodeStatus, 'reachable'>): boolean => node.reachable === false;

/**
 * The polled node status. `checkedAt` is when the last read ended (ms, 0 before the first), and
 * `refresh` reads again now. A read in flight is not doubled.
 */
export interface LiveNodeStatus extends NodeStatus {
  checkedAt: number;
  refresh(): void;
}

/** Polls the node clock (virtual DAA). */
export function useNodeStatus(s: Pick<Services, 'node'>): LiveNodeStatus {
  const [st, setSt] = useState<NodeStatus & { checkedAt: number }>({ reachable: undefined, daa: null, error: null, checkedAt: 0 });
  const busy = useRef(false);
  const poll = useCallback(() => {
    // One read at a time, so a node that hangs does not pile up a new request every poll.
    if (busy.current) return;
    busy.current = true;
    void readNodeStatus(s.node, NODE_WAIT_MS).then((next) => {
      busy.current = false;
      const checkedAt = Date.now();
      setSt((prev) => (next.reachable ? { ...next, checkedAt } : { ...next, daa: prev.daa, checkedAt }));
    });
  }, [s.node]);
  useEffect(poll, [poll]);
  useInterval(poll, HEALTH_POLL_MS);
  return { ...st, refresh: poll };
}

/** Connection state of the WebSocket feed. It is `idle` when there is no feed. */
export function useFeedStatus(feed: Services['feed']): FeedStatus {
  const [status, setStatus] = useState<FeedStatus>(feed?.status ?? 'idle');
  useEffect(() => {
    if (!feed) return;
    setStatus(feed.status);
    return feed.on('status', (e) => setStatus(e.status));
  }, [feed]);
  return status;
}

export interface DeepReorgs {
  /** Deep re-organisations seen since mount. */
  count: number;
  /** Chain blocks replaced by the latest one. */
  blocks: number;
}

/**
 * Deep chain re-organisations (more than `DEEP_REORG_BLOCKS` replaced) seen since mount. Shallow
 * ones are routine and not counted.
 */
export function useDeepReorgs(feed: Services['feed']): DeepReorgs {
  const [s, setS] = useState<DeepReorgs>({ count: 0, blocks: 0 });
  useEffect(() => (feed ? feed.on('reorg', (e) => { if (isDeepReorg(e?.reverted_blocks)) setS((x) => ({ count: x.count + 1, blocks: e.reverted_blocks })); }) : undefined), [feed]);
  return s;
}
