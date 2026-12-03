// Decoded-order vocabulary shared by the issuance screen, the silent pre-sign checks (send.ts) and
// the signer frame. It holds the rows and title of one decoded order (`orderRows`, `orderTitle`),
// token labels and amounts, the open-token identity check, and the row and finding shapes they
// produce. It is not the model of an order confirmation screen, because orders are not confirmed
// on a screen of their own.
//
// Pure and DOM-free. Text comes through an injected translator (`tr`, default the app's `t`), so it
// is unit-tested and the renderers stay thin. All amounts arrive as bigint and are formatted
// exactly (units.ts).
import type { SigningKind, SigningSummary, LockedKas, TokenRef } from '../../kob/decode';
import { curveNumbersOfState, curveRestKas, tablePreview } from '../../kob/curve';
import type { WalletNotice } from '../../kob/decode';
import { daaToUnix, formatLocal, formatUtc } from '../../kob/daa';
import { UNLIMITED_REPEAT_COUNT } from '../../kob/orders/cond-common';
import { stopWorstPrice } from '../../kob/orders/cond-legs';
import { baseKind, isMultiFillMarket, type OrderDescription } from '../../kob/order-facts';
import type { Clock } from '../../kob/plan-types';
import { tickerNeedsId, tickerUnit, type ExtensionReference, type TokenInfo, type TokenRegistry } from '../../kob/registry';
import type { Hex } from '../../kob/types';
import { decimalsOfScale, formatKas, formatPricePerToken, formatTokenAmount, quoteOf, statePriceToTokenPrice } from '../../kob/units';
import { t, type Params, RAW_TOKEN_DECIMALS } from '../../i18n';

export type Translate = (key: string, params?: Params) => string;
export type Tone = 'normal' | 'good' | 'warn' | 'bad' | 'muted';

export interface Row {
  id: string;
  label: string;
  value: string;
  detail?: string;
  tone: Tone;
}

/**
 * A row of the short summary at the top of a creation's confirmation. `help` is the explanation
 * behind its "?".
 */
export interface BriefRow extends Row {
  help?: string[];
}

export interface Section {
  id: 'issue' | 'curve' | 'declare' | 'spend' | 'locked' | 'back' | 'fee' | 'net';
  title: string;
  /** One explaining sentence under the title. */
  note?: string;
  rows: Row[];
  /**
   * The gross wallet flows (`spend`: the wallet's inputs, `back`: its change). The screen shows
   * them folded under "Wallet inputs and change", after the net effect and the orders.
   */
  fold?: boolean;
}

export interface AdvancedInput { index: number; text: string; willSign: boolean }
export interface AdvancedOutput { index: number; text: string; flagged: boolean }
export interface AdvancedModel {
  txid: string;
  /** A token creation: the id of its KCC-23 preparation (`txid` is the genesis). */
  prepTxid?: string;
  signatures: number;
  fee: { paid: string; declared: string; minimum: string; mode: 'relay' | 'priority'; feeMass: number; priorityMass: number; storageMass: number };
  inputs: AdvancedInput[];
  outputs: AdvancedOutput[];
  payload: string[];
}

/**
 * A finding of the decoder (`SigningIssue`) or of the issuance check. `text`, when set, is already
 * translated. Otherwise the UI translates by `code`.
 */
export interface Finding {
  code: string;
  severity: 'blocking' | 'warning' | 'info';
  message: string;
  params?: Params;
  input?: number;
  output?: number;
  text?: string;
}

export interface ConfirmModel {
  kind: SigningKind | 'issue';
  heading: string;
  intro: string;
  sections: Section[];
  blocking: Finding[];
  warnings: Finding[];
  info: Finding[];
  /**
   * The decoder found nothing that must stop the user. The UI still needs the explicit
   * acknowledgement.
   */
  canSign: boolean;
  notices: WalletNotice[];
  advanced: AdvancedModel;
  /**
   * A token creation: the short summary shown first. It says what is created, what the wallet
   * keeps, what goes on sale, the network fees and the KAS locked. Every figure comes from the
   * verified transaction, and the sections hold the full detail.
   */
  brief?: BriefRow[];
}

const GROUP = { group: ',' };
const kas = (v: bigint): string => `${formatKas(v, GROUP)} KAS`;
/** An id on the signing screens: whole, never shortened in the middle. */
const short = (h: string): string => h;
const DAA_PER_SECOND = 10;
/**
 * Exit orders committed inside an entry carry a "never" expiry (2^62). Anything past two years is
 * not a date.
 */
const FAR_FUTURE_DAA = 2n * 365n * 86_400n * BigInt(DAA_PER_SECOND);

// ------------------------------------------------------------------- open-list token identity

/**
 * Covenant ids of every token the transaction names: order tokens (a pair: both), spent orders and
 * token movements.
 */
export function tokensOf(summary: SigningSummary): Set<Hex> {
  const ids = new Set<Hex>();
  const add = (d: OrderDescription | null | undefined): void => {
    if (!d) return;
    if (d.tokenCovId) ids.add(d.tokenCovId);
    if (d.pair) {
      ids.add(d.pair.base.covId);
      ids.add(d.pair.quote.covId);
    }
    add(d.entry?.exit);
  };
  for (const o of summary.orders) add(o.description);
  for (const sp of summary.spends) add(sp.description);
  for (const n of summary.net.tokens) ids.add(n.ref.covenantId);
  return ids;
}

type CheckedOpenToken = TokenInfo & { extension: NonNullable<TokenInfo['extension']> };

