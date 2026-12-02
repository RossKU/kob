import { tokensWith } from '../../data/indexer';
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { marketPageTitle, pageTitle, useDocumentTitle } from '../../app/page-title';
import { useDeclarationLookup } from '../../app/use-declaration';
import { useFiat, useKasRate } from '../../app/use-fiat';
import { useServices, useWallet } from '../../app/context';
import { OrdersView } from '../orders/OrdersView';
import type { TicketPreset } from '../../app/router';
import { t } from '../../i18n';
import { Badge, Banner, Button, displayPriceDp, ErrorBanner, groupingPriceDp, Section, tickKasFraction, useAsync } from '../kit';
import { OrderTicket } from '../ticket/OrderTicket';
import { CrossCheckBanner } from './CrossCheckBanner';
import { NodeDownNote } from '../shell/NodeDownNote';
import { clockText, useStandalone } from '../shell/standalone';
import { buildBookModel, displayGroupSizes, groupSizesAt, inferTick, levelsFromView } from './book-model';
import { useStaleSince } from './book-stale';
import { BOOK_FETCH_DEPTH, useBookRows } from './book-rows';
import { useMarketToken } from './use-market-token';
import { FirstOrderDecimals } from './FirstOrderDecimals';
import { issuedDecimals } from '../../data/issued-decimals';
import { DepthChart } from './DepthChart';
import { useLiveRefresh, useMinGap } from './live';
import { basisToTokenSompi, depthFromBook, depthFromView, priceText, statsModel, tapeFromFills, tapeFromTrades } from './market-model';
import {
  INVERTED_GROUP_MULTIPLIERS, defaultInverted, depthFromBookFlipped, depthFromViewFlipped, flipDp, flippedBookView, flippedPriceText, invertedRegrouper, marketKey, nativeBookView, oppositeSide, pairLabel, ratioText,
  statsModelFlipped, tokensPerKas,
  type BookViewCtx,
} from './orientation';
import { useInverted } from './use-orientation';
import { MarketStats } from './MarketStats';
import { usdFlippedStatsModel, usdStatsModel } from './stats-usd';
import { BookFrame, BookGrouping, OrderBook, StaleSince } from './OrderBook';
import { MarketTrades } from './MarketTrades';
import { BookPanelBody, BookViewSwitch, bookPanelClass, useBookPanelView } from './BookTabs';
import { tokenDepthPick } from './depth-pick';
import { FavoriteStar } from './FavoriteStar';
import { isFavoriteToken, toggleToken, useFavorites } from './favorites';
import { FlipButton, MarketFrame, MarketShell, PairSelector } from './MarketBar';
import { ForgetMarket } from './ForgetMarket';
import { settled, supplyOf } from './market-list';
import { useHeldUntil } from './use-market-list';
import { openPair } from './market-nav';
import { displayedPair, marketFor, type DisplayedPair } from './market-select';
import { kascovChartGate } from './kascov-overlay';
import { PriceChart } from './PriceChart';
import { TokenFacts, tokenTitle } from './TokenBadges';
import { TokenDetails, TokenHeader } from './TokenHeader';
import { NotTradablePage } from './NotTradablePage';
import { useGenesisCheck } from './use-genesis-check';
import { applyGenesisCheck, buildTokenRows, scaleNeedsIndexer, tickerNoteOf, tradableRows, withShownRows } from './token-model';
import { tickerUnit } from '../../kob/registry';
import { MarketActivity } from '../activity/ActivityPage';
import { tradeRows } from './trades-model';
import './market.css';

const TAPE_LIMIT = 50;

/**
 * `#/market/<covenantId>`: an exchange layout. It has a title bar with the 24 h stats, then the
 * order book, the price chart and depth, and the order ticket. The activity log of the market
 * (ui/activity) runs full width, with the token facts below. Live, the WebSocket feed (`book:` and
 * `fills:`) triggers a debounced refetch. Without it the page polls every 5 s.
 */
/** The note above a ticket that a link filled in, per preset. */
export function linkFilledKey(ticket: TicketPreset | undefined): 'market.ticket.linkFilled' | 'market.ticket.linkFilledMarket' | 'market.ticket.linkFilledClose' {
  return ticket === 'close' ? 'market.ticket.linkFilledClose' : ticket === 'sell' || ticket === 'cover' ? 'market.ticket.linkFilledMarket' : 'market.ticket.linkFilled';
}

