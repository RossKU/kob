// The wallet's direct fills from the book (kob/takes.ts) as lines of the Portfolio tables: an
// attempt in Order history, with its status, and a filled take in Trade history. They are plain
// lines with the tables' own cells. There is nothing to cancel and no details to open.
import type { JSX } from 'preact';
import { useTxUrl } from '../../app/explorer';
import { useFiat } from '../../app/use-fiat';
import { RAW_TOKEN_DECIMALS, t } from '../../i18n';
import { tickerUnit, type TokenInfo } from '../../kob/registry';
import { Amount, Badge, CopyText, type Tone } from '../kit';
import { DtCell, DtGroup, DtRow, MarketCell, MoneyCell, Num, TimeCell } from '../kit/DataTable';
import { IdentityBlock } from '../market/Fingerprint';
import type { KascovMeta } from '../market/token-model';
import { amountCell, tokenUnit } from './cells';
import { takeKas, takePrice, takeReasonText, takeRowStatus, type TakeRowStatus, type TakeView } from './take-history';

const STATUS_TONE: Record<TakeRowStatus, Tone> = { filled: 'neutral', pending: 'info', 'not-filled': 'warn' };

/**
 * The market text of a take: the token against KAS. A token without a name of its own is its whole
 * covenant id, which the cell wraps (never shortened in the middle).
 */
export function takeMarketText(e: Pick<TakeView, 'token'>, token: TokenInfo | undefined): string {
  return `${token ? tickerUnit(token.ticker, token.covenantId) : e.token}/KAS`;
}

interface TakeLineProps {
  take: TakeView;
  token: TokenInfo | undefined;
  iconOf?: ((covenantId: string) => KascovMeta | null) | undefined;
  priceDp?: number | undefined;
  kasDp?: number | undefined;
}

function shared(p: TakeLineProps) {
  const e = p.take;
  const decimals = p.token?.decimals ?? RAW_TOKEN_DECIMALS;
  const amount = amountCell(BigInt(e.amount), decimals);
  const unit = tokenUnit(p.token?.ticker, e.token);
  const identity = <IdentityBlock scope="wallet" row={{ covenantId: e.token, ticker: p.token?.ticker ?? '', kascov: p.iconOf?.(e.token) ?? null }} size="sm" />;
  const unix = e.atUnix !== null ? Number(e.atUnix) : null;
  return { e, decimals, amount, unit, identity, unix, price: takePrice(e), kas: takeKas(e), market: takeMarketText(e, p.token), href: `#/market/${e.token}` };
}

/**
 * One attempt in Order history: time, market, "Fill from the book", side, the price and amount it
 * tried, what it traded and its status. "Filled" names its transaction, "Not filled" says why.
 */
export function TakeHistoryRow(props: TakeLineProps) {
  const fiat = useFiat();
  const txUrl = useTxUrl();
  const s = shared(props);
  const status = takeRowStatus(s.e);
  const filled = status === 'filled';
  const reason = takeReasonText(s.e);
  const price = (v: bigint | null): JSX.Element =>
    v !== null ? <Amount kind="price" value={v} decimals={s.decimals} scale={BigInt(s.e.scale)} unit={false} {...(props.priceDp !== undefined ? { fraction: props.priceDp } : {})} group fiat={fiat} class="dt-val" /> : <Num value="—" />;
  return (
    <DtGroup class="or-group" data-testid={`take-row-${s.e.txid}`} data-status={status} data-type="take" data-side={s.e.side} data-live="0">
      <DtRow class="or-line">
        <TimeCell unix={s.unix} label={t('orders.col.time')} class="or-time" />
        <MarketCell name={s.market} href={s.href} identity={s.identity} side={s.e.side} kind={t('orders.take.type')} class="or-market" nameClass="or-market-name" />
        <DtCell k="type" label={t('orders.col.type')} card="hidden" class="or-type" title={t('orders.take.type')}>{t('orders.take.type')}</DtCell>
        <DtCell k="side" label={t('orders.col.side')} card="hidden" class={`or-side ${s.e.side === 'buy' ? 'dt-side-buy' : 'dt-side-sell'}`}>{t(`common.side.${s.e.side}`)}</DtCell>
        <DtCell k="price" label={t(fiat ? 'orders.col.priceLineUsd' : 'orders.col.priceLine')} num class="or-price">{price(s.price)}</DtCell>
        <DtCell k="amount" label={t('orders.col.amount')} num class="or-amount"><Num value={s.amount.text} title={s.amount.title} unit={s.unit.text} unitTitle={s.unit.title} /></DtCell>
        <DtCell k="total" label={t(fiat ? 'orders.col.tradedUsd' : 'orders.col.traded')} num class="or-value"><MoneyCell kas={filled ? s.kas : null} unit={false} {...(props.kasDp !== undefined ? { fraction: props.kasDp } : {})} /></DtCell>
        <DtCell k="avg" label={t(fiat ? 'orders.col.avgPriceUsd' : 'orders.col.avgPrice')} card="hidden" num class="or-avg">{price(filled ? s.price : null)}</DtCell>
        <DtCell k="filled" label={t('orders.col.filled')} card="meter" num class="or-filled">
          <span class="num">{filled ? <Num value={s.amount.text} title={s.amount.title} unit={s.unit.text} unitTitle={s.unit.title} /> : <span class="dt-val">—</span>}</span>
        </DtCell>
        <DtCell k="status" label={t('orders.col.status')} card="status" class="or-status" data-testid={`take-status-${s.e.txid}`}>
          <Badge tone={STATUS_TONE[status]}>{t(`orders.take.status.${status}`)}</Badge>
        </DtCell>
        <DtCell k="toggle" card="toggle" />
      </DtRow>
      {/* why it did not fill, or the transaction that filled: a line under the row, across it */}
      {reason !== null ? (
        <div class="dt-rownote" data-testid={`take-reason-${s.e.txid}`}>{t('orders.take.reasonLine', { reason })}</div>
      ) : (
        <div class="dt-rownote">
          <CopyText value={s.e.txid} ellipsis href={txUrl(s.e.txid)} data-testid={`take-tx-${s.e.txid}`} />
          {takeNote(s.e)}
        </div>
      )}
    </DtGroup>
  );
}