/**
 * An open-list KCC-20 token's extension commitment is the indexer's pick, and the decoder only
 * checks the transaction against it. The screen shows the commitment and where it came from, so
 * the user can check it, because a token's identity is its covenant id and this commitment. A
 * commitment known without the indexer (the registry's genesis-verified entry, the wallet's
 * node-verified holdings) that differs is blocking.
 */
export function openTokenIdentity(summary: SigningSummary, registry: TokenRegistry | null, tr: Translate = t): { rows: Row[]; blocking: Finding[] } {
  const rows: Row[] = [];
  const blocking: Finding[] = [];
  const tokens = [...tokensOf(summary)].map((id) => registry?.byCovenantId.get(id));
  // A first order. The scale is the one the user entered, because no order of the token tells one
  // yet. It is shown with its decimals.
  for (const info of tokens) {
    if (info && info.openList === true && info.openScale === 'orders') {
      // the unit is the indexer's market scale: said next to the amounts
      rows.push(row('scale-' + info.covenantId, tr('confirm.openScale.label', { token: short(info.covenantId) }), tr('confirm.openScale.indexer', { decimals: info.decimals }), 'warn', tr('confirm.openScale.indexerDetail')));
      continue;
    }
    if (!info || info.openList !== true || info.openScale !== 'entered') continue;
    const token = short(info.covenantId);
    rows.push(row('scale-' + info.covenantId, tr('confirm.openScale.label', { token }), tr('confirm.openScale.value', { decimals: info.decimals }), 'warn', tr('confirm.openScale.detail')));
  }
  const open = tokens.filter((i): i is CheckedOpenToken => !!i && i.openList === true && i.family === 'kcc20' && !!i.extension);
  for (const info of open) {
    const x = info.extension;
    const token = short(info.covenantId);
    const refName = (src: ExtensionReference['source']): string => tr(src === 'holdings' ? 'confirm.ext.ref.holdings' : 'confirm.ext.ref.registryGenesis');
    const source = tr(x.source === 'indexer' ? 'confirm.ext.fromIndexer' : x.source === 'holdings' ? 'confirm.ext.fromHoldings' : x.source === 'chain' ? 'confirm.ext.fromChain' : 'confirm.ext.fromOrders');
    const check =
      x.mismatch.length > 0
        ? tr('confirm.ext.checkMismatch')
        : x.references.length > 0
          ? tr('confirm.ext.checkMatch', { sources: [...new Set(x.references.map((r) => refName(r.source)))].join(', ') })
          : x.source === 'chain'
            ? tr('confirm.ext.checkChain')
            : tr('confirm.ext.checkNone');
    const tone: Tone = x.mismatch.length ? 'bad' : x.references.length || x.source === 'chain' ? 'good' : 'warn';
    rows.push(row('ext-' + info.covenantId, tr('confirm.ext.label', { token }), x.commitment, tone, source + ' ' + check));
    for (const m of x.mismatch) {
      const params = { token, shown: x.commitment, known: m.commitment, source: refName(m.source) };
      blocking.push({
        code: 'open-token-extension-mismatch',
        severity: 'blocking',
        message: 'extension commitment ' + x.commitment + ' differs from ' + m.commitment + ' (' + m.source + ')',
        params,
        text: tr('confirm.ext.mismatch', params),
      });
    }
  }
  return { rows, blocking };
}

// ------------------------------------------------------------------------------- token labels

/**
 * The identity line of a token: `TICKER (abcd...1234)` where it has a ticker, else its covenant
 * id. Never the ticker alone, always the id.
 */
export function tokenLabel(ref: TokenRef, tr: Translate = t, registry?: TokenRegistry | null): string {
  const info = registry?.byCovenantId.get(ref.covenantId);
  // A token no pinned entry names shows 8 + 8 hex of its id, not the 4 + 4 fragment. A ticker that
  // is only its id is said once.
  if (info && !info.openList) return tr('confirm.token.label', { ticker: info.ticker, id: short(info.covenantId) });
  const id = short(ref.covenantId);
  const ticker = info?.ticker ?? ref.ticker;
  return ticker && ticker !== id ? tr('confirm.token.label', { ticker, id }) : id;
}

/**
 * The unit a token's amounts and prices are printed in: its ticker, with 8 + 8 hex of its id where
 * the ticker reads as KAS (`tickerUnit`), else its id.
 */
// a unit never carries an id: the token is named in full above its lines
const unitOf = (ref: TokenRef): string => (ref.ticker == null || tickerNeedsId(ref.ticker) ? t('signer.token.unit') : ref.ticker);

/**
 * A token amount in whole tokens, of its decimals when known (a hint, the scale of its order),
 * else its raw amount, said so.
 */
export function tokenAmountText(ref: TokenRef, amount: bigint, tr: Translate = t): string {
  if (ref.smallestUnits) return smallestText(ref, amount, tr);
  return ref.decimals === null
    ? tr('token.amount.assumed', { amount: formatTokenAmount(amount, RAW_TOKEN_DECIMALS, GROUP), token: unitOf(ref) })
    : `${formatTokenAmount(amount, ref.decimals, GROUP)} ${unitOf(ref)}`;
}

/** The name of a token whose amounts are in smallest units: "token A" on a pair order, else none. */
const roleOf = (ref: TokenRef): string | null => (ref.ticker && ref.ticker !== t('signer.token.unit') ? ref.ticker : null);

/**
 * `amount` smallest units of `ref`, a token the signer frame did not verify, as in "2000 smallest
 * units" or "1 smallest unit of token A". The amount is never scaled or grouped.
 */
export function smallestText(ref: TokenRef, amount: bigint, tr: Translate = t): string {
  const role = roleOf(ref);
  const key = amount === 1n ? (role ? 'signer.token.smallestOneOf' : 'signer.token.smallestOne') : role ? 'signer.token.smallestOf' : 'signer.token.smallest';
  return tr(key, { amount: amount.toString(), role: role ?? '' });
}