export function TokenPage(props: { covenantId: string; ticket?: TicketPreset; amount?: string; price?: string }) {
  const services = useServices();
  const wallet = useWallet();
  const { registry, indexer, kob, config } = services;
  const id = props.covenantId;
  const { favorites, change: changeFavorites } = useFavorites(config.network);
  // Standalone mode: the book, the trades and the figures come from the node, on top of what the
  // page last read from the indexer (data/stream-carry.ts).
  const sa = useStandalone(services.standalone);
  const standalone = sa?.active ? sa : null;
  const carry = standalone ? services.standalone?.carry ?? null : null;
  // The close of a position (My orders). `?ticket=sell&amount=N` is for a position bought first. It
  // opens the ticket on a market SELL of the N base units the position bought and has not sold yet.
  // `?ticket=cover&amount=N` is for a position sold first and opens a market BUY of the N it sold.
  // `?ticket=close` opens "close (sell all)".
  const [prefill, setPrefill] = useState<{ side?: 'buy' | 'sell'; price?: bigint; pricePerToken?: bigint; amount?: bigint; type?: 'close' | 'market'; seq?: number } | undefined>(
    props.ticket === 'close'
      ? { side: 'sell', type: 'close' }
      : props.ticket === 'cover' || props.ticket === 'sell'
        ? { side: props.ticket === 'cover' ? 'buy' : 'sell', type: 'market', ...(props.amount ? { amount: BigInt(props.amount) } : {}) }
        : props.ticket === 'ask'
          ? // the first sale of a token just created (Create token, "Sell at one price"): a limit sell of the amount at the price
            { side: 'sell', ...(props.amount ? { amount: BigInt(props.amount) } : {}), ...(props.price ? { pricePerToken: BigInt(props.price) } : {}) }
          : undefined,
  );
  // An order that a link filled in: a limit sell (side, amount, price), or a market sell, buy or
  // close (side, type, amount). It is said above the ticket until the book or the form replaces it,
  // because a link can name any price or amount.
  const linkFilled = useRef(prefill);
  const [liveKey, setLiveKey] = useState(0);
  // Bumps at most every HEAVY_REFRESH_GAP_MS on a busy market: the chart and the cross-check.
  const [heavyKey, setHeavyKey] = useState(0);
  // Bumps on a reorg or resync, when history may have changed and not only grown. The chart then
  // reloads in full instead of fetching only its newest bars.
  const [resyncKey, setResyncKey] = useState(0);
  // The chosen price grouping per orientation, in steps of KAS per token natively and of tokens per
  // KAS inverted.
  const [groupIdxNative, setGroupIdxNative] = useState(0);
  const [groupIdxInv, setGroupIdxInv] = useState(0);

  // a cut list lacking this token reads it by its id (R9: a token opened by id or link stays tradable)
  const tokens = useAsync((signal) => (indexer ? tokensWith(indexer, [id], { signal }) : Promise.resolve(null)), [indexer, !!standalone, id]);
  // A token the registry does not list is named by its verified KCC-23 declaration (the selector,
  // the title, the name).
  const declaredOf = useDeclarationLookup();
  const allRows = useMemo(() => buildTokenRows(registry, tokens.data ?? null, [], declaredOf), [registry, tokens.data, declaredOf]);
  // The pair selector offers only tokens this build can trade.
  const choiceRows = useMemo(() => tradableRows(allRows, kob.templates()), [allRows, kob]);
  // Another listed token uses this ticker, or it reads as KAS, so the title and the ticket get a short
  // note.
  // The decimals entered for the token's first order, per token. They are used only while no order
  // tells the scale.
  const [entered, setEntered] = useState<{ id: string; decimals: number } | null>(null);
  const enteredDecimals = entered && entered.id === id ? entered.decimals : null;
  // The token however it is known, its synthesised TokenInfo where it has no registry entry, and
  // how it is named (use-market-token.ts).
  const { row, headerRow, ticketInfo, open, held, pub, shown, onChain, kascovStatus } = useMarketToken(id, { rows: allRows, rowsLoading: tokens.loading, refreshKey: liveKey, decimals: enteredDecimals, declared: declaredOf });

  // KOB's own genesis check of the token, once per token and session (data/genesis-check.ts). It
  // gives "Genesis verified", "Genesis check failed", or "Genesis not verified" with the reason,
  // and replaces kascov's remark. A token the registry verified is not checked. The result gates
  // nothing.
  const genesisCheck = useGenesisCheck(headerRow ?? row ?? null);
  const checkedRow = useMemo(() => (headerRow ? applyGenesisCheck(headerRow, genesisCheck) : headerRow), [headerRow, genesisCheck]);

  // The pair selector's rows are the tradable tokens, with this token named as the page names it. A
  // token no list names has no row of its own and is added.
  const selectorRows = useMemo(() => withShownRows(choiceRows, [headerRow ?? row]), [choiceRows, headerRow, row]);

  // One row per order, with the levels summed here (book-model.ts). A curve sell order's levels
  // carry their `curve_level`, so the book can mark them.
  const book = useAsync((signal) => (indexer ? indexer.book(id, { depth: BOOK_FETCH_DEPTH, aggregate: false }, { signal }) : Promise.resolve(null)), [indexer, id]);
  // The latest trades, for the last price and the page's price precision. The list of trades is the
  // activity log below. They come from `/v1/trades`, or from the fill events of an indexer without
  // it.
  const trades = useAsync(
    async (signal) => {
      if (!indexer) return null;
      // The trades, the stats and the depth decorate the page, so they get a low fetch priority.
      // The order ticket's reads get a connection first.
      const v = await indexer.trades(id, { limit: TAPE_LIMIT }, { signal, priority: 'low' });
      if (v) return { kind: 'trades' as const, v };
      return { kind: 'fills' as const, v: await indexer.fills({ token: id, limit: TAPE_LIMIT }, { signal, priority: 'low' }) };
    },
    [indexer, id],
  );
  const stats = useAsync((signal) => (indexer ? indexer.stats(id, { signal, priority: 'low' }) : Promise.resolve(null)), [indexer, id]);
  const depth = useAsync((signal) => (indexer ? indexer.depth(id, { levels: 60 }, { signal, priority: 'low' }) : Promise.resolve(null)), [indexer, id]);
  // The book and the 24 h strip show together, once for the page. The price precision and the last
  // price of both come from the stats and the trades. The ticket waits for none of this, and a
  // refresh or a notice after that is shown as it comes.
  const panelsOpen = useHeldUntil(settled(book) && settled(trades) && settled(stats));

  // A live notice or a poll never aborts a pull in flight. It is folded into one pull right after
  // it (`refresh`), so a slow indexer still gets its answers through and is never asked twice for
  // the same thing. Only the manual button aborts and restarts.
  // The book and the trades follow every notice. The stats, the depth, the chart and the
  // cross-check are read at most every HEAVY_REFRESH_GAP_MS (`useMinGap`). The manual button reads
  // everything now.
  const heavy = useMinGap(() => {
    stats.refresh();
    depth.refresh();
    setHeavyKey((k) => k + 1);
  });
  const refreshAll = (manual = false, full = false) => {
    for (const r of manual ? [book, trades, stats, depth] : [book, trades]) {
      if (manual) r.reload();
      else r.refresh();
    }
    setLiveKey((k) => k + 1);
    if (full) setResyncKey((k) => k + 1);
    if (manual) {
      setHeavyKey((k) => k + 1);
      heavy.ran();
    } else heavy.call();
  };
  const mode = useLiveRefresh(services, [`book:${id}`, `fills:${id}`], (e) => !e.token || e.token === id, (full) => refreshAll(false, full));
  // Entering or leaving standalone mode reads everything again from the other source, in full. In
  // the mode, every change of what was seen does too.
  const saActive = !!standalone;
  const firstMode = useRef(true);
  useEffect(() => {
    if (firstMode.current) {
      firstMode.current = false;
      return;
    }
    refreshAll(true, true);
  }, [saActive]);
  useEffect(() => {
    if (standalone) refreshAll(false);
  }, [standalone?.version]);

  // Every book row carries its own scale. The market's is the token's standard scale
  // (`10^decimals`, at most 10^9), so prices are per whole token. The decimals are the registry's,
  // else the scale its orders set, else this browser's issuance of it, else 8. That is the same
  // rule as everywhere, and never base units.
  const decimals = row?.decimals ?? shown?.decimals ?? 8;
  const scale = row?.scale ?? null;
  const bookScale = scale ?? 1n;

  // Orientation (orientation.ts). It is TOKEN/KAS natively, the default of every market, a USD
  // reference token included, and KAS/TOKEN inverted. It is display only and needs the scale.
  const usdRef = services.config.quoteTokens[id.toLowerCase()] === 'USD';
  const [invertedChoice, toggleInverted, setInverted] = useInverted(marketKey('token', id), defaultInverted(usdRef));
  const canFlip = scale !== null;
  const inverted = invertedChoice && canFlip;
  // The unit of every price and amount on the page. It is KOB's name of the token, else the
  // creator's ticker (the same label rule as the list), else its covenant id.
  // A ticker that reads as KAS, or is not plain ASCII, carries 8 + 8 hex of the id, so no amount
  // here reads as native KAS.
  const ticker = headerRow?.ticker || shown?.ticker || '';
  const name = tickerUnit(ticker, id);
  const sharedTicker = tickerNoteOf(choiceRows, id, ticker);
  // The tab title is `EXKCC/KAS · KOB`. A token still being looked up, or with no name, is named
  // by its short id and never a whole covenant id. It is `Token not found` when nothing names it.
  useDocumentTitle(row || tokens.loading || held.loading || pub.loading ? marketPageTitle({ name: row ? name : null, id }, { name: 'KAS', id: 'kas' }) : pageTitle(t('market.token.notFound')));

  // The book without grouping. It gives the reference price of the page when there is neither a 24
  // h last price nor a trade.
  const refMid = useMemo(() => {
    const m = book.data ? buildBookModel(book.data, { scale: bookScale, depth: 1 }) : null;
    return m ? m.mid : null;
  }, [book.data]);
  // Price grouping uses the registry tick, or the step the visible prices sit on. The steps are
  // then scaled to the price, by its decade only, so they stay put.
  const midDecade = refMid !== null && refMid > 0n ? refMid.toString().length : 0;
  const baseTick = useMemo(() => {
    if (row?.tick && row.tick > 0n) return row.tick;
    return book.data ? inferTick([...levelsFromView(book.data.asks, bookScale), ...levelsFromView(book.data.bids, bookScale)].map((l) => l.price)) : 1n;
  }, [row?.tick, book.data]);

  const tape = useMemo(() => {
    const d = trades.data;
    if (!d) return undefined;
    return d.kind === 'trades' ? tapeFromTrades(d.v, TAPE_LIMIT) : tapeFromFills(tradeRows(d.v.items, bookScale, TAPE_LIMIT), scale);
  }, [trades.data, scale]);

  // One price precision for the whole page. It comes from the last trade, else the book. Natively
  // that is KAS per token and inverted it is tokens per KAS.
  const refPrice = useMemo((): { price: bigint; basis: bigint } | null => {
    const s = stats.data;
    if (s && s.last && /^\d+$/.test(s.last) && /^[1-9]\d*$/.test(s.price_basis)) return { price: BigInt(s.last), basis: BigInt(s.price_basis) };
    const r = tape?.rows.find((x) => x.price !== null);
    if (r && tape?.basis) return { price: r.price!, basis: tape.basis };
    if (refMid && scale) return { price: refMid, basis: scale };
    return null;
  }, [stats.data, tape, refMid, scale]);
  // Price decimals follow the kit's one display rule. That is about 5 significant digits of the
  // reference price and at most PRICE_DP_CAP decimals. The token's tick is not used, because it can
  // need 8 at 33 KAS. They are chosen once per market and shared by the book, the stats, the chart
  // and the depth chart, so one price reads the same everywhere. The whole price is in the title
  // where a cell shows less.
  const refPerToken = useMemo(() => (refPrice ? basisToTokenSompi(refPrice.price, decimals, refPrice.basis) : null), [refPrice, decimals]);
  const dpNative = useMemo(() => displayPriceDp(refPerToken), [refPerToken]);
  const dpFlipped = useMemo(() => flipDp(refPrice ? tokensPerKas(refPrice.price, decimals, refPrice.basis) : null), [refPrice, decimals]);
  const dp = inverted ? dpFlipped : dpNative;
  // The grouping steps of the book's selector start at the display step of the kit's price rule,
  // 10^-dp KAS, which is 0.001 at 34 KAS. They never start at the token's tick, because 1 sompi
  // reads 0.00000001. The steps are that and the three decades above it, each a multiple of the
  // tick. Without a reference price they are the tick's and the decades scaled to the book's price.
  const groups = useMemo(() => {
    if (refPerToken === null || !scale || scale <= 0n) return groupSizesAt(baseTick, midDecade ? 10n ** BigInt(midDecade - 1) * 2n : null);
    return displayGroupSizes(baseTick, dpNative, decimals, scale);
  }, [baseTick, midDecade, refPerToken, scale, decimals, dpNative]);
  const groupIdx = Math.min(inverted ? groupIdxInv : groupIdxNative, groups.length - 1);
  const group = groups[groupIdx]!;

  // The levels per side the card's height holds (book-rows.ts).
  const { rows: bookRows, fitRef: bookFit } = useBookRows();
  // The grouped book. When inverted, the steps are multiples of the displayed price step
  // (`orientation.ts`).
  const invMult = INVERTED_GROUP_MULTIPLIERS[Math.min(groupIdxInv, INVERTED_GROUP_MULTIPLIERS.length - 1)]!;
  const regroup = useMemo(() => (inverted && scale !== null ? invertedRegrouper({ decimals, scale, dp, mult: invMult }) : undefined), [inverted, scale, decimals, dp, invMult]);
  const freshModel = useMemo(
    () => (book.data ? buildBookModel(book.data, { scale: bookScale, depth: bookRows, group: inverted ? 0n : group, ...(regroup ? { regroup } : {}) }) : null),
    [book.data, bookScale, group, groupIdx, inverted, regroup, bookRows],
  );
  // The live book as it is. A crossed book, with matchers a moment behind, is drawn with a negative
  // spread like any other.
  const model = freshModel;
  // The book's own decimals are the page's, or fewer for a coarser grouping. The selector is also
  // the display precision, so a step of 0.01 reads two decimals. A flipped book keeps the page's.
  // Its steps are multiples of the displayed price step, so its rows show the same decimals at
  // every grouping.
  const groupDp = groupingPriceDp(group, decimals, scale);
  const bookDp = inverted ? dp : displayPriceDp(refPerToken, groupDp);
  // After a failed or late pull the last good book stays, and "stale since" says how old it is.
  const bookStaleSince = useStaleSince(book);
  const groupOptions = useMemo(
    () =>
      inverted
        ? INVERTED_GROUP_MULTIPLIERS.map((m, i) => ({ value: String(i), label: `${ratioText({ num: m, den: 10n ** BigInt(dp) }, dp, '').replace(/(\.\d*?)0+$/, '$1').replace(/\.$/, '')}` }))
        : groups.map((g, i) => ({ value: String(i), label: `${priceText(g, decimals, bookScale, 10).replace(/(\.\d*?)0+$/, '$1').replace(/\.$/, '')}` })),
    [inverted, groups, decimals, bookScale, dp],
  );

  // The KAS price whatever the display currency, for the thin-book marker of the 24 h change.
  const rate = useKasRate();
  // The token's fixed total supply, from the registry's genesis record, else kascov's. The
  // thin-book threshold scales with the token's fully diluted value.
  const supplyUnits = useMemo(() => (row ? supplyOf(row)?.units ?? null : null), [row?.info, row?.kascov]);
  const sm = useMemo(() => (inverted ? statsModelFlipped(stats.data ?? null, decimals, dp, rate, supplyUnits) : statsModel(stats.data ?? null, decimals, dp, rate, supplyUnits)), [stats.data, decimals, dp, inverted, rate, supplyUnits]);
  const last = useMemo(() => {
    if (sm.last) return { text: sm.last, side: sm.lastSide };
    const r = tape?.rows.find((x) => x.price !== null);
    if (!r) return null;
    if (inverted) return tape!.basis ? { text: flippedPriceText(r.price!, decimals, tape!.basis, dp), side: r.side ? oppositeSide(r.side) : null } : null;
    return { text: priceText(r.price!, decimals, tape!.basis ?? 0n, dp), side: r.side };
  }, [sm, tape, decimals, dp, inverted]);
  const statsForView = sm.last || !last ? sm : { ...sm, last: last.text, lastSide: last.side };
  // The USD display (Settings). The KAS tiles of the strip show dollars. A flipped market's prices
  // are tokens per KAS and stay, and its KAS volume tile is dollars.
  const fiat = useFiat();
  // The depth chart is a view of the order book's panel at every width, an "Order book | Depth"
  // switch.
  const bookPanel = useBookPanelView();
  const tapeLast = useMemo(() => {
    const r = tape?.rows.find((x) => x.price !== null);
    return r && tape?.basis ? { price: r.price!, basis: tape.basis } : null;
  }, [tape]);
  const usdStrip = useMemo(
    () => (fiat ? (inverted ? usdFlippedStatsModel(statsForView, stats.data ?? null, fiat) : usdStatsModel(statsForView, stats.data ?? null, decimals, fiat, name, tapeLast)) : null),
    [fiat, inverted, statsForView, stats.data, decimals, name, tapeLast],
  );

  const freshDepth = useMemo(() => {
    if (depth.data) return inverted ? depthFromViewFlipped(depth.data, decimals) : depthFromView(depth.data, decimals);
    // With no depth endpoint, or when it failed, use the depth of the book on screen.
    if ((depth.data === null || (depth.data === undefined && depth.error)) && freshModel && scale) {
      const full = buildBookModel(book.data!, { scale, depth: 60 });
      return inverted ? depthFromBookFlipped(full, decimals, scale) : depthFromBook(full, decimals, scale);
    }
    return null;
  }, [depth.data, freshModel, book.data, decimals, scale, inverted]);
  const depthSeries = freshDepth;

  const bookCtx: BookViewCtx = useMemo(
    () => ({
      name,
      decimals,
      scale: bookScale,
      dp: bookDp,
      tick: baseTick,
      labels: inverted
        ? { price: t('market.book.price'), size: t('market.book.size'), total: t('market.book.total'), units: t('market.book.units', { size: 'KAS', total: name }) }
        : { price: t('market.book.price'), size: t('market.book.size'), total: t('market.book.total'), units: t('market.book.units', { size: name, total: 'KAS' }) },
    }),
    [name, decimals, bookScale, bookDp, baseTick, inverted],
  );
  const bookView = useMemo(
    () => (model && !model.empty ? (inverted && scale !== null ? flippedBookView(model, bookCtx) : nativeBookView(model, bookCtx)) : null),
    [model, bookCtx, inverted, scale],
  );

  if (!row) {
    if (tokens.loading || held.loading || pub.loading) return <MarketFrame bookTitle={t('market.book.title')} data-testid="token-loading" />;
    return (
      <div class="stack" data-testid="token-not-found">
        {/* in standalone mode a token no list names is only not known there: the Trade tab keeps leading to it */}
        {standalone ? null : <ForgetMarket />}
        <Banner tone="warn" title={standalone ? t('market.token.standaloneUnknown') : t('market.token.notFound')}>
          {standalone ? t('market.token.standaloneUnknownBody', { id, time: clockText(standalone.sinceMs ?? Date.now()) }) : t('market.token.notFoundBody', { id })}
          {pub.reason ? <div data-testid="token-public-reason">{t(`market.public.${pub.reason}`)}</div> : null}
          {held.reason && held.reason !== 'not-held' ? <div data-testid="token-held-reason">{t(`market.held.${held.reason}`)}</div> : null}
          {!wallet.info ? <div data-testid="token-held-connect">{t('market.held.connect')}</div> : null}
        </Banner>
        <div><a href="#/market">{t('market.token.back')}</a></div>
      </div>
    );
  }

  // A registry token this build cannot trade has no market page here. The same holds for an
  // open-list token whose program it does not embed or does not trade on this network.
  if ((row.source === 'registry' && !row.tradable) || open.reason === 'program-unknown' || open.reason === 'program-ambiguous' || open.reason === 'program-unreviewed') {
    const reason = open.reason === 'program-unknown' || open.reason === 'program-ambiguous' || open.reason === 'program-unreviewed' ? t(`market.open.${open.reason}`) : row.reason ? t(`market.reason.${row.reason}`) : null;
    return <NotTradablePage ticker={row.ticker} covenantId={row.covenantId} reason={reason} />;
  }

  const info = row.info;
  const liveKind = standalone ? 'standalone' : mode;
  const liveBadge = (
    <Badge tone={mode === 'live' ? 'ok' : mode === 'polling' ? 'info' : 'neutral'} data-testid="live-indicator" title={t(`market.live.${liveKind}Hint`)}>
      {t(`market.live.${liveKind}`)}
    </Badge>
  );
  // Standalone mode with no resting orders of this market read from the indexer before, so it is on
  // from the start. The book holds only what the node showed since.
  const partialSince = standalone && carry?.ordersAt(id) == null ? standalone.sinceMs : null;
  // An open-list token is traded in standalone mode only with decimals known without the indexer,
  // from its declaration or its program's default. The scale its orders seen since the mode started
  // use is no evidence of the market's.
  const standaloneScaleBlocked = !!standalone && scaleNeedsIndexer(row, open.reason, carry?.scaleOf(id) != null);
  // The pair selector. A change of side leads to another market. The same token with the other
  // order is only a flip.
  const onPair = (next: DisplayedPair) => {
    const m = marketFor(next);
    if (m && m.route.name === 'token' && m.route.covenantId === id && m.inverted !== null) {
      if (canFlip) setInverted(m.inverted);
      return;
    }
    openPair(next);
  };

  // A click on the depth chart fills the ticket's price like a click on a book row. The side of the
  // ticket stays. The price is computed at the price under the pointer, on the market's price step,
  // with the clicked side's rounding. On a flipped market the chart's bid side is the native ask
  // side, so the rounding is the other way round there.
  const onPickDepth = (side: 'bid' | 'ask', price: number) => {
    if (scale === null) return;
    const p = tokenDepthPick(side, price, { inverted, decimals, scale: bookScale, tick: baseTick });
    if (p) setPrefill((q) => ({ price: p.price, seq: (q?.seq ?? 0) + 1 }));
  };
  const depthChart = (
    <DepthChart onPick={onPickDepth} fiat={inverted ? fiat : null} series={depthSeries} loading={!!indexer && depth.data === undefined && !depth.error} unavailable={!!depth.error && !!book.error && !depthSeries} ticker={inverted ? 'KAS' : name} priceUnit={inverted ? t('market.stats.unitOf', { base: 'KAS', quote: name }) : t('market.stats.unitOf', { base: name, quote: 'KAS' })} inverted={inverted} dp={dp} amountDp={inverted ? Math.min(tickKasFraction(baseTick), 4) : Math.min(decimals, 4)} source={depth.data ? 'depth' : 'book'} />
  );

  // The 24 h figures, in the market bar. The book and the strip show together, once for the page.
  const statsStrip = panelsOpen ? (
    <MarketStats open model={usdStrip?.model ?? statsForView} ticker={name} inverted={inverted} loading={!!indexer && stats.data === undefined && stats.loading} unsupported={stats.data === null && !!indexer}
      {...(usdStrip ? { usd: true, lastTitle: usdStrip.lastTitle, titles: usdStrip.titles } : {})} />
  ) : (
    <MarketStats model={statsModel(null, decimals, dp)} ticker={name} inverted={inverted} loading unsupported={false} />
  );

  return (
    <MarketShell
      data-testid="token-page"
      attrs={{ 'data-token': id }}
      header={
        <TokenHeader
          row={checkedRow ?? row}
          sharedTicker={sharedTicker}
          stats={statsStrip}
          badges={liveBadge}
          pair={
            <>
              <PairSelector pair={displayedPair(id, null, inverted)} rows={selectorRows} onChange={onPair} />
              {canFlip ? <FlipButton pair={pairLabel(name, !inverted)} pressed={inverted} onClick={toggleInverted} /> : null}
            </>
          }
          tools={<FavoriteStar on={isFavoriteToken(favorites, id)} name={tokenTitle(checkedRow ?? row)} onToggle={() => changeFavorites((f) => toggleToken(f, id))} data-testid="token-page-favorite" />}
        />
      }
      notices={
        <>
          {shown?.declarationConflicts?.length ? (
            <Banner tone="warn" title={t('market.declaration.conflictTitle')} data-testid="declaration-conflict">
              {t('market.declaration.conflict', { fields: shown.declarationConflicts.map((f) => t(`token.note.field.${f}`)).join(', ') })}
            </Banner>
          ) : null}
          <CrossCheckBanner token={id} refreshKey={heavyKey} />
        </>
      }
      book={
        <Section
          title={t('market.book.title')}
          data-testid="book-section"
          class={bookPanelClass(bookPanel.view)}
          actions={
            <>
              <BookViewSwitch view={bookPanel.view} onChange={bookPanel.setView} />
              {/* the book's own controls keep their place while the depth chart is shown (market.css hides them, so the header does not change) */}
              <div class="ob-tools book-only">
                {/* the steps come from the book's tick: no book on screen yet (loading, indexer unreachable), no grouping to offer */}
                {book.data && panelsOpen ? <BookGrouping options={groupOptions} value={String(groupIdx)} onChange={(v) => (inverted ? setGroupIdxInv : setGroupIdxNative)(Math.max(0, Number(v) || 0))} /> : null}
                {/* the glyph itself spins while the book is pulled: no spinner is added to the header, so the grouping box beside it never moves */}
                <Button small variant="ghost" onClick={() => refreshAll(true)} title={t('common.refresh')} aria-label={t('common.refresh')} aria-busy={book.loading && !!book.data ? 'true' : undefined} data-testid="book-refresh">
                  <span class={`refresh-glyph${book.loading && !!book.data ? ' is-spinning' : ''}`} aria-hidden="true">{'↻'}</span>
                </Button>
              </div>
            </>
          }
        >
          <BookPanelBody view={bookPanel.view} depth={depthChart}>
            {!indexer ? <Banner tone="info">{t('market.book.noIndexer')}</Banner> : null}
            {partialSince !== null ? (
              <p class="small muted book-stale-since" title={t('market.book.partialHint')} data-testid="book-partial">{t('market.book.partial', { time: clockText(partialSince) })}</p>
            ) : null}
            {/* with a book on screen a failed pull is only the subtle marker below; the banner is for a page that has no book to show */}
            <ErrorBanner error={book.data ? null : book.error} title={t('market.book.error')} onRetry={book.reload} data-testid="book-error" />
            <StaleSince since={bookStaleSince} />
            {indexer && (model ? !panelsOpen : book.loading) ? <BookFrame head={bookCtx.labels} rows={bookRows} fitRef={bookFit} data-testid="book-loading" /> : null}
            {panelsOpen && model && model.empty ? <p class="muted center" data-testid="book-empty">{t('market.book.empty')}</p> : null}
            {panelsOpen && bookView ? <OrderBook view={bookView} rows={bookRows} fitRef={bookFit} last={last} inverted={inverted} token={name} onPick={(_side, price) => setPrefill((p) => ({ price, seq: (p?.seq ?? 0) + 1 }))} /> : null}
          </BookPanelBody>
        </Section>
      }
      chart={
        <Section title={t('market.chart.title')} data-testid="chart-section" class="mkt-area-chart mkt-card">
          <PriceChart indexer={indexer} token={id} decimals={decimals} ticker={name} dp={dp} refreshKey={heavyKey} resyncKey={resyncKey} inverted={inverted} {...kascovChartGate(kascovStatus, [{ token: id, decimals, priced: !!headerRow?.kascov?.spot }])} />
        </Section>
      }
      ticket={
        <div class="stack mkt-area-ticket mkt-has-trades">
          {/* a dead Kaspa node: the one line (with its Retry) beside the ticket, whose own button is disabled meanwhile */}
          <NodeDownNote class="mkt-node-note" />
          {standaloneScaleBlocked ? (
            <Section title={t('market.ticket.title')} data-testid="ticket-unavailable" class="mkt-card">
              <Banner tone="warn" data-testid="ticket-standalone-scale">{t('market.ticket.standaloneScale')}</Banner>
            </Section>
          ) : info && row.tradable ? (
            <div data-testid="ticket-container">
              {/* the unit of a token that declares none is the indexer's market scale: said, never shown as the token's own */}
              {info.openScale === 'orders' ? <Banner tone="info" data-testid="ticket-scale-indexer">{t('market.ticket.scaleIndexer', { decimals: info.decimals })}</Banner> : null}
              {info.openScale === 'entered' ? (
                <Banner tone="info" data-testid="first-order-entered">
                  {t('market.first.entered', { decimals: info.decimals })}{' '}
                  <Button small variant="ghost" onClick={() => setEntered(null)} data-testid="first-order-change">{t('market.first.change')}</Button>
                </Banner>
              ) : null}
              {linkFilled.current && prefill === linkFilled.current ? <Banner tone="warn" data-testid="ticket-link-filled">{t(linkFilledKey(props.ticket))}</Banner> : null}
              {wallet.networkMismatch ? <Banner tone="error" data-testid="ticket-network-blocked">{t('market.ticket.networkBlocked')}</Banner> : null}
              <OrderTicket token={ticketInfo ?? info} prefill={prefill} inverted={inverted} facts={<TokenFacts rows={[checkedRow ?? row]} compact data-testid="ticket-token-facts" />} />
            </div>
          ) : open.reason === 'no-scale' ? (
            <FirstOrderDecimals key={id} known={issuedDecimals(services.config.network, id)} claim={headerRow?.kascov?.decimals ?? null} onSet={(d) => setEntered({ id, decimals: d })} />
          ) : (
            <Section title={t('market.ticket.title')} data-testid="ticket-unavailable" class="mkt-card">
              <Banner tone="warn" data-testid="ticket-untradable">
                {row.source === 'kascov'
                  ? pub.loading || pub.reason === null
                    ? t('market.public.loading')
                    : t('market.public.unverified', { reason: t(`market.public.${pub.reason}`) })
                  : open.reason === 'book-unavailable'
                  ? t('market.ticket.untradableBook', { reason: t(`market.open.${open.reason}`) })
                  : open.reason
                  ? t('market.ticket.untradable', { reason: t(`market.open.${open.reason}`) })
                  : open.loading
                    ? t('market.open.loading')
                    : row.reason
                      ? t('market.ticket.untradable', { reason: t(`market.reason.${row.reason}`) })
                      : t('market.ticket.untradableUnknown')}
                {/* decimals entered for a first order, but the market has a scale now (an order came first): drop them, never trade at both */}
                {open.reason === 'scale-conflict' ? (
                  <div>
                    <Button small variant="ghost" onClick={() => setEntered(null)} data-testid="first-order-clear">{t('market.first.clear')}</Button>
                  </div>
                ) : null}
              </Banner>
            </Section>
          )}
          {/* the recent fills of this market in the room the row's drag handle gives the column under the ticket card (market.css shows it from 132 px of room); read from the tape above */}
          <MarketTrades tape={tape} decimals={decimals} dp={dp} inverted={inverted} ticker={name} />
        </div>
      }
      mine={wallet.info ? <OrdersView embed={{ base: id, quote: null }} /> : undefined}
      activity={<MarketActivity market={{ kind: 'token', token: id }} />}
      details={<TokenDetails row={row} services={services} note={onChain ? shown : null} {...(checkedRow ? { checked: checkedRow } : {})} />}
    />
  );
}
