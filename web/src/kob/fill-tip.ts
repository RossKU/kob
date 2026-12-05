// The executor tip that makes an order fill at any spread, the ticket's "Tip executors" option.
//
// An executor fills an order only when what it earns, the spread and the tips, pays the match
// transaction's network fee. A spread thinner than that fee never fills. The tip here is the fee
// of a match of this very order, measured by building one now. The planned order, from its
// placement's own outputs, is matched one to one with an opposite order of the same price at the
// minimum fill. That fee times TIP_FEE_MARGIN_PCT is spread over the order's whole amount, so one
// fill of the whole order pays its match. A small partial fill pays less than its match and may
// wait.
import type { OrderPlan, PlanEnv } from './plan-types';
import type { KeyUtxo, OrderState, TokenUtxo } from './types';
import { baseKind } from './order-facts';
import { makeAsk, makeBid, str } from './orders/common';
import { custodyState, keyState } from './token-state';
import { ceilDiv } from './units';
import { feeChoiceOf, pickRate } from './fee-policy';

/** The tip pays this percentage of the measured match fee. */
export const TIP_FEE_MARGIN_PCT = 125n;

const DUMMY = (n: number): string => n.toString(16).padStart(2, '0').repeat(32);

/**
 * The fee rate an executor's match is measured at, as a decimal string: the rate the fee policy
 * picks from the estimate for the placement's urgency, before any total cap (the wallet's own
 * limit lowers only the placement). Without a fee context or a remembered choice it is the
 * placement's own rate.
 */
function matchRate(env: Pick<PlanEnv, 'fees'>, built: NonNullable<OrderPlan['built']>): string | undefined {
  const choice = feeChoiceOf(built);
  if (env.fees && choice) return pickRate(env.fees.policy, env.fees.estimate, choice.urgency).rate.toString();
  return built.fee.feeRate || undefined;
}

/**
 * The network fee in sompi of one match of the planned order at its minimum fill, built now at
 * `matchRate`. The order is `plan.states[0]`, a plain KobAsk or KobBid of a KAS market.
 *
 * When the match does not build, it measures a one-order fill instead. It returns null when
 * neither builds.
 */
