// `#/market/<base>/<quote>`: a token/token pair A/B, with BASE/QUOTE such as BTC/USDT. The page
// shows the pair book of `GET /v1/pairs/{base}/{quote}/book`. Its levels are:
// - direct levels, the resting pair orders
// - entry levels, the if-done pair entries resting at their limit
// - route levels, the quotes through the two KAS books, shown as "via KAS"
// It also shows the unified order ticket with B as its quote. The ticket has every order type of
// the KAS ticket, with prices in B per whole A and tips in KAS. The page has the same panels as a
// token market in the same places: the 24 h strip, the chart, the depth chart of the pair book,
// the pair's recent fills and the facts of both tokens (pair-market.ts). A token is resolved as on
// its own page (use-market-token.ts). No registry entry is needed, and a token the page cannot
// trade yet says why (pair-model.ts `pairSideOf`).
//
// Prices come only from KAS-book fills. The chart is the indexer's pair candles, derived from the
// two KAS series, or the client-side ratio of the two KAS candle series. Last, change, high and
// low are KAS-derived. Pair fills are volume only, in the volume tiles and the fills list, which
// has no price column. A flip swaps base and quote, which is another pair, and every panel
// follows. Live, `book:<base>` and `book:<quote>` trigger a debounced refetch, with 5 s polling
// without the socket. An indexer without the pair routes (404, 405 or 501) shows "pair book
// unavailable" and still lets the user place orders.
import { tokensWith } from '../../data/indexer';
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { useServices, useWallet } from '../../app/context';
import { OrdersView } from '../orders/OrdersView';
import { useDeclarationLookup } from '../../app/use-declaration';
import { marketPageTitle, useDocumentTitle } from '../../app/page-title';
import { navigate, pairRoute, replaceRoute, routeToHash, tokenRoute } from '../../app/router';
import { t } from '../../i18n';
import type { PairToken } from '../../kob/pair';
import { tickerUnit, type TokenInfo } from '../../kob/registry';
import { Badge, Banner, Button, ErrorBanner, scaleOfDecimals, HelpTip, Section, useAsync } from '../kit';
import { OrderTicket } from '../ticket/OrderTicket';
import { requestPairFlip } from '../ticket/pair-flip';
import { DepthChart } from './DepthChart';
import { FavoriteStar } from './FavoriteStar';
import { isFavoritePair, togglePair, useFavorites } from './favorites';
import { kascovChartGate } from './kascov-overlay';
import { PriceChart, type UsdChartSpec } from './PriceChart';
import { useLiveRefresh, useMinGap } from './live';
import { FlipButton, MarketBar, MarketFrame, MarketShell, PairSelector } from './MarketBar';
import { NodeDownNote } from '../shell/NodeDownNote';
import { ForgetMarket } from './ForgetMarket';
import { settled } from './market-list';
import { openPair } from './market-nav';
import { displayedPair } from './market-select';
import { MarketStats } from './MarketStats';
import { basisOf, INTERVAL_MS, parseCandles, statsModel as noStats } from './market-model';
import { PairBook } from './PairBook';
import { useStaleSince } from './book-stale';
import { loadCandles, type ChartView } from './candle-feed';
import { BookFrame, StaleSince } from './OrderBook';
import { BOOK_FETCH_DEPTH, useBookRows } from './book-rows';
import { BookPanelBody, BookViewSwitch, bookPanelClass, useBookPanelView } from './BookTabs';
import { pairDepthPick } from './depth-pick';
import { buildPairBook, bridgeQuoteFlip, mergeOrientations, pairSideOf, pickOf, type PairLevelRow } from './pair-model';
import { useGenesisCheck } from './use-genesis-check';
import { idleLeg, pairDepthSeries, pairRatioCandles, pairStatsModel, pairVolumeOf } from './pair-market';
import { mergePairFills } from '../activity/activity-model';
import { MarketActivity } from '../activity/ActivityPage';
import { RiskChip, TokenFacts, tokenTitle } from './TokenBadges';
import { IdentityBlock } from './Fingerprint';
import { PairDetails } from './TokenHeader';
import { NotTradablePage } from './NotTradablePage';
import { applyGenesisCheck, buildTokenRows, scaleNeedsIndexer, tokenLabel, tradableRows, withShownRows } from './token-model';
import { useHeldUntil } from './use-market-list';
import { useMarketToken } from './use-market-token';
import { useStandalone } from '../shell/standalone';
import { ratioCandles, usdDp, usdStats } from './usd-model';
import './market.css';
import '../ticket/ticket.css';