/** The unit of `ref`'s amounts: its ticker, or "smallest units (of token A)" where it has none. */
const amountUnitOf = (ref: TokenRef, tr: Translate): string => {
  if (!ref.smallestUnits) return unitOf(ref);
  const role = roleOf(ref);
  return role ? tr('signer.token.smallestUnitsOf', { role }) : tr('signer.token.smallestUnits');
};

/**
 * What a price of `ref` is per: a whole token, or for a token in smallest units the `scale` of them
 * its order names, as in "per 100000000 smallest units".
 */
const perOf = (ref: TokenRef, scale: bigint, tr: Translate): string => (ref.smallestUnits && scale > 0n ? smallestText(ref, scale, tr) : unitOf(ref));

/**
 * The decimals a price or an amount of `ref` is shown with: its own, else none (i18n
 * RAW_TOKEN_DECIMALS).
 */
const decimalsOf = (ref: TokenRef): number => ref.decimals ?? RAW_TOKEN_DECIMALS;
/**
 * `ref` read on the scale its order names, where nothing else states its decimals: what the order
 * quotes per. A token in smallest units keeps them.
 */
const onScale = (ref: TokenRef, scale: bigint): TokenRef => (ref.decimals === null && !ref.smallestUnits ? { ...ref, decimals: decimalsOfScale(scale) } : ref);

function refOf(registry: TokenRegistry | null | undefined, covenantId: Hex): TokenRef {
  const t0 = registry?.byCovenantId.get(covenantId);
  return t0
    ? { covenantId, ticker: t0.ticker, decimals: t0.decimals, display: '', inRegistry: true, tradable: t0.tradable, ...(t0.smallestUnits ? { smallestUnits: true } : {}) }
    : { covenantId, ticker: null, decimals: null, display: '', inRegistry: false, tradable: false };
}

// ----------------------------------------------------------------------------- order descriptions

/**
 * The order type as the user knows it, re-derived from the state fields. A tx cannot claim one type
 * and carry another.
 */
export function orderTypeCode(d: OrderDescription, dayDeadline: bigint | null = null): string {
  const a = d.auction;
  // A pair order has the type of the KAS kind it mirrors. Its card names the pair.
  switch (baseKind(d.kind)) {
    case 'KobAsk':
    case 'KobBid':
    case 'KobPair': {
      if (d.tif === 'fok') return a ? 'marketFok' : 'fok';
      if (d.tif === 'ioc') return a ? 'market' : 'ioc';
      // A market order of several fills: the market auction resting for its short life
      // (orders/simple.ts planAuction).
      if (isMultiFillMarket(d)) return 'marketFills';
      if (a && a.interval > 0n) return d.side === 'sell' ? 'twap' : 'dca';
      if (a && a.slope > 0n) return d.side === 'sell' ? 'dutch' : 'rising';
      return dayDeadline !== null ? 'limitDay' : 'limit';
    }
    case 'KobCondAsk':
    case 'KobCondBid':
    case 'KobCondPair': {
      const tr0 = d.trigger;
      if (!tr0) return 'limit';
      const stop = tr0.stopPrice > 0n;
      const tp = d.price > 0n;
      if (stop && tp) return tr0.trailStep > 0n ? 'trailingOco' : 'oco';
      if (stop) return tr0.trailStep > 0n ? 'trailingStop' : 'stop';
      return 'takeProfit';
    }
    case 'KobIfdBid':
    case 'KobIfdAsk':
    case 'KobIfdPair': {
      const e = d.entry;
      const both = !!e?.exit && e.exit.trigger !== null && e.exit.trigger.stopPrice > 0n && e.exit.price > 0n;
      const repeat = !!e && e.rptAmount > 0n;
      const stopEntry = !!e && e.entryStop > 0n;
      return `${repeat ? 'repeat' : ''}${repeat ? (both ? 'Ifo' : 'Ifd') : both ? 'ifo' : 'ifd'}${stopEntry ? 'Stop' : ''}`;
    }
    case 'KobCurveAsk':
      return 'curve';
    default:
      return 'limit';
  }
}

export interface Fmt {
  tr: Translate;
  ref: TokenRef;
  clock: Clock | null;
  time: (unix: bigint) => string;
  /** Resolves other tokens (a pair order's quote token B). */
  registry?: TokenRegistry | null;
}

const secondsOf = (daa: bigint): string => (Number(daa) / DAA_PER_SECOND).toString();

const row = (id: string, label: string, value: string, tone: Tone = 'normal', detail?: string): Row => ({ id, label, value, tone, ...(detail ? { detail } : {}) });

/**
 * A state price (sompi per whole token of `d.scale` base units) as KAS per whole token when the
 * token's decimals are known, else as sompi per `scale` base units. The detail names the scale
 * when it is not the token's own `10^decimals` (a token of more than 9 decimals).
 */
/**
 * A price delta (sompi per `scale` base units) as the bare KAS amount per whole token, for example
 * a trailing step. The template prints the unit.
 */
function kasPerToken(price: bigint, d: OrderDescription, f: Fmt): string {
  return d.scale <= 0n ? formatKas(price, GROUP) : formatPricePerToken(price, decimalsOf(f.ref), d.scale, GROUP);
}