/**
 * A filled take in Trade history: the columns of a fill (time, market, side, price, amount, KAS
 * value, transaction). One the indexer does not list yet reads "Pending".
 */
export function TakeFillRow(props: TakeLineProps & { fiat: boolean }) {
  const fiat = useFiat();
  const txUrl = useTxUrl();
  const s = shared(props);
  const pending = s.e.status === 'accepted';
  return (
    <DtGroup data-testid="wallet-fill-row" data-txid={s.e.txid} data-take="1" data-pending={pending ? '1' : '0'}>
      <DtRow>
        <TimeCell unix={s.unix} label={t('orders.fills.time')} />
        <MarketCell name={s.market} href={s.href} identity={s.identity} side={s.e.side} kind={t('orders.take.type')} />
        <DtCell k="side" label={t('orders.col.side')} card="hidden" data-testid="wallet-fill-side" class={s.e.side === 'buy' ? 'dt-side-buy' : 'dt-side-sell'}>
          {t(`common.side.${s.e.side}`)}
        </DtCell>
        <DtCell k="price" label={t(props.fiat ? 'orders.col.priceUsd' : 'orders.col.price')} num>
          {s.price !== null ? <Amount kind="price" value={s.price} decimals={s.decimals} scale={BigInt(s.e.scale)} unit={false} {...(props.priceDp !== undefined ? { fraction: props.priceDp } : {})} group fiat={fiat} class="dt-val" /> : <Num value="—" />}
        </DtCell>
        <DtCell k="amount" label={t('orders.col.amount')} num><Num value={s.amount.text} title={s.amount.title} unit={s.unit.text} unitTitle={s.unit.title} /></DtCell>
        <DtCell k="value" label={t(props.fiat ? 'orders.col.valueUsd' : 'orders.col.valueKas')} num><MoneyCell kas={s.kas} unit={false} {...(props.kasDp !== undefined ? { fraction: props.kasDp } : {})} /></DtCell>
        <DtCell k="tx" label={t('orders.fills.tx')} card="hidden">
          <CopyText value={s.e.txid} ellipsis href={txUrl(s.e.txid)} data-testid="wallet-fill-tx" />
          <div class="dt-sub" data-testid="wallet-fill-take">
            {t('orders.take.type')}
            {pending ? <> <Badge tone="info" data-testid="wallet-fill-pending">{t('orders.take.status.pending')}</Badge></> : null}
            {takeNote(s.e)}
          </div>
        </DtCell>
        <DtCell k="toggle" card="toggle" />
      </DtRow>
    </DtGroup>
  );
}

/** What is not proven about a take, as a few words after its transaction; null when nothing. */
function takeNote(e: TakeView): JSX.Element | null {
  const words = e.note === 'unconfirmed' ? t('orders.take.unconfirmed') : e.note === 'undecided' ? t('orders.take.undecided') : e.note === 'unverified' ? t('orders.take.unverified') : e.priceUnknown ? t('orders.take.priceUnknown') : null;
  return words ? <span class="dt-muted" data-testid={`take-note-${e.txid}`}> · {words}</span> : null;
}