export function measureMatchFee(env: PlanEnv, plan: OrderPlan): bigint | null {
  const st = plan.states[0];
  const built = plan.built;
  if (!st || !built || plan.states.length !== 1) return null;
  const k = baseKind(st.kind);
  if (k !== 'KobAsk' && k !== 'KobBid') return null;
  let rec;
  try {
    rec = env.kob.recoverOrders(built.tx).find((r) => r.output === 0) ?? env.kob.recoverOrders(built.tx)[0];
  } catch {
    return null;
  }
  if (!rec) return null;
  const s = st.state as unknown as Record<string, string>;
  const n = BigInt(s.minFill!);
  const price = BigInt(s.price!);
  if (n <= 0n || price <= 0n) return null;
  const daa = env.clock.daa;
  const at = (BigInt(s.activeFrom ?? '0') > daa ? BigInt(s.activeFrom!) : daa).toString();
  const tx = built.tx.id;
  const own = { transactionId: tx, index: rec.output, amount: rec.value, blockDaaScore: str(daa), covenantId: rec.covenantId, state: st.state };
  const ownCustody: TokenUtxo | null = rec.custody
    ? { transactionId: tx, index: rec.custody.output, amount: rec.custody.value, blockDaaScore: str(daa), covenantId: env.token.covenantId, state: rec.custody.state }
    : null;
  const ownLeg = k === 'KobAsk' ? { kind: 'ask', order: own, custody: ownCustody, amount: str(n), t: null } : { kind: 'bid', order: own, amount: str(n), t: null };
  const rate = matchRate(env, built);
  const fee = rate ? { feeRate: rate, ...(built.fee.feeMode ? { feeMode: built.fee.feeMode } : {}) } : undefined;
  const funding: KeyUtxo[] = [{ transactionId: DUMMY(0xf1), index: 0, amount: str(1_000_000n * 100_000_000n), blockDaaScore: str(daa), covenantId: null, pubkey: env.maker }];
  const base = { action: 'batch', lockTime: at, updates: [], receivers: [], payments: [], funding, change: env.maker, records: [], takerTokenCarrier: str(env.carrier ?? 100_000_000n), ...(fee ? { fee } : {}) };
  const feeOf = (r: unknown): bigint | null => {
    try {
      return BigInt(env.kob.build(r as never).fee.fee);
    } catch {
      return null;
    }
  };
  // The match is an opposite order of the same price at the minimum fill, on its own UTXO.
  const exp = BigInt(s.expiryDaa ?? '0');
  const common = { minFill: n, price, expiryDaa: exp };
  let other: OrderState;
  let otherLeg: unknown;
  if (k === 'KobAsk') {
    other = makeBid(env, common);
    const escrow = env.kob.bidEscrow(other, n, 1n);
    if (escrow === null) return null;
    otherLeg = { kind: 'bid', order: { transactionId: DUMMY(0xf2), index: 0, amount: str(escrow), blockDaaScore: str(daa), covenantId: DUMMY(0xf3), state: other.state }, amount: str(n), t: null };
  } else {
    other = makeAsk(env, { ...common, amount: n });
    const custody: TokenUtxo = { transactionId: DUMMY(0xf2), index: 1, amount: str(env.carrier ?? 100_000_000n), blockDaaScore: str(daa), covenantId: env.token.covenantId, state: custodyState(env.token.family, n, DUMMY(0xf3), env.token.family === 'kron' ? null : env.token.extensionCommitment) };
    otherLeg = { kind: 'ask', order: { transactionId: DUMMY(0xf2), index: 0, amount: str(env.carrier ?? 100_000_000n), blockDaaScore: str(daa), covenantId: DUMMY(0xf3), state: other.state }, custody, amount: str(n), t: null };
  }
  const match = feeOf({ ...base, legs: k === 'KobAsk' ? [otherLeg, ownLeg] : [ownLeg, otherLeg], takerTokens: [], taker: env.maker });
  if (match !== null) return match;
  // One order filled by a taker, an executor with inventory.
  const takerTokens: TokenUtxo[] = k === 'KobBid'
    ? [{ transactionId: DUMMY(0xf4), index: 0, amount: str(env.carrier ?? 100_000_000n), blockDaaScore: str(daa), covenantId: env.token.covenantId, state: keyState(env.token.family, n, env.maker, env.token.extensionCommitment, env.token.program) }]
    : [];
  return feeOf({ ...base, legs: [ownLeg], takerTokens, taker: env.maker });
}

/**
 * The sompi per whole token that pay `fee` x TIP_FEE_MARGIN_PCT on one fill of `amount` base
 * units, rounded up.
 */
export function tipForFee(fee: bigint, amount: bigint, scale: bigint): bigint {
  if (fee <= 0n || amount <= 0n) return 0n;
  return ceilDiv(fee * TIP_FEE_MARGIN_PCT * scale, 100n * amount);
}

/**
 * The tip of the plan's order in sompi per whole token, over its whole amount, and what it pays in
 * all. For a buy the amount is what its budget buys at the limit. The total is about the measured
 * fee x TIP_FEE_MARGIN_PCT. It is null when the fee cannot be measured.
 */
export function executorTip(env: PlanEnv, plan: OrderPlan): { tip: bigint; fee: bigint; total: bigint } | null {
  const fee = measureMatchFee(env, plan);
  const d = plan.disclosure;
  if (fee === null || !d || d.tokenAmount <= 0n) return null;
  const tip = tipForFee(fee, d.tokenAmount, d.scale);
  return { tip, fee, total: ceilDiv(d.tokenAmount * tip, d.scale) };
}