function priceText(price: bigint, d: OrderDescription, f: Fmt): { value: string; detail?: string } {
  if (d.scale <= 0n) return { value: `${formatKas(price, GROUP)} KAS` };
  // a token in smallest units: the state price as it is, KAS per the scale of smallest units
  if (f.ref.smallestUnits) return { value: f.tr('confirm.f.perUnit', { price: formatKas(price, GROUP), unit: 'KAS', per: perOf(f.ref, d.scale, f.tr) }) };
  return {
    // "X KAS per TOKEN" (whole tokens), never the pair notation "X TOKEN / KAS".
    value: f.tr('confirm.f.perUnit', { price: formatPricePerToken(price, decimalsOf(f.ref), d.scale, GROUP), unit: 'KAS', per: unitOf(f.ref) }),
  };
}

/**
 * A signed DAA as a date, with the DAA the chain sees next to it (finding R9FB3-1). The date is from the
 * agreed present; without a second witness it is marked "chain time unverified".
 */
const approxTime = (daa: bigint, f: Fmt): string | null => {
  if (!f.clock) return null;
  const at = f.tr('confirm.f.timeAtDaa', { time: f.time(daaToUnix(f.clock, daa)), daa: daa.toString() });
  const w = f.clock.witness;
  if (!w || w === 'agreed') return at;
  if (w === 'own-node') return f.tr('confirm.f.timeOwnNode', { time: at });
  if (w === 'anchored') return f.tr('confirm.f.timeAnchored', { time: at, tolerance: String((f.clock.toleranceDaa ?? 0n) / 10n) });
  return f.tr('confirm.f.timeUnverified', { time: at });
};

/**
 * A price of a pair order. The state price is B base units per `d.scale` base units of A, where
 * scale = 10^min(decimals(A), 9). With A's decimals known it is shown per whole A (`price x
 * 10^decimals(A) / scale`, the ticket's own conversion), in B when B's decimals are known, else in
 * raw base units of B. Without A's decimals it stays per `scale` base units of A and the detail
 * says so.
 */
/** The bare amount of a pair price, whole B. The unit follows as "B per A". */
const pairNumber = (ref: TokenRef, amount: bigint): string => formatTokenAmount(amount, decimalsOf(ref), GROUP);
const bUnit = (ref: TokenRef): string => unitOf(ref);

function pairPriceText(price: bigint, d: OrderDescription, f: Fmt): { value: string; detail?: string } {
  const bRef = onScale(refOf(f.registry, d.pair!.quote.covId), d.pair!.quote.scale);
  const aName = unitOf(f.ref);
  // A token in smallest units on either side: B said in its own units (smallest ones where B is
  // unverified), per whole A, or per the scale of A's smallest units where A is unverified.
  if (f.ref.smallestUnits || bRef.smallestUnits) {
    const amount = f.ref.smallestUnits || d.scale <= 0n ? price : statePriceToTokenPrice(price, decimalsOf(f.ref), d.scale, 'nearest');
    return { value: f.tr('confirm.f.per', { price: tokenAmountText(bRef, amount, f.tr), per: perOf(f.ref, d.scale, f.tr) }) };
  }
  if (d.scale <= 0n) return { value: f.tr('confirm.f.perUnit', { price: pairNumber(bRef, price), unit: bUnit(bRef), per: aName }) };
  const perWholeA = statePriceToTokenPrice(price, decimalsOf(f.ref), d.scale, 'nearest');
  return { value: f.tr('confirm.f.perUnit', { price: pairNumber(bRef, perWholeA), unit: bUnit(bRef), per: aName }) };
}

/**
 * The pair rows of a pair order (KobPair, KobCondPair, KobIfdPair), from the state alone. They say:
 * - which token it sells for which;
 * - what it holds of each token (an ask's A, a bid's B escrow, a sell-first entry's A and B
 *   prefund);
 * - what the whole amount guarantees at the order's own price (a sell receives at least
 *   `ceil(n x price / scale(A))` of B, a buy pays at most `floor(...)`);
 * - the KAS tip and carriers;
 * - the trigger rule of a pair stop.
 * A pair stop arms when the two KAS books imply a rate beyond the stop (a resting order of each
 * token on the costly side, each rested and filled together), or when a resting pair order at or
 * beyond the stop is filled. A pair order never routes by itself. A matcher may net it, route it
 * or fill it from inventory.
 */
function pairRows(d: OrderDescription, f: Fmt): Row[] {
  const { tr } = f;
  const x = d.pair!;
  const bRef = onScale(refOf(f.registry, x.quote.covId), x.quote.scale);
  const aName = unitOf(f.ref);
  const bName = unitOf(bRef);
  const rows: Row[] = [];
  // a token in smallest units says what its prices are in: its smallest units, per the order's scale
  const inSmallest = f.ref.smallestUnits || bRef.smallestUnits;
  const pairText = inSmallest
    ? tr(d.side === 'sell' ? 'confirm.f.pairSellsIn' : 'confirm.f.pairBuysIn', { base: aName, quote: bName, quoteUnit: amountUnitOf(bRef, tr), basePer: perOf(f.ref, d.scale, tr) })
    : tr(d.side === 'sell' ? 'confirm.f.pairSells' : 'confirm.f.pairBuys', { base: aName, quote: bName });
  rows.push(row('pairPair', tr('confirm.f.pairPair'), pairText));
  if (x.escrowA > 0n) rows.push(row('pairEscrowA', tr('confirm.f.pairEscrowA'), tokenAmountText(f.ref, x.escrowA, tr)));
  if (x.escrowB > 0n) rows.push(row('pairEscrowB', tr(x.kind === 'KobIfdPair' && d.side === 'sell' ? 'confirm.f.pairPrefundB' : 'confirm.f.pairEscrowB'), tokenAmountText(bRef, x.escrowB, tr)));
  // The whole amount at the order's own bound: a resting or auction pair order (KobPair). A
  // conditional order or an entry is described by its legs.
  if (x.kind === 'KobPair' && d.amountLeft !== null && d.scale > 0n) {
    const bound = x.priceEnd ?? x.price;
    if (bound > 0n) {
      const sell = d.side === 'sell';
      const total = quoteOf(d.amountLeft, bound, d.scale, sell ? 'up' : 'down');
      rows.push(row('pairTotal', tr(sell ? 'confirm.f.pairReceiveMin' : 'confirm.f.pairPayMax'), tokenAmountText(bRef, total, tr), 'good', tr(sell ? 'confirm.f.pairReceiveHint' : 'confirm.f.pairPayHint')));
    }
  }
  const r = x.triggerRule;
  if (r) {
    const stop = pairPriceText(BigInt(r.stop), d, f).value;
    rows.push(
      row('pairTrigger', tr('confirm.f.pairTrigger'), tr(r.direction === 'fallsTo' ? 'ticket.val.pairTriggerSell' : 'ticket.val.pairTriggerBuy', { stop, base: aName, quote: bName, seconds: secondsOf(BigInt(r.minRestDaa)) }), 'warn',
        tr('ticket.val.pairTriggerMin', { a: tokenAmountText(f.ref, BigInt(r.minTouch), tr), b: r.minTouchB !== null ? tokenAmountText(bRef, BigInt(r.minTouchB), tr) : '-' })),
    );
  }
  if (x.deliveryCarrier > 0n) rows.push(row('deliveryCarrier', tr('confirm.f.deliveryCarrier'), kas(x.deliveryCarrier), 'muted', tr('confirm.f.pairCarrierHint', { quote: bName, base: aName })));
  return rows;
}

