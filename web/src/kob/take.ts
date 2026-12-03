// A crossing order filled directly from the wallet. The user is the taker of a kob-wasm `batch`,
// as with the CLI's `kob take` (crates/kob-cli trade/actions.rs).
//
// No executor is involved. Each resting order is filled at its own price. An ask is paid its price
// less its tip, and the tip is the taker's to keep. A bid pays its price plus its tip. The user
// pays only the network fee.
//
// `planTake` picks the crossing orders of the node-confirmed book (`PlanEnv.bookOrders`), best
// price first and never beyond the user's limit. It takes as many as one transaction's token slots
// allow, and builds that transaction. Later transactions take more orders, each planned at its
// turn (ui/ticket/OrderTicket.tsx). What no transaction can take rests as a plain limit.
import type { BookOrder, BookOrderUtxo, BookView, OrderPlan, PlanEnv, PlanIssue, TakeFacts, TakeFill, TakeStep } from './plan-types';
import type { BuiltTx, KeyUtxo, TokenUtxo } from './types';
import { baseKind, describeOrder } from './order-facts';
import { boughtOf, deliveryModeOf } from './bought';
import { atFloor, buildWithCap, recordFee } from './fee-policy';
import { guardRequest } from './request-guard';
import { KobError } from './wasm';
import { DEFAULT_FEE_RESERVE, InsufficientFunds, selectFunding, selectTokens } from './funding';
import { MAX_TOKEN_INPUTS } from './guards';
import { KRON_MAX_OUTPUT_AMOUNT } from './token-state';
import { carrierOf, issue, str, usableTokenUtxos } from './orders/common';
import { ceilDiv } from './units';

/**
 * The margin of a taker's lock time, which is the node's DAA less this. It is the matchers'
 * margin, CLI `LOCK_MARGIN_DAA`.
 */
export const TAKE_LOCK_MARGIN_DAA = 10n;
/** The most take transactions planned for one order. What is left rests. */
export const MAX_TAKE_STEPS = 6;

/** One crossing order and what this order can take of it. */
interface Taken {
  fill: TakeFill;
  utxo: BookOrderUtxo;
  /** Less than the order holds, so its continuation must be a minable output. */
  partial: boolean;
}

/** The lock time a take is built with. */
export const takeLockTime = (env: Pick<PlanEnv, 'clock'>): bigint => (env.clock.daa > TAKE_LOCK_MARGIN_DAA ? env.clock.daa - TAKE_LOCK_MARGIN_DAA : 0n);

/**
 * How many resting orders one take transaction fills. A buy's asks are token inputs. A sell's bids
 * are token outputs, and one more output is its change.
 */
export function takesPerTx(env: Pick<PlanEnv, 'token'>, side: 'buy' | 'sell'): number {
  const s = env.token.slots;
  return side === 'buy' ? Math.max(1, Math.min(s.inputs, MAX_TOKEN_INPUTS)) : Math.max(1, s.outputs - 1);
}

const big = (v: string | number | bigint | undefined | null): bigint => (v === undefined || v === null ? 0n : BigInt(v));

/**
 * What the user can take of one resting order at `lock`, at most `want` base units. It is null
 * when the order cannot be taken. That is when it is not a plain order of the opposite side, is the
 * user's own, is not active, is past its expiry or beyond the limit, or when its quantity rules
 * refuse the fill.
 */
