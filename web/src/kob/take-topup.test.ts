// Selling into a Top-up (mode 2) bid. The filler picks the form of each fill (KobBid.sil fill). The
// web's take delivers form 0, a plain UTXO of n to the maker, as the router does
// (docs/design/bid-delivery-spec.md, section 12). The take is built by kob-wasm, signed with the
// taker's key only and run in the script engine, and the pre-sign decoder accepts it.
import { describe, expect, it } from 'vitest';
import type { BookOrderUtxo, BookView, OrderPlan, PlanEnv } from './plan-types';
import { errors } from './plan-types';
import { planOrder } from './plan';
import { decodeSigning } from './decode';
import { expectedFromPlan } from '../ui/ticket/plan-expected';
import type { BuiltTx } from './types';
import { CLOCK, KAS, MAKER_PK, MAKER_SK, OTHER_PK, TOK, consensusCheck, keyUtxo, kob, makeEnv, market3x3, tokenUtxo } from '../testing/fixtures';
import { nodeFactsOf, snapshotOfRecovered } from '../testing/chain-fixtures';

const K = kob();
const M = market3x3();
const PRICE = 250_000_000n;

/** A Top-up bid of OTHER_PK for `amount`, placed through the app's own plan. */
function topupBid(amount: bigint): { row: { covenantId: string; price: bigint; amount: bigint; tip: bigint }; utxo: BookOrderUtxo } {
  const env: PlanEnv = { ...makeEnv({ market: M, book: { asks: [], bids: [] } }), maker: OTHER_PK, funding: [keyUtxo(10_000n * KAS, OTHER_PK)], tokenUtxos: [tokenUtxo(M, 1_000n * TOK, 10n * KAS, OTHER_PK)] };
  const p = planOrder(env, { type: 'limit', side: 'buy', amount, price: PRICE, minFill: TOK, delivery: { choice: 'topup' } });
  expect(errors(p)).toEqual([]);
  const snap = snapshotOfRecovered(K.recoverOrders(p.built!.tx)[0]!, CLOCK.daa - 1000n);
  expect((snap.order.state.state as unknown as { mode: string }).mode).toBe('2');
  return { row: { covenantId: snap.covenantId, price: PRICE, amount, tip: 0n }, utxo: { covenantId: snap.covenantId, order: snap.order, custody: null } };
}

function takerEnv(bid: ReturnType<typeof topupBid>): PlanEnv {
  const book: BookView = { asks: [], bids: [{ price: bid.row.price, amount: bid.row.amount, orders: 1 }], askOrders: [], bidOrders: [bid.row] };
  return { ...makeEnv({ book, tokenAmounts: [100n * TOK] }), bookOrders: new Map([[bid.row.covenantId.toLowerCase(), bid.utxo]]) };
}
const sell = (env: PlanEnv, amount: bigint): OrderPlan => planOrder(env, { type: 'limit', side: 'sell', amount, price: PRICE, crossing: 'take' });

describe('selling into a Top-up bid', () => {
  it('delivers a plain UTXO of n to the maker, form 0; consensus-valid; the decoder accepts it', () => {
    const bid = topupBid(10n * TOK);
    const requests: { legs: { delivery?: unknown }[] }[] = [];
    const env = takerEnv(bid);
    const build = env.kob.build.bind(env.kob);
    const p = sell({ ...env, kob: Object.assign(Object.create(env.kob), { build: (q: never) => (requests.push(q), build(q)) }) }, 2n * TOK);
    expect(errors(p)).toEqual([]);
    expect(p.take!.amount).toBe(2n * TOK);
    expect(requests.at(-1)!.legs[0]!.delivery).toEqual({ form: 0 });
    consensusCheck(K, p.built!, [MAKER_SK]);
    const d = decodeSigning({ kob: K, built: p.built!, maker: MAKER_PK, expected: expectedFromPlan(p), nodeInputs: nodeFactsOf(p.built!) });
    expect(d.blocking.map((b) => `${b.code}: ${b.message}`)).toEqual([]);
    const payout = d.outputs.find((o) => o.kind === 'fill-payout' && o.recipient === OTHER_PK && o.token);
    expect(payout?.token?.amount).toBe(2n * TOK);
    expect(d.take?.amount).toBe(2n * TOK);
  });

  it('negative: the same take delivered as a new receive UTXO (form 1) stays refused by the decoder', () => {
    const bid = topupBid(10n * TOK);
    const requests: { legs: { delivery?: unknown }[] }[] = [];
    const env = takerEnv(bid);
    const build = env.kob.build.bind(env.kob);
    const p = sell({ ...env, kob: Object.assign(Object.create(env.kob), { build: (q: never) => (requests.push(q), build(q)) }) }, 2n * TOK);
    const q = requests.at(-1)!;
    const built = K.build({ ...q, legs: q.legs.map((l) => ({ ...l, delivery: { form: 1 } })) } as never) as BuiltTx;
    consensusCheck(K, built, [MAKER_SK]);
    const d = decodeSigning({ kob: K, built, maker: MAKER_PK, expected: expectedFromPlan(p), nodeInputs: nodeFactsOf(built) });
    expect(d.blocking.map((b) => b.code)).toContain('token-state-unplain');
  });
});