/**
 * What the caller knows of an order beyond its state: its value, the KAS it locks, a day order's
 * deadline, and for a multi-fill market buy the fills its escrow budgets (signer/summary.ts
 * `bidAmountOf`) with the delivery carrier each one pays.
 */
export interface OrderExtra { value: bigint | null; locked: LockedKas | null; deadline: bigint | null; fills?: MarketFillsFacts | null }

/**
 * A multi-fill market buy as its escrow reads (signer/summary.ts `marketFillsOf`).
 * - `count` and `carrier`: the fills the escrow budgets and the delivery carrier each pays.
 * - `amount`: the quantity the escrow was sized for.
 * - `maxReceive`: the most the escrow lets the fills deliver (kob-wasm `bidBuyingPower`). A bid's
 *   quantity is its KAS, so the carrier of a fill that does not happen buys tokens too.
 * - `minFillLimit`: the count is the most the minimum fill allows for that amount
 *   (`ceil(amount / minFill)`), so a larger Fills value the user typed was cut to it.
 */
export interface MarketFillsFacts { count: bigint; carrier: bigint; amount?: bigint; maxReceive?: bigint; minFillLimit?: boolean }

/**
 * Seconds a decaying auction takes to fall from its start price to its bound. Null when it does not
 * decay to a positive bound.
 */
export function auctionSeconds(d: OrderDescription): string | null {
  const a = d.auction;
  if (!a || a.slope <= 0n || a.priceEnd <= 0n) return null;
  const steps = (Number(d.price > a.priceEnd ? d.price - a.priceEnd : a.priceEnd - d.price) / Number(a.slope)) * Number(a.decayStep || 1n);
  return (Math.ceil(steps) / DAA_PER_SECOND).toString();
}

/**
 * Rows that describe one order state: quantity, prices (all-in), timing, auction, trigger, entry,
 * repeat.
 */
/**
 * A curve's rows: its amount, levels and level size, first, last and average price, what the rest
 * pays if it sells, tip, minimum fill, and the table.
 */
function curveRows(d: OrderDescription, c: NonNullable<OrderDescription['curve']>, f: Fmt): Row[] {
  const { tr } = f;
  const p = (x: bigint) => priceText(x, d, f).value;
  const left = d.amountLeft ?? c.total;
  const n = curveNumbersOfState({ levelSize: c.levelSize.toString(), table: c.table.map(String), total: c.total.toString(), scale: d.scale.toString() });
  const rest = curveRestKas(c.levelSize, c.table.map((x) => (x > d.tip ? x - d.tip : 0n)), c.total, left, d.scale);
  const rows: Row[] = [
    row('amount', tr('confirm.f.amount'), tokenAmountText(f.ref, left, tr)),
    row('curveLevels', tr('confirm.f.curveLevels'), tr('confirm.f.curveLevelsValue', { left: Math.max(0, c.levels - c.level), levels: c.levels, size: tokenAmountText(f.ref, c.levelSize, tr) })),
    row('curveFirst', tr('confirm.f.curveFirst'), p(c.table[0] ?? 0n)),
    row('curveLast', tr('confirm.f.curveLast'), p(c.table[c.table.length - 1] ?? 0n)),
    row('curveAverage', tr('confirm.f.curveAverage'), p(n.average)),
    row('curveRest', tr('confirm.f.curveRest'), kas(rest), 'normal', tr('confirm.f.curveRestHint')),
  ];
  if (d.tip > 0n) rows.push(row('tip', tr('confirm.f.tip'), p(d.tip), 'warn', tr('confirm.f.curveTipHint')));
  rows.push(row('minFill', tr('confirm.f.minFill'), tokenAmountText(f.ref, d.minFill, tr), 'muted', tr('confirm.f.minFillHint')));
  const table = f.ref.smallestUnits
    ? tr('confirm.f.curveTableIn', { table: tablePreview(c.table, (x) => formatKas(x, GROUP)), per: perOf(f.ref, d.scale, tr) })
    : tablePreview(c.table, (x) => formatPricePerToken(x, decimalsOf(f.ref), d.scale, GROUP));
  rows.push(row('curveTable', tr('confirm.f.curveTable'), table, 'muted', tr('confirm.f.curveTableHint')));
  return rows;
}