function pickOf(env: PlanEnv, o: BookOrderUtxo, listed: bigint, side: 'buy' | 'sell', limit: bigint, want: bigint, lock: bigint): { fill: TakeFill; partial: boolean } | null {
  const st = o.order.state;
  const k = baseKind(st.kind);
  if (side === 'buy' ? k !== 'KobAsk' : k !== 'KobBid') return null;
  if (side === 'buy' && !o.custody) return null;
  // A Collected bid that has bought is filled through its bought-custody, which must be known.
  if (side === 'sell' && boughtOf(st) && !o.boughtCustody) return null;
  let d;
  try {
    d = describeOrder(st, env.kob);
  } catch {
    return null;
  }
  if (d.maker.toLowerCase() === env.maker.toLowerCase()) return null;
  if (d.tokenCovId.toLowerCase() !== env.token.covenantId.toLowerCase() || d.scale !== env.token.scale) return null;
  if (d.activeFrom > lock || (d.expiryDaa > 0n && lock >= d.expiryDaa)) return null;
  const utxoDaa = big(o.order.blockDaaScore);
  const a = d.auction;
  // A schedule fills once per interval since its UTXO, at most maxFill a time.
  if (a && a.interval > 0n && lock < utxoDaa + a.interval) return null;
  let price: bigint | null;
  try {
    price = a && a.slope > 0n ? env.kob.orderPriceAt(st, lock, utxoDaa) : d.price;
  } catch {
    price = null;
  }
  if (price === null || price <= 0n) return null;
  // The taker pays an ask its price less its tip. A bid pays the taker its price plus its tip.
  const net = side === 'buy' ? price - d.tip : price + d.tip;
  if (side === 'buy' ? net > limit : net < limit) return null;
  let avail: bigint;
  try {
    // A bid's escrow buys more than its amount, because its unused delivery carriers buy too. It
    // is taken for the amount the book lists.
    avail = side === 'buy' ? big(o.custody!.state.amount) : env.kob.bidBuyingPower(st, big(o.order.amount));
  } catch {
    return null;
  }
  if (side === 'sell' && listed < avail) avail = listed;
  if (avail <= 0n) return null;
  let n = want < avail ? want : avail;
  if (a && a.maxFill > 0n && n > a.maxFill) n = a.maxFill;
  // A FOK order fills whole or not at all.
  if (d.tif === 'fok' && n !== avail) return null;
  try {
    if (!env.kob.fillOk(st, n, big(o.order.amount))) return null;
  } catch {
    return null;
  }
  let kas: bigint | null;
  try {
    kas = side === 'buy' ? env.kob.askProceeds(st, n, lock, utxoDaa) : env.kob.bidSpend(st, n, lock, utxoDaa);
  } catch {
    kas = null;
  }
  if (kas === null || kas <= 0n) return null;
  return { fill: { covenantId: o.covenantId, side: side === 'buy' ? 'ask' : 'bid', maker: d.maker, price, tip: d.tip, amount: n, kas }, partial: n < avail };
}

/** The rows of the side a `side` order takes, best price first, that the node confirmed. */
function rowsOf(env: PlanEnv, side: 'buy' | 'sell'): { u: BookOrderUtxo; listed: bigint }[] {
  const rows: BookOrder[] = (side === 'buy' ? env.book.askOrders : env.book.bidOrders) ?? [];
  const out: { u: BookOrderUtxo; listed: bigint }[] = [];
  const seen = new Set<string>();
  for (const r of rows) {
    const k = r.covenantId?.toLowerCase();
    if (!k || seen.has(k)) continue;
    seen.add(k);
    const u = env.bookOrders?.get(k);
    if (u) out.push({ u, listed: r.amount });
  }
  return out;
}

/**
 * The crossing orders the book offers to `amount`, best first, grouped into transactions of
 * `takesPerTx`.
 */
export function takeSteps(env: PlanEnv, side: 'buy' | 'sell', limit: bigint, amount: bigint): { steps: Taken[][]; rest: bigint } {
  const lock = takeLockTime(env);
  const per = takesPerTx(env, side);
  const picks: Taken[] = [];
  let left = amount;
  for (const { u, listed } of rowsOf(env, side)) {
    if (left <= 0n || picks.length >= per * MAX_TAKE_STEPS) break;
    const f = pickOf(env, u, listed, side, limit, left, lock);
    if (!f) continue;
    picks.push({ fill: f.fill, utxo: u, partial: f.partial });
    left -= f.fill.amount;
  }
  const steps: Taken[][] = [];
  for (let i = 0; i < picks.length; i += per) steps.push(picks.slice(i, i + per));
  return { steps, rest: left };
}

const stepOf = (p: Taken[]): TakeStep => ({ fills: p.map((x) => x.fill), amount: p.reduce((s, x) => s + x.fill.amount, 0n), kas: p.reduce((s, x) => s + x.fill.kas, 0n) });

