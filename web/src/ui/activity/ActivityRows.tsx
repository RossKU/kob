// The activity log's rows, built to stay still while the list is live.
// - Each row is a keyed, memoized component whose cells render again only when what they show
//   changed. ActivityStore keeps an unchanged row's object.
// - Rows sit at fixed heights and move by a transform when a row arrives above them, so nothing
//   shifts in the layout.
// - The confirmation cell follows the chain on its own from one shared one-second clock, and
//   renders only when its value changes.
import { kasPerTokenToUsd, kasTitleOf, rateTitle, sompiToUsd, usdText, usdTextFit, type Fiat } from '../../app/fiat';
import { navigate, pairRoute, tokenRoute } from '../../app/router';
import { memo } from 'preact/compat';
import { useEffect, useState } from 'preact/hooks';
import { t } from '../../i18n';
import type { Hex } from '../../kob/types';
import { formatKas, pow10 } from '../../kob/units';
import { displayPriceText, exactPriceText, formatRowTime, rowTimeTitle } from '../kit';
import { TokenIcon } from '../market/TokenIcon';
import { SETTLE_DAA, amountCell, confirmationsAt, daaNow, marketKeyOf, walletBody, type ActivityRow, type MarketRef } from './activity-model';
import { KindIcon, kindLabel } from './ActivityIcons';

/**
 * How tokens and markets are named. It is one object per registry and network, so the rows' props
 * stay equal between renders.
 */
export interface RowFormat {
  nameOf(token: Hex): string;
  decimalsOf(token: Hex): number;
  marketText(m: MarketRef): string;
  explorerHost: string;
  /** The USD display in force (Settings): the KAS value line and price are dollars. Null is KAS. */
  fiat: Fiat | null;
}

// ---- The shared clock

const tickers = new Set<() => void>();
let timer: ReturnType<typeof setInterval> | null = null;

/** Calls `fn` every second while subscribed. One interval serves every cell of every log. */
function onTick(fn: () => void): () => void {
  tickers.add(fn);
  timer ??= setInterval(() => tickers.forEach((f) => f()), 1000);
  return () => {
    tickers.delete(fn);
    if (!tickers.size && timer) {
      clearInterval(timer);
      timer = null;
    }
  };
}

/**
 * The confirmation cell: the count and its pie up to SETTLE_DAA, then ✓. It re-renders itself,
 * not its row, when the count it shows changes.
 */
