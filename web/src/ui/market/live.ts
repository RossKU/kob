// Live updates of the token page. The WebSocket feed (`book:<token>`, `fills:<token>`, `resync`,
// `reorg`) has a 5 s polling fallback while the socket is not open. The feed only says "something
// changed". Every notice triggers a debounced refetch of the REST resources, so the screen always
// shows what the indexer's REST API says, never a half-applied delta. A hidden page (background
// tab) neither polls nor refetches. It remembers that it missed a notice and refreshes once when
// shown again.
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import type { Services } from '../../app/services';
import type { FeedStatus } from '../../data/indexer';
import { onVisibilityChange, pageVisible, useInterval } from '../kit/hooks';
import { usePollGate, type PollGateServices } from '../kit/poll-gate';
import { useStandalone } from '../shell/standalone';
import { Throttle } from '../shell/status';

export type LiveMode = 'live' | 'polling' | 'off';

export const POLL_MS = 5000;
export const DEBOUNCE_MS = 1000;
/**
 * The refetch of a resync after a reconnect waits a random part of this on top of DEBOUNCE_MS. The
 * tabs that an indexer restart dropped then do not all read at the same instant.
 */
export const RESYNC_SPREAD_MS = 5000;

/**
 * The heavier parts of a market page (the 24 h stats, the depth, the candles and the mid line) are
 * read at most once per this gap while notices keep coming. The book and the trades follow every
 * notice. The last notice of a burst is always followed by a read of them.
 */
export const HEAVY_REFRESH_GAP_MS = 5000;

/**
 * `fn` at most once per `gapMs` (`Throttle`): a call inside the gap is run once at its end. It is
 * cancelled on unmount.
 */
export function useMinGap(fn: () => void, gapMs: number = HEAVY_REFRESH_GAP_MS): Throttle {
  const ref = useRef(fn);
  ref.current = fn;
  const throttle = useMemo(() => new Throttle(() => ref.current(), gapMs), [gapMs]);
  useEffect(() => () => throttle.cancel(), [throttle]);
  return throttle;
}

/** The wait before the refetch of a notice. It is pure apart from `random`. */
export function refetchDelay(reconnect: boolean, random: () => number = Math.random): number {
  return DEBOUNCE_MS + (reconnect ? Math.floor(random() * RESYNC_SPREAD_MS) : 0);
}

/**
 * `live` while the socket is open, `polling` otherwise (no feed, connecting, reconnecting or
 * closed), and `off` without an indexer.
 */
export function liveMode(hasIndexer: boolean, status: FeedStatus | null): LiveMode {
  if (!hasIndexer) return 'off';
  return status === 'open' ? 'live' : 'polling';
}

/**
 * What a feed notice does while the page is shown or hidden. It is pure. `full` marks a `reorg` or
 * `resync`, where history may have changed and not only grown. A view that loads incrementally,
 * such as the candles, then reloads in full.
 */
export class LiveGate {
  private missed: 'notice' | 'full' | null = null;
  constructor(private visible: boolean) {}

  /**
   * A notice. True means refresh now (debounced). When hidden it is remembered for when the page is
   * shown, and false.
   */
  notice(full: boolean): boolean {
    if (this.visible) return true;
    if (full || this.missed === null) this.missed = full ? 'full' : 'notice';
    return false;
  }

  /**
   * The page was shown or hidden. It returns the refresh due now, when a notice was missed while
   * hidden, else null.
   */
  shown(visible: boolean): { full: boolean } | null {
    this.visible = visible;
    if (!visible || this.missed === null) return null;
    const full = this.missed === 'full';
    this.missed = null;
    return { full };
  }
}

/**
 * In standalone mode (data/standalone.ts) the indexer's feed is not used. The views poll what the
 * node stream saw, in memory, every `pollMs`.
 *
 * Calls `refresh(full)` when the feed reports a change on `channels` (debounced) and, while the
 * socket is not open, every `pollMs` (default 5 s). The poll backs off while the indexer's reads
 * fail (ui/kit/poll-gate.ts). It subscribes on mount and unsubscribes on unmount. A hidden page
 * skips both and refreshes once when shown, if it missed anything (`LiveGate`). `o.background`
 * keeps it live while hidden, for the notifications. It returns the current mode.
 */
export function useLiveRefresh(
  s: Pick<Services, 'feed' | 'indexer' | 'standalone'> & Pick<PollGateServices, 'config' | 'failover'>,
  channels: readonly string[],
  /** `order` is the covenant id a fill notice names, for fills only. */
  relevant: (e: { token?: string | null; order?: string }) => boolean,
  refresh: (full: boolean) => void,
  pollMs: number = POLL_MS,
  o: { background?: boolean } = {},
): LiveMode {
  const sa = useStandalone(s.standalone);
  const feedOf = sa?.active ? null : s.feed;
  const [status, setStatus] = useState<FeedStatus | null>(feedOf ? feedOf.status : null);
  const refreshRef = useRef(refresh);
  refreshRef.current = refresh;
  const relevantRef = useRef(relevant);
  relevantRef.current = relevant;
  const key = channels.join('|');
  const background = !!o.background;

  useEffect(() => {
    const feed = feedOf;
    if (!feed) return;
    setStatus(feed.status);
    const gate = new LiveGate(background || pageVisible());
    let timer: ReturnType<typeof setTimeout> | null = null;
    let full = false;
    const kick = (isFull: boolean, delayMs = DEBOUNCE_MS) => {
      if (!gate.notice(isFull)) return;
      full ||= isFull;
      if (timer) return;
      timer = setTimeout(() => {
        timer = null;
        const f = full;
        full = false;
        refreshRef.current(f);
      }, delayMs);
    };
    // Only a subscribe that took is undone on unmount, because the feed counts the holders of each
    // channel.
    let held = false;
    try {
      feed.subscribe([...channels]);
      held = true;
      feed.connect();
    } catch {
      /* Invalid channel or no WebSocket support. Polling covers it. */
    }
    const offs = [
      feed.on('status', (e) => setStatus(e.status)),
      feed.on('book', (n) => relevantRef.current({ token: n.token }) && kick(false)),
      feed.on('fill', (e) => relevantRef.current({ token: e.fill.token, order: e.fill.order }) && kick(false)),
      feed.on('resync', (e) => kick(true, refetchDelay(e.reason === 'reconnect'))),
      feed.on('reorg', () => kick(true)),
      background
        ? () => {}
        : onVisibilityChange((visible) => {
            const due = gate.shown(visible);
            if (due) refreshRef.current(due.full);
          }),
    ];
    return () => {
      offs.forEach((off) => off());
      if (timer) clearTimeout(timer);
      if (held) {
        try {
          feed.unsubscribe([...channels]);
        } catch {
          /* Socket already gone. */
        }
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [feedOf, key, background]);

  const mode = liveMode(!!s.indexer, feedOf ? status : null);
  // The poll pauses on a hidden page and catches up when it is shown (useInterval).
  const due = usePollGate(s, pollMs);
  useInterval(() => due() && refreshRef.current(false), pollMs, mode === 'polling', { background });
  return mode;
}