/**
 * The most KAS a buy pays for `amount` at `limit`, rounded up, or the least a sell receives,
 * rounded down.
 */
export function takeBound(side: 'buy' | 'sell', amount: bigint, limit: bigint, scale: bigint): bigint {
  return side === 'buy' ? ceilDiv(amount * limit, scale) : (amount * limit) / scale;
}

/** The `batch` request of one take transaction. */
export interface TakeRequest {
  action: 'batch';
  lockTime: string;
  legs: unknown[];
  updates: [];
  takerTokens: TokenUtxo[];
  taker: string;
  takerTokenCarrier: string;
  receivers: [];
  payments: [];
  funding: KeyUtxo[];
  change: string;
  records: [];
  fee?: { feeRate?: string; feeMode?: string };
}

// A Top-up bid's fill is delivered as form 0, a plain UTXO of n to the maker. The contract lets the
// filler pick the form, and the pre-sign check accepts no borrow-enabled output to another key.
const deliveryOf = (p: Taken) => {
  const st = p.utxo.order.state;
  if (boughtOf(st) && p.utxo.boughtCustody) return { delivery: { custody: p.utxo.boughtCustody } };
  if (deliveryModeOf(st) === '2') return { delivery: { form: 0 } };
  return {};
};

const legOf = (p: Taken) => {
  const o = p.utxo.order;
  const order = { transactionId: o.transactionId, index: o.index, amount: o.amount, blockDaaScore: o.blockDaaScore ?? '0', covenantId: o.covenantId ?? p.utxo.covenantId, state: o.state.state };
  return p.fill.side === 'ask'
    ? { kind: 'ask', order, custody: p.utxo.custody, amount: str(p.fill.amount), t: null }
    : { kind: 'bid', order, amount: str(p.fill.amount), t: null, ...deliveryOf(p) };
};

const INSUFFICIENT_RE = /insufficient funds: need (\d+) sompi, have (\d+) sompi/;

/**
 * Builds the take transaction of `picks`, funded from the wallet, or gives the reason it cannot be
 * built.
 */
function buildTake(env: PlanEnv, side: 'buy' | 'sell', picks: Taken[]): { built: BuiltTx; request: TakeRequest; carrier: bigint } | { issue: PlanIssue } {
  const amount = picks.reduce((s, x) => s + x.fill.amount, 0n);
  const kas = picks.reduce((s, x) => s + x.fill.kas, 0n);
  const carrier = carrierOf(env);
  let takerTokens: TokenUtxo[] = [];
  if (side === 'sell') {
    try {
      takerTokens = selectTokens(usableTokenUtxos(env), amount, Math.min(env.token.slots.inputs, MAX_TOKEN_INPUTS), env.token.program, {
        ...(env.token.family === 'kron' ? { changeCap: KRON_MAX_OUTPUT_AMOUNT } : {}), ...(env.freshTxids ? { fresh: env.freshTxids } : {}),
      });
    } catch (e) {
      if (e instanceof InsufficientFunds) {
        return { issue: e.kind === 'fragmented' ? issue('TOKEN_UTXOS_FRAGMENTED', { max: e.maxInputs ?? 0, needed: e.needed }) : issue('INSUFFICIENT_TOKENS', { needed: e.needed, have: e.have, shortfall: e.shortfall }) };
      }
      throw e;
    }
  }
  // A buy pays the makers and the carrier of its token output. A sell pays only the fee, because
  // its token inputs' KAS comes back.
  const need = side === 'buy' ? kas + carrier : 0n;
  const mk = (funding: KeyUtxo[]): TakeRequest => ({
    action: 'batch', lockTime: str(takeLockTime(env)), legs: picks.map(legOf), updates: [], takerTokens, taker: env.maker, takerTokenCarrier: str(carrier),
    receivers: [], payments: [], funding, change: env.maker, records: [],
    ...(env.feeRate !== undefined || env.feeMode ? { fee: { ...(env.feeRate !== undefined ? { feeRate: str(env.feeRate) } : {}), ...(env.feeMode ? { feeMode: env.feeMode } : {}) } } : {}),
  });
  const balance = env.funding.filter((u) => !u.covenantId).reduce((s, u) => s + BigInt(u.amount), 0n);
  let reserve = DEFAULT_FEE_RESERVE;
  for (let attempt = 0; attempt < 5; attempt++) {
    const room = balance > need ? balance - need : 0n;
    const r = reserve < room ? reserve : room;
    let funding: KeyUtxo[];
    try {
      funding = selectFunding(env.funding, need, r, undefined, env.freshTxids);
    } catch (e) {
      if (e instanceof InsufficientFunds) return { issue: e.kind === 'fragmented' ? issue('FUNDING_FRAGMENTED', { max: e.maxInputs ?? 0 }) : issue('INSUFFICIENT_KAS', { needed: e.needed, have: e.have, shortfall: e.shortfall }) };
      throw e;
    }
    try {
      const { built, request, rate } = buildWithCap(env.fees?.policy, mk(funding), (q) => env.kob.build(guardRequest(q, { maker: env.maker }) as never));
      recordFee(env, built, rate);
      return { built, request, carrier };
    } catch (e) {
      const msg = e instanceof KobError ? e.message : String(e);
      const m = INSUFFICIENT_RE.exec(msg);
      if (!m) return { issue: issue('BUILD_REJECTED', { reason: msg.replace(/^kob-wasm build: (invalid request: )?/, '') }) };
      const shortBy = BigInt(m[1]!) - BigInt(m[2]!);
      if (r >= room) return { issue: issue('INSUFFICIENT_KAS', { needed: balance + shortBy, have: balance, shortfall: shortBy }) };
      reserve = r + shortBy + 1_000_000n;
    }
  }
  return { issue: issue('BUILD_REJECTED', { reason: 'could not size the network fee' }) };
}