export function orderRows(d: OrderDescription, extra: OrderExtra, f0: Fmt): Row[] {
  const f: Fmt = { ...f0, ref: onScale(f0.ref, d.scale) };
  const { tr } = f;
  if (d.curve) return curveRows(d, d.curve, f);
  // A pair order: its prices are B per whole A. Its tip is KAS per whole A and never part of its B
  // price.
  const pair = !!d.pair;
  const rows: Row[] = pair ? pairRows(d, f) : [];
  const sell = d.side === 'sell';
  const p = (price: bigint) => (pair ? pairPriceText(price, d, f) : priceText(price, d, f));
  const tip = pair ? 0n : d.tip;

  // Quantity.
  if (d.amountLeft !== null) {
    rows.push(row('amount', tr('confirm.f.amount'), tokenAmountText(f.ref, d.tokenAmount ?? d.amountLeft, tr)));
  } else if (extra.locked) {
    // A plain bid is a KAS budget, so how much that buys depends on the price.
    const budget = extra.locked.escrow;
    rows.push(row('budget', tr('confirm.f.budget'), kas(budget), 'normal', tr('confirm.f.budgetAmount')));
    // What the budget buys, from the signed state alone, so the user can connect it with the amount
    // typed: at the worst price (an auction's end, else the limit) and, for an auction, at its start.
    if (!pair && d.scale > 0n) {
      const units = (price: bigint): bigint => (price + d.tip > 0n ? (budget * d.scale) / (price + d.tip) : 0n);
      const worst = d.auction && d.auction.slope > 0n && d.auction.priceEnd > 0n ? d.auction.priceEnd : d.price;
      const atWorst = tokenAmountText(f.ref, units(worst), tr);
      const value = worst !== d.price && d.price > 0n ? tr('confirm.f.buysRange', { least: atWorst, most: tokenAmountText(f.ref, units(d.price), tr) }) : tr('confirm.f.buysAtLimit', { amount: atWorst });
      rows.push(row('buys', tr('confirm.f.buys'), value, 'normal', tr('confirm.f.buysHint')));
    }
  }
  // The smallest fill, unless a fill takes everything left (the order's anti-dust rule).
  rows.push(row('minFill', tr('confirm.f.minFill'), tokenAmountText(f.ref, d.minFill, tr), 'muted', tr('confirm.f.minFillHint')));

  // Prices.
  const isCond = d.trigger !== null;
  if (d.price > 0n) {
    const x = p(d.price);
    const label = d.entry ? tr('confirm.f.entryLimit') : isCond ? tr('confirm.f.takeProfit') : d.auction && d.auction.slope > 0n ? tr('confirm.f.startPrice') : tr('confirm.f.limit');
    rows.push(row('price', label, x.value, 'normal', x.detail));
    // An auction (market, marketable limit, Dutch) only guarantees its END price. The covenant
    // fills at max(priceEnd, price - slope * t) for a sell and min(...) for a buy. So the all-in
    // guarantee is derived from `priceEnd` and labelled the worst price (matcher.md 10.2). The
    // start is only what the order is expected to get at the touch.
    const decays = !!d.auction && d.auction.slope > 0n; // priceEnd 0 decays to 0: the worst price IS 0
    // An order with a take-profit AND a stop (OCO, trailing with a take-profit) may end by its stop,
    // so what it receives at least (pays at most) is at the worse of the take-profit and the stop's
    // worst fill, never at the take-profit alone (finding R8F4-3).
    const stopWorst = isCond && d.trigger!.stopPrice > 0n ? stopWorstPrice(sell ? 'sell' : 'buy', d.trigger!.stopPrice, d.trigger!.slipBps) : null;
    const bound = decays ? d.auction!.priceEnd : stopWorst === null ? d.price : sell ? (stopWorst < d.price ? stopWorst : d.price) : stopWorst > d.price ? stopWorst : d.price;
    const allIn = sell ? (bound > tip ? bound - tip : 0n) : bound + tip;
    if (tip > 0n || d.entry || isCond || d.tif !== null || decays) {
      const a = p(allIn);
      // a price in smallest units is not per token: the label leaves the unit to the price
      const inSmallest = f.ref.smallestUnits || (pair && refOf(f.registry, d.pair!.quote.covId).smallestUnits) ? 'In' : '';
      const label = tr(`confirm.f.${decays ? (sell ? 'worstAllInReceive' : 'worstAllInPay') : sell ? 'allInReceive' : 'allInPay'}${inSmallest}`);
      rows.push(row('allIn', label, a.value, decays ? 'warn' : 'normal', a.detail));
    }
  }
  if (tip > 0n) {
    const x = p(tip);
    rows.push(row('tip', tr('confirm.f.tip'), x.value, 'muted', x.detail));
  }
  if (pair && d.tip > 0n) {
    // KAS per whole A, prefunded on the order UTXO and released to the filler per fill (rounded
    // down). It is never taken from the B.
    const x = priceText(d.tip, d, f);
    rows.push(row('tip', tr('confirm.f.tip'), x.value, 'muted', tr('confirm.f.pairTipHint')));
  }

  // Auctions and schedules.
  const a = d.auction;
  if (a) {
    if (a.interval > 0n) {
      rows.push(row('schedule', tr('confirm.f.schedule'), tr('confirm.f.scheduleValue', { amount: tokenAmountText(f.ref, a.maxFill, tr), seconds: secondsOf(a.interval) })));
    }
    if (a.slope > 0n && a.priceEnd > 0n) {
      const to = p(a.priceEnd);
      rows.push(row('auction', tr('confirm.f.auction'), to.value, 'warn', tr('confirm.f.auctionValue', { seconds: auctionSeconds(d) ?? '0' })));
    }
  }
  if (d.tif === 'ioc') rows.push(row('tif', tr('confirm.f.tif'), tr('confirm.f.tifIoc')));
  if (d.tif === 'fok') rows.push(row('tif', tr('confirm.f.tif'), tr('confirm.f.tifFok')));
  if (isMultiFillMarket(d)) rows.push(...marketFillsRows(d, extra, f));

  // Trigger legs.
  const trg = d.trigger;
  if (trg && trg.stopPrice > 0n) {
    const s = p(trg.stopPrice);
    rows.push(row('stop', tr('confirm.f.stop'), s.value, 'warn', s.detail));
    // The worst fill after the trigger is the band's end (sell: stop - band, buy: stop + band,
    // multiplied first as the covenant does). A stop is not a guaranteed price. It fills inside the
    // band or not at all (matcher.md 10.6), as the ticket's stopWorst row says.
    const worst = p(stopWorstPrice(sell ? 'sell' : 'buy', trg.stopPrice, trg.slipBps));
    rows.push(row('stopWorst', tr('confirm.f.stopWorst'), worst.value, 'warn', tr(sell ? 'confirm.f.stopWorstSell' : 'confirm.f.stopWorstBuy')));
    rows.push(row('band', tr('confirm.f.band'), tr('confirm.f.bandValue', { percent: (Number(trg.slipBps) / 100).toString(), seconds: secondsOf(trg.bandDaa) })));
    // The direction of the trigger. A sell stop arms on a resting SELL quoting at or below it, and
    // a buy stop on a resting BUY at or above it. For a pair stop see the pair trigger rule row
    // above.
    if (!pair) rows.push(row('exposure', tr('confirm.f.exposure'), tr(sell ? 'confirm.f.exposureValueSell' : 'confirm.f.exposureValueBuy', { amount: tokenAmountText(f.ref, trg.minTouch, tr), seconds: secondsOf(trg.minRestDaa) })));
    if (trg.keeperTip > 0n) rows.push(row('keeperTip', tr('confirm.f.keeperTip'), kas(trg.keeperTip), 'muted'));
    if (trg.trailStep > 0n) {
      // a token in smallest units: each step and gap as a whole price, per the scale of them
      const full = pair || !!f.ref.smallestUnits;
      const step = full ? p(trg.trailStep).value : kasPerToken(trg.trailStep, d, f);
      const gap = full ? p(trg.trailGap).value : kasPerToken(trg.trailGap, d, f);
      rows.push(row('trail', tr(pair ? 'confirm.f.pairTrail' : 'confirm.f.trail'), tr(full ? 'confirm.f.pairTrailValue' : 'confirm.f.trailValue', { step, gap, minutes: (Number(trg.trailWait) / DAA_PER_SECOND / 60).toString() })));
    }
    rows.push(row('armed', tr('confirm.f.armed'), trg.armed > 0n ? tr('confirm.f.armedYes') : tr('confirm.f.armedNo'), 'muted'));
  }

  // If-done entry.
  const e = d.entry;
  if (e) {
    if (e.entryStop > 0n) {
      const s = p(e.entryStop);
      rows.push(row('entryStop', tr('confirm.f.entryStop'), s.value, 'warn', tr('confirm.f.entryStopDetail', { seconds: secondsOf(e.bandDaa) })));
      if (!pair) rows.push(row('entryExposure', tr('confirm.f.exposure'), tr(sell ? 'confirm.f.exposureValueSell' : 'confirm.f.exposureValueBuy', { amount: tokenAmountText(f.ref, e.minTouch, tr), seconds: secondsOf(e.minRestDaa) })));
    }
    // What whoever arms the stop entry may take from the order's KAS. The covenant lets it take up
    // to this much.
    if (e.entryStop > 0n && e.keeperTip > 0n) rows.push(row('keeperTip', tr('confirm.f.keeperTip'), kas(e.keeperTip), 'muted'));
    if (e.exitCarrier > 0n) rows.push(row('exitCarrier', tr('confirm.f.exitCarrier'), kas(e.exitCarrier), 'muted'));
    if (e.deliveryCarrier > 0n && !pair) rows.push(row('deliveryCarrier', tr('confirm.f.deliveryCarrier'), kas(e.deliveryCarrier), 'muted'));
    if (e.prefund > 0n) rows.push(row('prefund', tr('confirm.f.prefund'), p(e.prefund).value, 'muted'));
    if (e.rptAmount > 0n) {
      const cycle = d.amountLeft ?? 0n;
      const repeats = cycle > 0n ? (e.rptAmount - 1n) / cycle : 0n;
      const cycleText = tokenAmountText(f.ref, cycle, tr);
      // The wallet's "unlimited" is a count so large that only the 90-day bound ends it. Say so
      // instead of printing the sentinel.
      const shown = repeats >= UNLIMITED_REPEAT_COUNT ? `${tr('ticket.val.repeatUnlimited')} (${tr('ticket.val.repeatCycle', { amount: cycleText })})` : tr('confirm.f.repeatValue', { count: repeats.toString(), amount: cycleText });
      rows.push(row('repeat', tr('confirm.f.repeat'), repeats > 0n ? shown : tr('confirm.f.repeatNone'), 'warn'));
    }
  }
  if (d.booked) {
    rows.push(row('booked', tr('confirm.f.booked'), tr('confirm.f.bookedValue', { parent: short(d.booked.parent), price: p(d.booked.rptPrice).value }), 'muted'));
  }
  rows.push(...timingRows(d, extra, f));
  return rows;
}