const ConfCell = memo(function ConfCell(props: { daa: number; confirmations: number | null; settled: boolean; chainDaa: number | null; chainAt: number | null }) {
  const at = () => confirmationsAt(props, daaNow(props.chainDaa !== null && props.chainAt !== null ? { daa: props.chainDaa, atMs: props.chainAt } : null, Date.now()));
  const [conf, setConf] = useState(at);
  useEffect(() => {
    const update = () => {
      const next = at();
      setConf((c) => (c.n === next.n && c.settled === next.settled ? c : next));
    };
    update();
    if (props.settled) return;
    return onTick(update);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [props.daa, props.confirmations, props.settled, props.chainDaa, props.chainAt]);
  const title = conf.settled
    ? t('activity.conf.settledTitle', { total: SETTLE_DAA })
    : conf.n !== null
      ? t('activity.conf.title', { n: conf.n, total: SETTLE_DAA, s: Math.max(0, Math.ceil((SETTLE_DAA - conf.n) / 10)) })
      : undefined;
  return (
    <span class="act-c-conf act-num" role="cell" title={title} data-settled={conf.settled ? 'true' : 'false'}>
      {conf.settled ? (
        <span class="act-ok" aria-hidden="true">{'✓'}</span>
      ) : (
        <>
          {/* always three figures wide (figure spaces before it): a count that grows moves nothing */}
          <span>{(conf.n === null ? '…' : String(conf.n)).padStart(3, ' ')}</span>
          <i class="act-pie" style={`--p:${Math.min(100, Math.round(((conf.n ?? 0) / SETTLE_DAA) * 100))}`} aria-hidden="true" />
        </>
      )}
    </span>
  );
});

// ---- Rows

/** The rows' places while the first rows are held: as tall as a row, with its columns. */
export function RowsSkeleton(props: { rows: number }) {
  return (
    <div role="status" aria-label={t('common.loading')} data-testid="activity-loading">
      {Array.from({ length: props.rows }, (_, i) => (
        <div key={i} class="act-row act-skel" aria-hidden="true">
          <span class="act-c-ty"><i class="skeleton act-skel-ty" /></span>
          <span class="act-c-mk"><i class="skeleton act-skel-mk" /></span>
          <span class="act-c-tx"><i class="skeleton skeleton-line" /></span>
          <span class="act-c-who"><i class="skeleton skeleton-line" /></span>
          <span class="act-c-amt act-num"><i class="skeleton skeleton-line" /></span>
          <span class="act-c-px act-num"><i class="skeleton skeleton-line" /></span>
          <span class="act-c-conf act-num"><i class="skeleton skeleton-line" /></span>
          <span class="act-c-time act-num"><i class="skeleton skeleton-line" /></span>
        </div>
      ))}
    </div>
  );
}

export interface RowProps {
  row: ActivityRow;
  /** The row's place in the list: its offset, applied as a transform, never a layout change. */
  i: number;
  fresh: boolean;
  /** One of the first rows, on their way in. */
  rise: boolean;
  href: string | null;
  /** The order owners' addresses, newline-separated. It is '' while none is known. */
  addrs: string;
  /** An owner is still being looked up. */
  pending: boolean;
  chainDaa: number | null;
  chainAt: number | null;
  /**
   * Today's date. The time column shows HH:MM:SS for today and YYYY-MM-DD HH:MM before, as the
   * kit's `formatRowTime` does.
   */
  today: string;
  /** The fraction digits of the whole Price column (`logPriceDp`), so decimal points line up. */
  priceDp: number;
  fmt: RowFormat;
  /** An order of the row names the connected key: its icons are gated as the wallet's. */
  mine?: boolean;
}

/** One row: a link to the transaction in a new tab, keyed by its txid. It moves by a transform. */
export const ActivityRowView = memo(function ActivityRowView(props: RowProps) {
  const r = props.row;
  const kindText = r.kinds.length > 1 ? r.kinds.map((k) => kindLabel(k, r.side)).join(' + ') : kindLabel(r.kind, r.side);
  // The full timestamp with the zone, where the time cell shows the short form. A placement's time
  // is estimated from its DAA score, and a row without any shows the score.
  const fullTime = r.timeMs !== null ? `${rowTimeTitle(r.timeMs)}${r.timeEstimated ? ` (${t('activity.timeEstimated')})` : ''}` : `DAA ${r.daa}`;
  const amount = amountOf(r, props.fmt);
  const label = t('activity.rowLabel', {
    kind: kindText, market: props.fmt.marketText(r.market), amount: amount.text, conf: r.settled ? t('activity.conf.settled') : t('activity.conf.confirming'), time: fullTime, explorer: props.fmt.explorerHost,
  });
  const attrs = {
    role: 'row' as const,
    class: `act-row${props.fresh ? ' fresh' : ''}${props.rise ? ' ml-in' : ''}`,
    style: `--i:${props.i}`,
    'data-testid': 'activity-row',
    'data-kind': r.kind,
    'data-side': r.side ?? '',
    'data-txid': r.txid,
    'data-market': marketKeyOf(r.market),
    'data-mine': props.mine ? '1' : '0',
    'aria-label': label,
    title: `${kindText} · ${t('activity.openTx', { explorer: props.fmt.explorerHost })}`,
  };
  const cells = <RowCells {...props} fullTime={fullTime} />;
  return props.href ? (
    <a {...attrs} href={props.href} target="_blank" rel="noopener noreferrer">
      {cells}
    </a>
  ) : (
    <div {...attrs}>{cells}</div>
  );
});

/**
 * The cells of a row, rendered again only when what they show changed. A row that moves or stops
 * flashing does not change them.
 */
const RowCells = memo(
  function RowCells(props: RowProps & { fullTime: string }) {
    const r = props.row;
    const fmt = props.fmt;
    const addrs = props.addrs ? props.addrs.split('\n') : [];
    const amount = amountOf(r, fmt);
    const px = r.price ? priceRange(r.price, r.market.kind === 'token' ? fmt.decimalsOf(r.market.token) : 0, props.priceDp, r.market.kind === 'token' ? fmt.fiat : null) : null;
    const price = px ? px.text : '—';
    return (
      <>
        <span class="act-c-ty" role="cell">
          <KindIcon kind={r.kind} side={r.side} />
        </span>
        <span class="act-c-mk" role="cell" title={fmt.marketText(r.market)}>
          <MarketIcons market={r.market} nameOf={fmt.nameOf} label={fmt.marketText(r.market)} mine={props.mine} />
          {r.moreMarkets > 0 ? <span class="act-more" title={t(r.moreMarkets === 1 ? 'activity.moreMarketsTitle.one' : 'activity.moreMarketsTitle.other', { n: r.moreMarkets })}>{t('activity.moreMarkets', { n: r.moreMarkets })}</span> : null}
          <span class="act-txm" title={r.txid}>{r.txid}</span>
        </span>
        {/* the whole id: as much of it as the column has room for, then an ellipsis at its end (no middle ellipsis); the link and the title have it whole */}
        <span class="act-c-tx" role="cell" title={r.txid}>{r.txid}</span>
        <span class="act-c-who" role="cell" title={addrs.length ? t(addrs.length === 1 ? 'activity.wallet.title.one' : 'activity.wallet.title.other', { list: addrs.join(', ') }) : undefined} data-testid="activity-wallet">
          {addrs.length ? (
            addrs.slice(0, 2).flatMap((a, i) => [
              ...(i > 0 ? [<i key="s" class="act-sep" aria-hidden="true">{'⇄'}</i>] : []),
              <span key={a} class="act-w">{walletBody(a)}</span>,
            ])
          ) : (
            <span class="act-w muted">{props.pending ? t('activity.wallet.pending') : t('activity.wallet.unknown')}</span>
          )}
          {addrs.length > 2 ? <i class="act-sep">{`+${addrs.length - 2}`}</i> : null}
          {r.placed > 1 ? <i class="act-tag" title={t('activity.wallet.ladderTitle', { n: r.placed })}>{t('activity.wallet.ladder', { n: r.placed })}</i> : null}
          {r.counterparty ? <i class="act-tag">{t(`activity.cp.${r.counterparty}`)}</i> : null}
        </span>
        <span class={`act-c-amt act-num${r.side ? ` act-${r.side}` : ''}`} role="cell" title={amount.exact ?? undefined}>
          <b>{amount.text}</b>
          {amount.sub ? <span class="act-sub" title={amount.subTitle ?? undefined}>{amount.sub}</span> : null}
        </span>
        <span class="act-c-px act-num" role="cell" title={px ? px.title : undefined}>{price}</span>
        <ConfCell daa={r.daa} confirmations={r.confirmations} settled={r.settled} chainDaa={props.chainDaa} chainAt={props.chainAt} />
        <span class="act-c-time act-num" role="cell" title={props.fullTime}>{formatRowTime(r.timeMs, Date.parse(props.today))}</span>
      </>
    );
  },
  (a, b) => a.row === b.row && a.addrs === b.addrs && a.pending === b.pending && a.chainDaa === b.chainDaa && a.chainAt === b.chainAt && a.today === b.today && a.priceDp === b.priceDp && a.fmt === b.fmt && a.fullTime === b.fullTime,
);

/**
 * The amount cell's two lines: the token amount and its KAS value. A pair shows the B amount and a
 * pair placement shows its side. The exact figures go to the titles.
 */
function amountOf(r: ActivityRow, fmt: RowFormat): { text: string; sub: string; subTitle: string | null; exact: string | null } {
  const token = r.amount?.token ?? null;
  const a = r.amount && token ? amountCell(r.amount.units, fmt.decimalsOf(token)) : null;
  const text = a && token ? `${a.text} ${fmt.nameOf(token)}` : '—';
  let sub = '';
  let subTitle: string | null = null;
  // A pair placement keeps its side on the second line. Its quote amount is there to turn the row
  // round on the other orientation's page.
  if (r.kind === 'placed' && r.pairSide) sub = t(r.pairSide === 'ask' ? 'activity.pairAsk' : 'activity.pairBid');
  else if (r.value?.kind === 'kas' && fmt.fiat) {
    // Dollars, with the exact KAS figure and the rate in the tooltip.
    sub = usdTextFit(sompiToUsd(r.value.sompi, fmt.fiat.rate), 16);
    subTitle = kasTitleOf(formatKas(r.value.sompi, { group: ',' }), fmt.fiat);
  } else if (r.value?.kind === 'kas') {
    const v = amountCell(r.value.sompi, 8, 16);
    sub = `${v.text} KAS`;
    subTitle = v.exact ? `${v.exact} KAS` : null;
  } else if (r.value?.kind === 'token') {
    const v = amountCell(r.value.units, fmt.decimalsOf(r.value.token));
    sub = `${v.text} ${fmt.nameOf(r.value.token)}`;
    subTitle = v.exact ? `${v.exact} ${fmt.nameOf(r.value.token)}` : null;
  } else if (r.pairSide) sub = t(r.pairSide === 'ask' ? 'activity.pairAsk' : 'activity.pairBid');
  return { text, sub, subTitle, exact: a?.exact && token ? `${a.exact} ${fmt.nameOf(token)}` : null };
}

/**
 * One token icon for a KAS book, and `A / B` for a pair, with the tickers in the cell's title and
 * the row's label. It leads to that market, and the rest of the row leads to the transaction.
 */
function MarketIcons(props: { market: MarketRef; nameOf: (t: Hex) => string; label: string; mine?: boolean }) {
  const m = props.market;
  const icon = (id: Hex) => <TokenIcon row={{ covenantId: id, ticker: props.nameOf(id), kascov: null }} size={22} anonymous scope={props.mine ? 'wallet' : undefined} />;
  const open = (e: Event) => {
    e.preventDefault();
    e.stopPropagation();
    navigate(m.kind === 'token' ? tokenRoute(m.token) : pairRoute(m.base, m.quote));
  };
  return (
    <span
      class="act-mk act-mk-link"
      role="link"
      tabIndex={0}
      aria-label={props.label}
      data-testid="activity-market-link"
      onClick={open}
      onKeyDown={(e) => {
        if (e.key === 'Enter') open(e);
      }}
    >
      {m.kind === 'token' ? icon(m.token) : (
        <>
          {icon(m.base)}
          <span class="act-sl" aria-hidden="true">/</span>
          {icon(m.quote)}
        </>
      )}
    </span>
  );
}

/**
 * KAS per whole token with the column's fixed decimals (`dp`, the display rule, one number for the
 * whole column). A ladder shows its range. The cell's title has the exact price, every digit. With
 * `fiat` it is dollars per whole token, and `title` carries the exact KAS price and the rate.
 */
function priceRange(p: { low: bigint; high: bigint; scale: bigint }, decimals: number, dp: number, fiat: Fiat | null = null): { text: string; title: string } {
  const one = (x: bigint) => displayPriceText(x, decimals, p.scale, dp);
  const exact = (x: bigint) => exactPriceText(x, decimals, p.scale);
  const kas = p.low === p.high ? one(p.low) : `${one(p.low)}–${one(p.high)}`;
  const kasExact = p.low === p.high ? exact(p.low) : `${exact(p.low)}–${exact(p.high)}`;
  if (!fiat) return { text: kas, title: kasExact };
  // KAS per whole token is price x 10^decimals / (scale x 1e8).
  const usd = (x: bigint) => usdText(kasPerTokenToUsd({ num: x * pow10(decimals), den: (p.scale > 0n ? p.scale : 1n) * 100_000_000n }, fiat.rate));
  const text = p.low === p.high ? usd(p.low) : `${usd(p.low)}–${usd(p.high)}`;
  return { text, title: `${kasExact} KAS · ${rateTitle(fiat)}` };
}