/**
 * The book without the orders `ids` (lower-case covenant ids): an order taken, or being taken, is
 * no
 * liquidity. The levels are summed again from the orders left.
 */
export function bookWithout(book: BookView, ids: ReadonlySet<string>): BookView {
  if (!ids.size) return book;
  const side = (levels: BookView['asks'], orders: BookOrder[] | undefined): { levels: BookView['asks']; orders: BookOrder[] | undefined } => {
    if (!orders) return { levels, orders };
    const kept = orders.filter((o) => !o.covenantId || !ids.has(o.covenantId.toLowerCase()));
    if (kept.length === orders.length) return { levels, orders };
    const out: BookView['asks'] = [];
    for (const o of kept) {
      const last = out[out.length - 1];
      if (last && last.price === o.price) {
        last.amount += o.amount;
        last.orders += 1;
      } else out.push({ price: o.price, amount: o.amount, orders: 1 });
    }
    return { levels: out, orders: kept };
  };
  const a = side(book.asks, book.askOrders);
  const b = side(book.bids, book.bidOrders);
  return { ...book, asks: a.levels, bids: b.levels, ...(a.orders ? { askOrders: a.orders } : {}), ...(b.orders ? { bidOrders: b.orders } : {}) };
}

/**
 * The result of `planTake`. It is the plan of the first transaction, or why nothing can be taken,
 * and the caller then places the order another way.
 */
export type TakeOutcome = { plan: OrderPlan } | { none: PlanIssue | null };

/**
 * How a take ends. The rest rests as a limit, which `rest` plans, or it is not placed. A FOK fills
 * all in one transaction or nothing.
 */
export interface TakeMode {
  restKind: 'limit' | 'none';
  rest?: (env: PlanEnv, amount: bigint) => OrderPlan | null;
  fok?: boolean;
}

/**
 * Plans the first take transaction of a `side` order of `amount` at `limit`, with the facts of
 * every
 * later one and of the rest. `mode.rest(env, amount)` plans what is left as a resting order against
 * the book without the orders taken. The transaction builds with fewer orders when one fills more
 * than it can carry (never a FOK, which is refused instead).
 */