/**
 * A multi-fill market order keeps trading within its worst price across several transactions (a
 * buy: up to the fills its escrow budgets). What is not filled returns after its expiry, refunded
 * by anyone for the refund tip or cancelled by the maker. A buy deposits one delivery carrier per
 * budgeted fill. An unused one returns with the refund or a cancel, and a used one rides on the
 * tokens it delivered (freed by a merge or a sale). A sell budgets no carrier per fill.
 */
function marketFillsRows(d: OrderDescription, extra: OrderExtra, f: Fmt): Row[] {
  const { tr } = f;
  const at = approxTime(d.expiryDaa, f) ?? tr('confirm.f.daa', { daa: d.expiryDaa.toString() });
  const n = extra.fills?.count ?? null;
  if (d.side === 'sell') return [row('tifFills', tr('confirm.f.tif'), tr('confirm.f.tifFillsSell', { time: at }), 'warn', tr('confirm.f.tifFillsSellHint'))];
  const rows = [row('tifFills', tr('confirm.f.tif'), n !== null ? tr('confirm.f.tifFillsBuy', { fills: n.toString(), time: at }) : tr('confirm.f.tifFillsBuyAny', { time: at }), 'warn', tr('confirm.f.tifFillsRefund'))];
  if (n !== null && extra.fills && extra.fills.carrier > 0n) {
    rows.push(row('fillCarriers', tr('confirm.f.fillCarriers'), kas(n * extra.fills.carrier), 'muted', tr('confirm.f.fillCarriersHint', { fills: n.toString(), each: kas(extra.fills.carrier) })));
  }
  const x = extra.fills;
  if (x && x.minFillLimit && n !== null && n > 0n && d.minFill > 0n) {
    // The Fills value is cut to what the minimum fill allows. That is said, so it does not look
    // like a smaller request.
    rows.push(row('fillsLimit', tr('confirm.f.fillsLimit'), tr('confirm.f.fillsLimitValue', { fills: n.toString(), minFill: tokenAmountText(f.ref, d.minFill, tr) }), 'muted', tr('confirm.f.fillsLimitHint')));
  }
  if (x && x.maxReceive !== undefined && x.amount !== undefined && x.maxReceive > x.amount) {
    rows.push(row('maxReceive', tr('confirm.f.maxReceive'), tokenAmountText(f.ref, x.maxReceive, tr), 'warn', tr('confirm.f.maxReceiveHint', { amount: tokenAmountText(f.ref, x.amount, tr) })));
  }
  return rows;
}