const FILLS = 50;
const CANDLE_INTERVAL = '5m' as const;
const CANDLE_LIMIT = 600;
const pairToken = (x: TokenInfo): PairToken => ({ covenantId: x.covenantId, ticker: tickerUnit(x.ticker, x.covenantId), decimals: x.decimals, scale: scaleOfDecimals(x.decimals) });
/** The ticker a side's amounts and prices are printed with (`tickerUnit`: one that reads as KAS carries its id). */
const unitOf = (x: TokenInfo): string => tickerUnit(x.ticker, x.covenantId);

export function PairPage(props: { base: string; quote: string }) {
  const services = useServices();
  const wallet = useWallet();
  const { registry, indexer, kob, config } = services;
  const { favorites, change: changeFavorites } = useFavorites(config.network);
  const standalone = useStandalone(services.standalone)?.active === true;
  const [liveKey, setLiveKey] = useState(0);
  // Bumps at most every HEAVY_REFRESH_GAP_MS on a busy market: the stats and the candles.
  const [heavyKey, setHeavyKey] = useState(0);
  const heavy = useMinGap(() => setHeavyKey((k) => k + 1));
  // Bumps on a reorg or resync. The chart reloads in full (TokenPage).
  const [resyncKey, setResyncKey] = useState(0);
  const [prefill, setPrefill] = useState<{ price: bigint; seq: number } | undefined>(undefined);
  const tokenList = useAsync((signal) => (indexer ? tokensWith(indexer, [props.base, props.quote], { signal }) : Promise.resolve(null)), [indexer, standalone, props.base, props.quote]);
  const declared = useDeclarationLookup();
  const rows = useMemo(() => buildTokenRows(registry, tokenList.data ?? null, [], declared), [registry, tokenList.data, declared]);
  const choiceRows = useMemo(() => tradableRows(rows, kob.templates()), [rows, kob]);
  // Listed tokens that share a ticker with another listed token. Each token's facts and the ticket
  // get a short note.
  // Each token as its own page resolves it. No decimals are entered here, and a first order is
  // placed on the token's page.
  const sideOptions = { rows, rowsLoading: tokenList.loading, refreshKey: liveKey, decimals: null, declared };
  const baseToken = useMarketToken(props.base, sideOptions);
  const quoteToken = useMarketToken(props.quote, sideOptions);
  const baseSide = pairSideOf(baseToken, !!indexer);
  const quoteSide = pairSideOf(quoteToken, !!indexer);
  const baseInfo = baseSide.state === 'ready' ? baseSide.info : null;
  const quoteInfo = quoteSide.state === 'ready' ? quoteSide.info : null;
  const baseRow = baseToken.headerRow;
  const quoteRow = quoteToken.headerRow;
  // A token a federated bridge issues is the quote. Its genesis holds the minter KOB pins,
  // kUSDT's BridgeMint. It is shown as the base, and the page turns the pair round once its check
  // says so. The book is the same either way (mergeOrientations). The history entry is replaced,
  // so Back does not loop.
  const baseGenesis = useGenesisCheck(baseRow ?? null);
  const quoteGenesis = useGenesisCheck(quoteRow ?? null);
  useEffect(() => {
    if (bridgeQuoteFlip(baseGenesis, quoteGenesis)) replaceRoute(pairRoute(props.quote, props.base));
  }, [baseGenesis, quoteGenesis, props.base, props.quote]);
  // Each token's facts with KOB's own genesis check applied, as its own page shows them: the risk
  // chips, the ticket's panel and the details say what the check found (a live or bridge minter).
  const checkedRows = useMemo(
    () => [baseRow ? applyGenesisCheck(baseRow, baseGenesis) : null, quoteRow ? applyGenesisCheck(quoteRow, quoteGenesis) : null].filter((r): r is NonNullable<typeof r> => !!r),
    [baseRow, quoteRow, baseGenesis, quoteGenesis],
  );
  // The two tokens are always among the choices, also when no list names them.
  const selectorRows = useMemo(() => withShownRows(choiceRows, [baseRow, quoteRow]), [choiceRows, baseRow, quoteRow]);
  // The tab is `BASE/QUOTE · KOB`, by the tickers the page shows. A token without one is named by
  // its short id and never a whole covenant id.
  useDocumentTitle(marketPageTitle({ name: baseRow && tickerUnit(baseRow.ticker, baseRow.covenantId), id: props.base }, { name: quoteRow && tickerUnit(quoteRow.ticker, quoteRow.covenantId), id: props.quote }));

  // The book of BASE/QUOTE with the resting orders of QUOTE/BASE turned round (pair-model.ts
  // `mergeOrientations`). It is one book whichever way the pair is shown.
  const book = useAsync(
    (signal) =>
      indexer
        ? Promise.all([
            indexer.pairBook(props.base, props.quote, { depth: BOOK_FETCH_DEPTH }, { signal }),
            indexer.pairBook(props.quote, props.base, { depth: BOOK_FETCH_DEPTH }, { signal }).catch(() => null),
          ]).then(([ab, ba]) => (ab ? mergeOrientations(ab, ba) : ab))
        : Promise.resolve(null),
    [indexer, props.base, props.quote],
  );
  const bookStaleSince = useStaleSince(book);
  const mode = useLiveRefresh(
    services,
    [`book:${props.base}`, `book:${props.quote}`],
    (e) => !e.token || e.token === props.base || e.token === props.quote,
    (full) => {
      book.refresh();
      setLiveKey((k) => k + 1);
      if (full) setResyncKey((k) => k + 1);
      heavy.call();
    },
  );
  // Keyed on what they read. An open-list token's TokenInfo is a new object after every live
  // refresh, and the chart must not reload for that alone.
  const base = useMemo(() => (baseInfo ? pairToken(baseInfo) : null), [baseInfo?.covenantId, baseInfo?.ticker, baseInfo?.decimals]);
  const quote = useMemo(() => (quoteInfo ? pairToken(quoteInfo) : null), [quoteInfo?.covenantId, quoteInfo?.ticker, quoteInfo?.decimals]);
  // The levels per side the card's height holds (book-rows.ts).
  const { rows: bookRows, fitRef: bookFit } = useBookRows();
  const model = useMemo(() => (book.data && base && quote ? buildPairBook(book.data, base, quote, bookRows) : null), [book.data, base, quote, bookRows]);

  // Last price and 24 h change come from the two tokens' KAS stats. The pair price is implied
  // through the two KAS markets.
  const key = `${props.base}/${props.quote}`;
  const stats = useAsync(
    async (signal) => {
      if (!indexer || !baseInfo || !quoteInfo) return null;
      const [b, q] = await Promise.all([indexer.stats(props.base, { signal, priority: 'low' }), indexer.stats(props.quote, { signal, priority: 'low' })]);
      // The end of the 24 h window is the newest chain time the indexer reports. It is the wall
      // clock when it reports none.
      const ts = Math.max(b?.ts ?? 0, q?.ts ?? 0);
      return { key, ...usdStats({ stats: b, decimals: baseInfo.decimals }, { stats: q, decimals: quoteInfo.decimals }), refMs: ts > 0 ? ts : Date.now(), baseLastTs: b?.last_ts ?? null, quoteLastTs: q?.last_ts ?? null };
    },
    [indexer, props.base, props.quote, baseInfo?.covenantId, quoteInfo?.covenantId, baseInfo?.decimals, quoteInfo?.decimals],
    { refreshKey: heavyKey },
  );
  // 24 h high and low come from the indexer's pair candles, derived from the two KAS series, else
  // from the client-side ratio of the two KAS candle series. A live refresh reads only the bars
  // since the newest one (candle-feed.ts). A reorg or resync reads the full window.
  const pairCandles = useRef<{ key: string; resync: number; view: ChartView | null } | null>(null);
  const candles = useAsync(
    async (signal) => {
      if (!indexer || !base || !quote) return null;
      const c = pairCandles.current;
      const prev = c && c.key === key && c.resync === resyncKey ? c.view : null;
      let view = await loadCandles(indexer, { base: props.base, quote: props.quote, pairCandles: true }, CANDLE_INTERVAL, prev, signal, CANDLE_LIMIT);
      const fromIndexer = view?.kind === 'pair' ? pairRatioCandles(view.pc, base, quote) : null;
      // Pair candles this build cannot read: use the two KAS series.
      if (view?.kind === 'pair' && !fromIndexer) view = await loadCandles(indexer, { base: props.base, quote: props.quote }, CANDLE_INTERVAL, null, signal, CANDLE_LIMIT);
      pairCandles.current = { key, resync: resyncKey, view };
      if (fromIndexer) return { key, pair: true, candles: fromIndexer };
      const bb = view?.kind === 'usd' ? basisOf(view.b.price_basis) : null;
      const qb = view?.kind === 'usd' ? basisOf(view.q.price_basis) : null;
      if (view?.kind !== 'usd' || !bb || !qb) return { key, pair: false, candles: [] };
      const rc = ratioCandles(
        { candles: parseCandles(view.b.items), decimals: base.decimals, basis: bb },
        { candles: parseCandles(view.q.items), decimals: quote.decimals, basis: qb },
        { intervalMs: INTERVAL_MS[CANDLE_INTERVAL], until: Date.now(), maxBars: CANDLE_LIMIT },
      );
      return { key, pair: false, candles: rc };
    },
    [indexer, props.base, props.quote, base, quote],
    { refreshKey: heavyKey },
  );
  // The pair's fills are volume only: amounts of A and B, counterparty and time. The indexer's 24 h
  // pair volume comes with them. Both orientations are merged (activity-model.ts `mergePairFills`),
  // so the volume and the log count the orders of QUOTE/BASE too.
  const fills = useAsync(
    (signal) =>
      indexer
        ? Promise.all([
            indexer.pairFills(props.base, props.quote, { limit: FILLS }, { signal, priority: 'low' }),
            indexer.pairFills(props.quote, props.base, { limit: FILLS }, { signal, priority: 'low' }).catch(() => null),
          ]).then(([ab, ba]) => (ab ? mergePairFills(ab, ba) : ab))
        : Promise.resolve(null),
    [indexer, props.base, props.quote],
    {
    refreshKey: liveKey,
  });

  // The book and the 24 h strip show together, once for the page (TokenPage). The ticket waits for
  // none of this. Their reads wait for the two tokens.
  const tokensIn = !!base && !!quote;
  const panelsOpen = useHeldUntil(tokensIn && settled(book) && settled(stats) && settled(fills), tokensIn);

  // A result of the other orientation, right after a flip, is never used.
  const cur = stats.data && stats.data.key === key ? stats.data : undefined;
  const cc = candles.data && candles.data.key === key ? candles.data : undefined;
  const last = cur?.last ?? null;
  const change = cur?.changeBps ?? null;
  const dp = usdDp(last);
  const pairStats = useMemo(
    () =>
      base && quote
        ? pairStatsModel({
            last,
            changeBps: change,
            dp,
            candles: cc?.candles ?? [],
            pairCandles: cc?.pair ?? false,
            intervalMs: INTERVAL_MS[CANDLE_INTERVAL],
            refMs: cur?.refMs ?? Date.now(),
            volume: pairVolumeOf(fills.data, base, quote),
            base,
            quote,
          })
        : null,
    [base, quote, last, change, dp, cc, cur, fills.data],
  );
  // The activity log reads this pair's fills from here, because the route is heavy and never read
  // twice. A read that ended without an answer is `null`, so the log does not wait for it.
  const fillsView = settled(fills) ? (fills.data ?? null) : undefined;
  const pairFillsSrc = useMemo(() => ({ base: props.base, quote: props.quote, view: fillsView }), [props.base, props.quote, fillsView]);
  const depthSeries = useMemo(() => (book.data && base && quote ? pairDepthSeries(book.data, base, quote) : null), [book.data, base, quote]);
  // The depth chart is a view of the order book's panel at every width, an "Order book | Depth"
  // switch.
  const bookPanel = useBookPanelView();

  const sides = [baseSide, quoteSide];
  const blocked = sides.find((s) => s.state === 'blocked');
  if (blocked) return <NotTradablePage ticker={blocked.row.ticker} covenantId={blocked.row.covenantId} reason={blocked.reason ? t(blocked.reason) : null} />;
  if (sides.some((s) => s.state === 'loading')) return <MarketFrame bookTitle={t('pair.book.title')} data-testid="pair-loading" />;
  const back = <div><a href="#/market">{t('market.token.back')}</a></div>;
  if (sides.some((s) => s.state === 'unknown')) {
    return (
      <div class="stack" data-testid="pair-not-found">
        <ForgetMarket />
        <Banner tone="warn" title={t('pair.notFound')}>
          {t('pair.notFoundBody')}
          {sides.map((s, i) => (s.state === 'unknown' && s.reason ? <div key={i} data-testid="pair-public-reason">{t(s.reason)}</div> : null))}
        </Banner>
        {back}
      </div>
    );
  }
  const noScale = sides.flatMap((s) => (s.state === 'no-scale' ? [s.row] : []));
  if (noScale.length) {
    return (
      <div class="stack" data-testid="pair-no-scale">
        <Banner tone="info" title={t('pair.noScale.title')}>{t('pair.noScale.body')}</Banner>
        {noScale.map((r) => <div key={r.covenantId}><a href={routeToHash(tokenRoute(r.covenantId))} data-testid="pair-no-scale-link">{t('pair.openToken', { token: tokenLabel(r) })}</a></div>)}
        {back}
      </div>
    );
  }
  const stopped = sides.flatMap((s) => (s.state === 'unavailable' ? [s] : []));
  if (stopped.length) {
    return (
      <div class="stack" data-testid="pair-token-unavailable">
        <Banner tone="warn" title={t('pair.unavailable')}>
          {stopped.map((s) => <div key={s.row.covenantId} data-testid="pair-token-unavailable-reason" data-token={s.row.covenantId}>{`${tokenLabel(s.row)}: ${t(s.reason)}`}</div>)}
        </Banner>
        {stopped.map((s) => <div key={s.row.covenantId}><a href={routeToHash(tokenRoute(s.row.covenantId))}>{t('pair.openToken', { token: tokenLabel(s.row) })}</a></div>)}
        {back}
      </div>
    );
  }
  if (!baseInfo || !quoteInfo || !base || !quote || !pairStats) return <MarketFrame bookTitle={t('pair.book.title')} data-testid="pair-loading" />;
  // A leg that has not traded for a day only carries its last price. The chart then shows the other
  // leg's moves, which the page says.
  const idleBase = !!cur && idleLeg(cur.baseLastTs, cur.refMs);
  const idleQuote = !!cur && idleLeg(cur.quoteLastTs, cur.refMs);
  const idleNote = idleBase && idleQuote
    ? t('pair.chart.idleBoth')
    : idleBase || idleQuote
      ? t('pair.chart.idle', { ticker: unitOf(idleBase ? baseInfo : quoteInfo), other: unitOf(idleBase ? quoteInfo : baseInfo) })
      : null;
  const spec: UsdChartSpec = { base: { token: props.base, decimals: baseInfo.decimals }, quote: { token: props.quote, decimals: quoteInfo.decimals }, pairCandles: true };
  const statsModel = pairStats.model;
  const src = pairStats.source;
  const volumeNote = src === 'fills' ? t(pairStats.fills === 1 ? 'pair.stats.srcFills.one' : 'pair.stats.srcFills.other', { n: pairStats.fills }) : src === 'candles' ? t(pairStats.fills === 1 ? 'pair.stats.srcCandles.one' : 'pair.stats.srcCandles.other', { n: pairStats.fills }) : t('pair.stats.srcNone');
  const rangeNote = statsModel.high !== null ? t('pair.stats.srcRange') : null;
  const statsLoading = !!indexer && ((stats.data === undefined && stats.loading) || (candles.data === undefined && candles.loading) || (fills.data === undefined && fills.loading));
  const unavailable = !!indexer && book.data === null && !book.loading && !book.error;
  const onPick = (row: PairLevelRow) => setPrefill((q) => ({ price: pickOf(row, base).price, seq: (q?.seq ?? 0) + 1 }));
  // A click on the depth chart fills the ticket's price like a click on a book row, at the price
  // under the pointer. The ticket keeps its side.
  const onPickDepth = (side: 'bid' | 'ask', price: number) => {
    const p = pairDepthPick(side, price, base, quote);
    if (p) setPrefill((q) => ({ price: p.price, seq: (q?.seq ?? 0) + 1 }));
  };
  const depthChart = (
    <DepthChart
      onPick={onPickDepth}
      series={depthSeries}
      loading={!!indexer && book.data === undefined && !book.error}
      unavailable={!!book.error && !depthSeries}
      ticker={unitOf(baseInfo)}
      priceUnit={t('market.stats.unitOf', { base: unitOf(baseInfo), quote: unitOf(quoteInfo) })}
      dp={dp}
      amountDp={Math.min(base.decimals, 4)}
      source="book"
    />
  );
  return (
    <MarketShell
      data-testid="pair-page"
      attrs={{ 'data-base': props.base, 'data-quote': props.quote }}
      header={
        <div class="stack-sm" data-testid="pair-header">
          {/* the token page's bar: the two tokens' pictures (icon and fingerprint of each), the pair selector, the swap and the star (a risk chip where a token has one), the 24 h figures, then Live */}
          <MarketBar
            identity={
              <span class="mkt-bar-ids">
                <IdentityBlock row={baseRow ?? { covenantId: props.base, ticker: baseInfo.ticker, kascov: null }} size="bar" data-testid="pair-base-identity" />
                <span class="pair-sep" aria-hidden="true">{'/'}</span>
                <span data-testid="pair-identities">
                  <IdentityBlock row={quoteRow ?? { covenantId: props.quote, ticker: quoteInfo.ticker, kascov: null }} size="bar" data-testid="pair-quote-identity" />
                </span>
              </span>
            }
            pair={
              <>
                <PairSelector pair={displayedPair(props.base, props.quote, false)} rows={selectorRows} onChange={openPair} />
                <span class="sr-only" data-testid="pair-subtitle">{t('pair.subtitle', { base: baseRow ? tokenTitle(baseRow) : baseInfo.ticker, quote: quoteRow ? tokenTitle(quoteRow) : quoteInfo.ticker })}</span>
                <FlipButton
                  pair={`${unitOf(quoteInfo)}/${unitOf(baseInfo)}`}
                  onClick={() => {
                    // The ticket of the other pair takes the order across. The side turns over, and
                    // amounts and prices are converted (pair-flip.ts).
                    requestPairFlip(props.base, props.quote);
                    navigate(pairRoute(props.quote, props.base));
                  }}
                />
              </>
            }
            tools={
              <>
                <FavoriteStar
                  on={isFavoritePair(favorites, props.base, props.quote)}
                  name={`${baseRow ? tokenTitle(baseRow) : baseInfo.ticker} / ${quoteRow ? tokenTitle(quoteRow) : quoteInfo.ticker}`}
                  onToggle={() => changeFavorites((f) => togglePair(f, props.base, props.quote))}
                  data-testid="pair-favorite"
                />
                {checkedRows.map((r) => <span class="mkt-bar-risk" key={r.covenantId}><RiskChip row={r} /></span>)}
              </>
            }
            stats={
              <MarketStats
                open={panelsOpen}
                model={panelsOpen ? statsModel : noStats(null, 0)}
                ticker={unitOf(baseInfo)}
                quoteTicker={unitOf(quoteInfo)}
                loading={!panelsOpen || statsLoading}
                unsupported={false}
                volumeSource={src}
                titles={{ high: rangeNote, low: rangeNote, volume: volumeNote, quoteVolume: volumeNote, trades: volumeNote }}
              />
            }
            live={
              <Badge tone={mode === 'live' ? 'ok' : mode === 'polling' ? 'info' : 'neutral'} data-testid="pair-live" title={t(`market.live.${mode}Hint`)}>
                {t(`market.live.${mode}`)}
              </Badge>
            }
          />
        </div>
      }
      book={
        <Section
          title={t('pair.book.title')}
          data-testid="pair-book-section"
          class={bookPanelClass(bookPanel.view)}
          actions={
            <>
              <BookViewSwitch view={bookPanel.view} onChange={bookPanel.setView} />
              {/* the refresh keeps its place while the depth chart is shown (market.css hides it, so the header does not change) */}
              <div class="ob-tools book-only">
                <Button small variant="ghost" onClick={book.reload} loading={book.loading && !!book.data} title={t('common.refresh')} aria-label={t('common.refresh')} data-testid="pair-refresh">
                  {'↻'}
                </Button>
              </div>
            </>
          }
        >
          <BookPanelBody view={bookPanel.view} depth={depthChart}>
            {!indexer ? <Banner tone="info">{t('market.book.noIndexer')}</Banner> : null}
            <ErrorBanner error={book.data ? null : book.error} title={t('pair.book.error')} onRetry={book.reload} data-testid="pair-book-error" />
            <StaleSince since={bookStaleSince} data-testid="pair-book-stale-since" />
            {unavailable ? <Banner tone="warn" data-testid="pair-book-unavailable" title={t('pair.book.unavailable')}>{t('pair.book.unavailableBody')}</Banner> : null}
            {book.data && !model ? <Banner tone="warn" data-testid="pair-book-mismatch">{t('pair.book.mismatch')}</Banner> : null}
            {indexer && (model ? !panelsOpen : book.loading && !book.data) ? (
              <BookFrame head={{ price: t('market.book.price'), size: t('pair.book.amount', { base: unitOf(baseInfo) }), total: t('pair.book.total', { quote: unitOf(quoteInfo) }) }} rows={bookRows} fitRef={bookFit} data-testid="pair-book-loading" />
            ) : null}
            {panelsOpen && model && model.empty ? <p class="muted center" data-testid="pair-book-empty">{t('pair.book.empty')}</p> : null}
            {panelsOpen && model && !model.empty ? <PairBook model={model} rows={bookRows} fitRef={bookFit} base={unitOf(baseInfo)} quote={unitOf(quoteInfo)} last={statsModel.last} onPick={onPick} /> : null}
            {/* the three sources of a level, said once (a bar at the row's left edge; the via-KAS price in italics) */}
            <div class="pair-legend" data-testid="pair-legend">
              {([['direct', 'Direct'], ['entry', 'Entry'], ['route', 'Route']] as const).map(([k, key]) => (
                <span key={k} class={`pair-legend-item pair-${k}`} title={t(`pair.book.legend${key}Hint`)} data-source={k}>
                  <i aria-hidden="true" />
                  {t(`pair.book.legend${key}`)}
                </span>
              ))}
            </div>
          </BookPanelBody>
        </Section>
      }
      chart={
        <Section
          title={t('market.chart.title')}
          help={<HelpTip label={t('market.chart.title')} data-testid="pair-chart-note">{t('pair.chart.note', { base: unitOf(baseInfo), quote: unitOf(quoteInfo) })}</HelpTip>}
          data-testid="chart-section"
          class="mkt-area-chart mkt-card"
        >
          <PriceChart indexer={indexer} token={`${props.base}/${props.quote}`} decimals={baseInfo.decimals} ticker={unitOf(baseInfo)} quoteTicker={unitOf(quoteInfo)} dp={dp} refreshKey={heavyKey} resyncKey={resyncKey} usd={spec} {...kascovChartGate(baseToken.kascovStatus, [{ token: props.base, decimals: baseInfo.decimals, priced: !!baseRow?.kascov?.spot }, { token: props.quote, decimals: quoteInfo.decimals, priced: !!quoteRow?.kascov?.spot }])} />
          {idleNote ? <p class="small muted" style="margin:6px 0 0" data-testid="pair-chart-idle">{idleNote}</p> : null}
        </Section>
      }
      ticket={
        <div class="stack mkt-area-ticket">
          {/* a dead Kaspa node: the one line (with its Retry) beside the ticket, whose own button is disabled meanwhile */}
          <NodeDownNote class="mkt-node-note" />
          {/* an open-list token in standalone mode: the rule of the token page, for either token */}
          {standalone && [baseToken, quoteToken].some((m) => !!m.row && scaleNeedsIndexer(m.row, m.open.reason, services.standalone?.carry.scaleOf(m.row.covenantId) != null)) ? (
            <Section title={t('market.ticket.title')} data-testid="ticket-unavailable" class="mkt-card">
              <Banner tone="warn" data-testid="ticket-standalone-scale">{t('market.ticket.standaloneScale')}</Banner>
            </Section>
          ) : (
            <OrderTicket token={baseInfo} quote={quoteInfo} prefill={prefill} facts={<TokenFacts rows={checkedRows} compact data-testid="ticket-token-facts" />} />
          )}
          <p class="small muted pair-my-orders-row">
            <a href="#/portfolio/open" data-testid="pair-my-orders">{t('pair.myOrders')}</a>
          </p>
        </div>
      }
      mine={wallet.info ? <OrdersView embed={{ base: props.base, quote: props.quote }} /> : undefined}
      activity={<MarketActivity market={{ kind: 'pair', base: props.base, quote: props.quote }} pairFills={pairFillsSrc} />}
      details={<PairDetails listed={choiceRows} rows={checkedRows} services={services} />}
    />
  );
}