export function planTake(env: PlanEnv, side: 'buy' | 'sell', amount: bigint, limit: bigint, pre: PlanIssue[], mode: TakeMode): TakeOutcome {
  const { steps, rest: left } = takeSteps(env, side, limit, amount);
  if (!steps.length) return { none: mode.fok ? issue('TAKE_FOK_UNFILLED', { amount }) : null };
  // All or nothing, so the whole amount goes in one transaction.
  if (mode.fok && (left > 0n || steps.length > 1)) return { none: issue('TAKE_FOK_UNFILLED', { amount }) };
  let first = steps[0]!;
  let built: { built: BuiltTx; request: TakeRequest; carrier: bigint } | null = null;
  let failure: PlanIssue | null = null;
  // A transaction too big for its limits builds with one order less, down to one. A partial fill
  // it refuses, because the order's rest would be dust under KIP-9, is not taken at all.
  const refused = new Set<Taken>();
  while (first.length > 0) {
    const r = buildTake(env, side, first);
    if ('built' in r) {
      built = r;
      break;
    }
    failure = r.issue;
    // With funds or tokens short, fewer orders do not help. A FOK cannot take fewer.
    if (r.issue.code !== 'BUILD_REJECTED' || mode.fok) break;
    const last = first[first.length - 1]!;
    if (last.partial) refused.add(last);
    first = first.slice(0, -1);
  }
  if (!built) return { none: failure };
  const all = [first, ...steps.slice(1)].map((st) => st.filter((x) => !refused.has(x)));
  // The next transaction takes the orders dropped from the first.
  if (first.length < steps[0]!.length) all.splice(1, 0, steps[0]!.slice(first.length).filter((x) => !refused.has(x)));
  const stepFacts = all.filter((s) => s.length > 0).map(stepOf);
  const totalAmount = stepFacts.reduce((s, x) => s + x.amount, 0n);
  const takenIds = new Set(all.flat().map((p) => p.fill.covenantId.toLowerCase()));
  const restAmount = amount - totalAmount;
  const restPlan = restAmount > 0n && mode.rest ? mode.rest({ ...env, book: bookWithout(env.book, takenIds) }, restAmount) : null;
  const s0 = stepFacts[0]!;
  const fee = BigInt(built.built.fee.fee);
  const facts: TakeFacts = {
    side, token: env.token.covenantId, restKind: mode.restKind, limit, scale: env.token.scale, steps: stepFacts, amount: s0.amount, kas: s0.kas, fee, bound: takeBound(side, s0.amount, limit, env.token.scale),
    total: { amount: totalAmount, kas: stepFacts.reduce((s, x) => s + x.kas, 0n) }, rest: restAmount, restPlan, tokenCarrier: side === 'buy' ? built.carrier : 0n,
  };
  const avg = s0.amount > 0n ? (s0.kas * env.token.scale) / s0.amount : null;
  const issues = [...pre, issue('TAKE_NOW', { orders: s0.fills.length }), ...(restAmount > 0n && mode.restKind === 'none' ? [issue('TAKE_REST_NOT_PLACED', { rest: restAmount })] : [])];
  return {
    plan: {
      ok: true, issues, states: [], request: null, built: built.built, take: facts,
      disclosure: {
        side, tokenAmount: s0.amount, scale: env.token.scale, minFill: 1n, minTouch: null, limitPrice: limit, allInPrice: avg, allInTotal: s0.kas,
        expectedPrice: avg, worstPrice: limit, tip: 0n,
        carriers: side === 'buy' ? [{ kind: 'tokenCarrier', amount: built.carrier, count: 1, kept: true }] : [],
        kasLocked: 0n, tokensEscrowed: 0n, fee, refundTip: 0n, keeperTip: 0n,
        expiry: { kind: 'none', daa: null, approxUnixSeconds: null, deadlineUnixSeconds: null }, activatesAt: null, notes: ['takeNow'],
      },
    },
  };
}

/**
 * Retries the build at the fee floor when the funds cannot pay the policy's rate, as `buildCreate`
 * does.
 */
export function planTakeAtFloor(env: PlanEnv, ...a: Parameters<typeof planTake> extends [PlanEnv, ...infer R] ? R : never): TakeOutcome {
  const r = planTake(env, ...a);
  if ('plan' in r || r.none?.code !== 'INSUFFICIENT_KAS') return r;
  const low = atFloor(env);
  return low ? planTake(low, ...a) : r;
}