/** Activation, expiry or day deadline, refund tip and the order value. */
function timingRows(d: OrderDescription, extra: { value: bigint | null; deadline: bigint | null }, f: Fmt): Row[] {
  const { tr } = f;
  const rows: Row[] = [];
  if (d.activeFrom > 0n) {
    const at = approxTime(d.activeFrom, f);
    rows.push(row('activeFrom', tr('confirm.f.activeFrom'), at ?? tr('confirm.f.daa', { daa: d.activeFrom.toString() })));
  }
  if (extra.deadline !== null) {
    const at = extra.deadline;
    rows.push(row('deadline', tr('confirm.f.dayDeadline'), `${formatUtc(at)} / ${formatLocal(at)}`, 'warn'));
  } else if (d.expiryDaa > 0n) {
    // An if-done exit's GTC expiry (`GTC_EXIT_EXPIRY_DAA`, 2^62: 90 days idle from the exit's
    // creation) or an expiry two years or more ahead of the clock. Without a clock (the signer
    // frame, the app before its clock loads) only the sentinel range is told apart. Today's DAA
    // scores are above FAR_FUTURE_DAA as numbers, so comparing with it would read every plain GTC
    // order as an exit's expiry. The DAA score is shown then.
    if (d.expiryDaa >= 1n << 60n || (f.clock !== null && d.expiryDaa >= f.clock.daa + FAR_FUTURE_DAA)) {
      rows.push(row('expiry', tr('confirm.f.expiry'), tr('confirm.f.expiryExit'), 'muted'));
    } else {
      const at = approxTime(d.expiryDaa, f);
      rows.push(row('expiry', tr('confirm.f.expiry'), at ? tr('confirm.f.expiryAround', { time: at }) : tr('confirm.f.daa', { daa: d.expiryDaa.toString() }), 'muted', tr('confirm.f.expiryHint')));
    }
  } else if (!d.curve) {
    // An expiry of 0 has passed at once: the refund is due as soon as the order is on chain. A
    // curve ask has no expiry.
    rows.push(row('expiry', tr('confirm.f.expiry'), tr('confirm.f.expiryNow', { tip: kas(d.refundTip) }), 'warn'));
  }
  // The refund tip is paid only to whoever refunds the order after its expiry. A cancel or the last
  // fill returns it to the maker.
  // a buy's refund tip comes out of what is left at a refund, not out of its budget
  if (d.refundTip > 0n) rows.push(row('refundTip', tr(d.side === 'buy' && !d.pair && /^Kob(Cond|Ifd)?Bid(Kron)?$/.test(d.kind) ? 'confirm.f.refundTipBuy' : 'confirm.f.refundTip'), kas(d.refundTip), 'muted', tr('confirm.f.refundTipHint')));
  if (extra.value !== null) rows.push(row('value', tr('confirm.f.orderValue'), kas(extra.value), 'muted'));
  return rows;
}

export function orderTitle(d: OrderDescription, deadline: bigint | null, f: Fmt): string {
  const type = orderTypeCode(d, deadline);
  const kind = f.tr(`confirm.order.${type}`);
  return f.tr('confirm.order.title', { side: f.tr(d.side === 'sell' ? 'common.side.sell' : 'common.side.buy'), type: kind });
}
