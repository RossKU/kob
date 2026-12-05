// The wallet's direct fills from the book (kob/takes.ts) as rows of Order history and Trade
// history, and how an accepted take becomes confirmed.
//
// Whether the indexer lists a take comes from one function, `listedTakeTxids`. It reads the
// indexer's trades of each token with an unsettled take (`GET /v1/trades/{token}`, one page of
// 200, at most LISTED_TOKENS tokens per load). A list of the wallet's own fills by payer, once the
// indexer serves one, takes its place there and nowhere else.
import { useEffect, useMemo, useState } from 'preact/hooks';
import { onOwnTxAccepted } from '../../app/commit';
import type { IndexerApi } from '../../data/indexer';
import { t } from '../../i18n';
import { takeFilled, type TakeEntry, type TakeStore } from '../../kob/takes';
import type { Hex } from '../../kob/types';

/** Most tokens whose trades one load reads for unsettled takes. */
export const LISTED_TOKENS = 8;
/** Trades read per token: the newest page. */
export const LISTED_TRADES = 200;

/** An attempt the indexer has not settled: accepted and not listed yet, or dropped. */
export const takeUnsettled = (e: Pick<TakeEntry, 'status'>): boolean => e.status === 'accepted' || e.status === 'dropped';

/**
 * The txids of the wallet's takes that the indexer lists. It reads the newest trades of the tokens
 * of the unsettled attempts, newest first, at most LISTED_TOKENS tokens. A failed read lists
 * nothing for its token.
 */
export async function listedTakeTxids(indexer: Pick<IndexerApi, 'trades'>, takes: readonly TakeEntry[], signal?: AbortSignal): Promise<Set<string>> {
  const tokens: Hex[] = [];
  for (const e of takes) if (takeUnsettled(e) && !tokens.includes(e.token) && tokens.length < LISTED_TOKENS) tokens.push(e.token);
  const out = new Set<string>();
  await Promise.all(
    tokens.map(async (token) => {
      try {
        const v = await indexer.trades(token, { limit: LISTED_TRADES }, signal ? { signal } : {});
        for (const tr of v?.items ?? []) out.add(tr.txid.toLowerCase());
      } catch {
        /* Not listed as far as this load can tell. */
      }
    }),
  );
  return out;
}

/** Marks the attempts whose txid is listed as confirmed. Returns true when one changed. */
export function confirmTakes(store: Pick<TakeStore, 'setStatus'>, takes: readonly TakeEntry[], listed: ReadonlySet<string>): boolean {
  let changed = false;
  for (const e of takes) if (takeUnsettled(e) && listed.has(e.txid) && store.setStatus(e.txid, 'confirmed', ['accepted', 'dropped'])) changed = true;
  return changed;
}

/**
 * The wallet's attempts, read again after each own accepted transaction and after `reload` (the
 * list's refresh). With an indexer, unsettled attempts are confirmed once per read
 * (`listedTakeTxids`).
 */
export function useWalletTakes(store: TakeStore | null | undefined, indexer: Pick<IndexerApi, 'trades'> | null, reload: unknown = null): TakeEntry[] {
  const [version, setVersion] = useState(0);
  useEffect(() => onOwnTxAccepted(() => setVersion((n) => n + 1)), []);
  const list = useMemo(() => store?.list() ?? [], [store, version, reload]);
  const unsettled = list.filter(takeUnsettled).map((e) => e.txid).join(',');
  useEffect(() => {
    if (!store || !indexer || !unsettled) return;
    const ctl = new AbortController();
    void listedTakeTxids(indexer, list, ctl.signal).then((listed) => {
      if (!ctl.signal.aborted && confirmTakes(store, list, listed)) setVersion((n) => n + 1);
    });
    return () => ctl.abort();
  }, [store, indexer, unsettled, reload]);
  return list;
}

/** What an attempt's Order history row says in its Status cell. */
export type TakeRowStatus = 'filled' | 'pending' | 'not-filled';

export function takeRowStatus(e: Pick<TakeEntry, 'status'>): TakeRowStatus {
  return e.status === 'confirmed' ? 'filled' : e.status === 'accepted' ? 'pending' : 'not-filled';
}

/** Why an attempt did not fill, in words. Null for one that filled or may have. */
export function takeReasonText(e: Pick<TakeEntry, 'status' | 'reason' | 'reasonText'>): string | null {
  if (takeFilled(e)) return null;
  if (e.reason === 'race' || e.status === 'dropped') return t('orders.take.race');
  return e.reasonText ?? t('orders.take.otherReason');
}

/** The price of an attempt in sompi per `scale` base units (a state price), null for nothing. */
export function takePrice(e: Pick<TakeEntry, 'kas' | 'scale' | 'amount'>): bigint | null {
  const amount = BigInt(e.amount);
  return amount > 0n ? (BigInt(e.kas) * BigInt(e.scale)) / amount : null;
}

/** The attempts of a market, or all of them: a take trades one token against KAS. */
export const takesOfMarket = (takes: readonly TakeEntry[], market: { base: Hex; quote?: Hex | null } | null): TakeEntry[] =>
  market ? takes.filter((e) => !market.quote && e.token === market.base) : [...takes];
