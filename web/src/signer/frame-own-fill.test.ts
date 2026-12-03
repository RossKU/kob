// The frame refuses a spend of the wallet's own order without its signature next to anything but
// that order's UTXOs, and in a take any unsigned input that is not a taken order, a UTXO one of
// them holds, or the wallet's own (signer/shapes.ts `ownOrderUnsigned` and `outsideTake`).
//
// On chain anyone may fill a resting order, and the fill also authorises its custody: KCC-20 owner
// scheme 0x04 asks only that the order's input be in the transaction. A full fill of a KobAsk pins
// the maker's payout at output i and not where the tokens go. So an app can add to a take of a
// small ask X of its own key a full fill of the wallet's resting ask O. The wallet's coins pay O's
// all-in to the wallet, and O's custody goes to a token output owned by X, a stray that X's maker
// cancels out. Every claimed state is true, so the frame's own engine run passes, and the take
// shows the stray as what stays in the orders the wallet fills. The engine test of the same spend
// is `crates/kob-tests/tests/audit/own_order_fill.rs`.
//
// Each refused transaction is also signed here as the frame signs (the SDK computes each digest
// from the transaction itself) and run through the script engine (kob.validate). That is the proof
// that it is valid on chain.
import { describe, expect, it } from 'vitest';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import type { BuiltTx, Kcc20State, OrderState, SigPlan } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { golden, goldenRequest, keyUtxo, MAKER, OTHER, TOKEN, tokenState } from '../testing/chain-fixtures';
import { outsideTake, ownOrderUnsigned } from './shapes';
import { summarize } from './summary';

const kob = loadKobNode();
const sdk = loadKaspaSdkNode();
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
const GOLDEN_MAKER = '1b84c5567b126440995d3ed5aaba0565d71e1834604819ff9c17f5e9d5dd078f';
const GOLDEN_TAKER = '462779ad4aad39514614751a71085f2f10e1c7a593e4e030efb5b8721ce55b0b';
/** The covenant ids of the attacker's ask X, its bid X and the wallet's own resting ask O. */
const ASK_X = 'a1'.repeat(32);
const BID_X = 'b1'.repeat(32);
const OWN_COV = 'a2'.repeat(32);
/** O's custody: the whole resting ask the wallet loses. */
const Y = 7000n;
const CARRIER = 1_000_000_000n;
const REFUSED = 'This signer does not sign this transaction';
const OWN_REFUSAL = /^Input \d+ is an order of yours that this transaction spends without your signature, next to other inputs\..*Cancel the order first, or use a wallet extension \(KasWare or Kaspire\)\.$/;
const OUTSIDE_REFUSAL = /^Input \d+ is neither an order this take fills nor a UTXO such an order holds\..*this action needs a wallet extension\.$/;

const frame = (b: BuiltTx) => summarize(kob, b, MAKER.pk, []);
/** A golden take with the resting order's maker OTHER and the wallet as the taker. */
const takeRequest = (name: string) => JSON.parse(JSON.stringify(golden().transactions.find((t) => t.name === name)!.request).split(GOLDEN_MAKER).join(OTHER.pk).split(GOLDEN_TAKER).join(MAKER.pk));
type Leader = Extract<SigPlan, { kind: 'tokenLeader' }>;
type Entry = Extract<SigPlan, { kind: 'entry' }>;
const leaderAt = (b: BuiltTx) => b.plans.findIndex((p) => p.kind === 'tokenLeader');
const orderOf = (b: BuiltTx, cov: string) => b.plans.findIndex((p, i) => p.kind === 'entry' && b.tx.inputs[i]!.utxo.covenantId === cov);

/** The golden ask as the wallet's own, resting at its own outpoint, filled in full. */
function ownAskLeg(): Record<string, any> {
  const o = clone(takeRequest('take.ask.partial').legs[0]);
  Object.assign(o.order, { transactionId: '0d'.repeat(32), index: 13, covenantId: OWN_COV });
  Object.assign(o.order.state, { maker: MAKER.pk, amountLeft: Y.toString() });
  Object.assign(o.custody, { transactionId: '0e'.repeat(32), index: 14 });
  Object.assign(o.custody.state, { owner: OWN_COV, amount: Y.toString() });
  o.amount = Y.toString();
  return o;
}

/**
 * `b` with `amount` of the tokens its leader sends to the wallet sent instead to a token output
 * owned by covenant `owner` (scheme 0x04), a stray of that order. The leader's next states say so,
 * so the token program accepts it. When the wallet's output holds more, it is split: the stray is a
 * new output with a carrier and the leader's budget and the fee grow, all from the change.
 */
function strayInto(b0: BuiltTx, amount: bigint, owner: string): BuiltTx {
  const b = clone(b0);
  const at = leaderAt(b);
  const leader = b.plans[at] as Leader;
  const k = leader.nextStates.findIndex((s) => s.owner === MAKER.pk && BigInt(s.amount) >= amount);
  expect(k).toBeGreaterThanOrEqual(0);
  // the k-th next state is the k-th output of the token bound to the leader
  const outs = b.tx.outputs.map((u, j) => (u.covenant?.authorizingInput === at && u.covenant.covenantId === TOKEN.covenantId ? j : -1)).filter((j) => j >= 0);
  const to = outs[k]!;
  const stray = tokenState(amount, owner, 4);
  const toWallet = leader.nextStates[k] as Kcc20State;
  if (BigInt(toWallet.amount) === amount) {
    leader.nextStates[k] = stray;
    b.tx.outputs[to]!.scriptPublicKey = kob.tokenScriptPublicKey(leader.template, stray);
    return b;
  }
  const extraFee = 10_000_000n;
  b.tx.inputs[at]!.computeBudget += 1;
  leader.nextStates[k] = { ...toWallet, amount: (BigInt(toWallet.amount) - amount).toString() };
  leader.nextStates.splice(k + 1, 0, stray);
  const out = b.tx.outputs[to]!;
  out.scriptPublicKey = kob.tokenScriptPublicKey(leader.template, leader.nextStates[k]!);
  b.tx.outputs.splice(to + 1, 0, { ...clone(out), value: CARRIER.toString(), scriptPublicKey: kob.tokenScriptPublicKey(leader.template, stray) });
  const change = b.fee.changeOutput! + (b.fee.changeOutput! > to ? 1 : 0);
  b.fee.changeOutput = change;
  b.tx.outputs[change]!.value = (BigInt(b.tx.outputs[change]!.value) - CARRIER - extraFee).toString();
  b.fee.fee = (BigInt(b.fee.fee) + extraFee).toString();
  return b;
}

/**
 * Signs `b` as the frame does (the SDK computes each digest from the transaction itself), lets
 * kob-wasm assemble the other signature scripts and runs the script engine on the result. Throws
 * when consensus refuses it. The edited transaction keeps its stated budgets, so nothing that the
 * signatures commit to changes after signing.
 */
function signAndValidate(b: BuiltTx): void {
  const tx = sdk.Transaction.deserializeFromSafeJSON(JSON.stringify(b.tx));
  const key = new sdk.PrivateKey(MAKER.sk);
  const sigs = b.sign.map((r) => ({ inputIndex: r.inputIndex, signature: sdk.createInputSignature(tx, r.inputIndex, key, sdk.SighashType.All).slice(2) }));
  // the requests' digests are the builder's, of the transaction before the edit
  kob.validate(kob.finalize({ ...b, sign: [] }, sigs, { tightenBudgets: false }));
}

/** `b` with the claimed state of order input `i` naming `maker`, its claimed script to match. */
function claimMaker(b0: BuiltTx, i: number, maker: string): BuiltTx {
  const b = clone(b0);
  const plan = b.plans[i] as Entry;
  const st = kob.decodeState(plan.template, plan.state) as OrderState;
  const claimed = { ...st, state: { ...st.state, maker } } as OrderState;
  plan.state = kob.encodeState(claimed);
  b.tx.inputs[i]!.utxo = { ...b.tx.inputs[i]!.utxo, scriptPublicKey: kob.scriptPublicKey(claimed) };
  return b;
}

/** The frame refuses `b` with `refusal`, and with nothing but its shape. */
function expectRefused(b: BuiltTx, refusal: RegExp): void {
  const s = frame(b);
  expect(s.problemCodes).toEqual(['frame-shape']);
  expect(s.lines.find((l) => l.label === REFUSED)!.value).toMatch(refusal);
}

/** The take of 4000 from OTHER's ask X with a full fill of the wallet's own ask O, its custody left in X. */
function ownAskIntoAsk(): { b: BuiltTx; x: number; o: number } {
  const req = takeRequest('take.ask.partial');
  req.legs.push(ownAskLeg());
  const honest = kob.build(req);
  return { b: strayInto(honest, Y, ASK_X), x: orderOf(honest, ASK_X), o: orderOf(honest, OWN_COV) };
}

/** The sale of 4000 into a bid X of another key with a full fill of the wallet's own ask O, its custody left in X. */
function ownAskIntoBid(): { b: BuiltTx; x: number; o: number } {
  const req = takeRequest('take.bid.partial');
  req.legs.push(ownAskLeg());
  req.funding = [keyUtxo(MAKER.pk, 100_000_000_000n, 201)];
  req.taker = MAKER.pk;
  req.change = MAKER.pk;
  const honest = kob.build(req);
  return { b: strayInto(honest, Y, BID_X), x: orderOf(honest, BID_X), o: orderOf(honest, OWN_COV) };
}

describe('a take that also fills the wallet\'s own resting ask in full is refused', () => {
  it('a buy from an ask X: an honest take of X on screen, the whole of O left in X, valid on chain', () => {
    const { b, x, o } = ownAskIntoAsk();
    expect(() => signAndValidate(b)).not.toThrow();
    const d = frame(b).decoded!;
    // every claimed state is the true one, and the decoder reads an honest take of 4000 from X
    expect(d.blocking).toEqual([]);
    expect(d.kind).toBe('take');
    expect(d.take!.fills.map((f) => f.input)).toEqual([x]);
    expect(d.take!.amount).toBe(4000n);
    expect(d.inputs[o]!.order).toMatchObject({ makerIsWallet: true, action: 'fill' });
    expect(d.net.tokens.find((t) => t.ref.covenantId === TOKEN.covenantId)!.walletDelta).toBe(4000n);
    // O's payout is the wallet's own KAS, and its Y tokens go to X, read as X's own remainder
    expect(d.outputs[o]).toMatchObject({ kind: 'kas-change' });
    expect(d.outputs.find((u) => u.token?.amount === Y)).toMatchObject({ kind: 'fill-continue', token: { escrowOf: ASK_X } });
    expectRefused(b, OWN_REFUSAL);
    expect(ownOrderUnsigned(d)?.index).toBe(o);
    // the take rule refuses it as well
    expect(outsideTake(d)?.index).toBe(o);
  });

  it('a sale into a bid X: the same with O\'s custody left in the bid, valid on chain', () => {
    const { b, x, o } = ownAskIntoBid();
    expect(() => signAndValidate(b)).not.toThrow();
    const d = frame(b).decoded!;
    expect(d.blocking).toEqual([]);
    expect(d.kind).toBe('take');
    expect(d.take).toMatchObject({ side: 'sell', amount: 4000n });
    expect(d.take!.fills.map((f) => f.input)).toEqual([x]);
    expect(d.net.tokens.find((t) => t.ref.covenantId === TOKEN.covenantId)!.walletDelta).toBe(-4000n);
    expect(d.outputs.find((u) => u.token?.amount === Y)).toMatchObject({ kind: 'fill-continue', token: { escrowOf: BID_X } });
    expectRefused(b, OWN_REFUSAL);
    expect(ownOrderUnsigned(d)?.index).toBe(o);
  });

  it('the maker\'s own refund paid from a coin of the key, and a fill of its own ask alone, are not refused', () => {
    // kob/cancel.ts planRefund with reclaimTip, as ui/orders/actions.ts sends it
    const refund = kob.build(goldenRequest('refund.ask.idle90d.keeperChange', MAKER.pk) as never);
    expect(refund.sign.map((r) => r.pubkey)).toContain(MAKER.pk);
    const req = takeRequest('take.ask.partial');
    req.legs = [ownAskLeg()];
    for (const b of [refund, kob.build(req)]) {
      const s = frame(b);
      expect(s.decoded!.inputs.some((x) => !x.willSign && x.order?.makerIsWallet)).toBe(true);
      expect(s.lines.some((l) => l.label === REFUSED)).toBe(false);
      expect(s.problemCodes).toEqual([]);
    }
  });
});

describe('O claimed as an order of another key: the frame\'s own engine run or the chain refuses the lie', () => {
  it('with the attack\'s outputs, the claimed fill of another key\'s ask fails the engine run at O: its payout goes to the wallet', () => {
    const { b, o } = ownAskIntoAsk();
    const lie = claimMaker(b, o, OTHER.pk);
    const d = frame(lie).decoded!;
    // O is now a taken ask of OTHER. Its 7000 count as bought, which the wallet's output does not
    // hold, so the frame's own net check refuses the take, not the rules of the wallet's orders.
    expect(d.take!.fills.map((f) => f.input)).toContain(o);
    expect(d.take!.amount).toBe(4000n + Y);
    expect(frame(lie).lines.find((l) => l.label === REFUSED)!.value).toBe('The fills it lists do not add up to the tokens your key receives.');
    // and its engine run fails at O: KobAsk.settle pins output i to P2PK of the claimed maker, and
    // output i pays the wallet
    expect(() => signAndValidate(lie)).toThrow(new RegExp(`input ${o}: VerifyError`));
  });

  it('with outputs that pay the claimed maker, the claimed world is valid, and the real O refuses it on chain', () => {
    const req = takeRequest('take.ask.partial');
    const leg = ownAskLeg();
    leg.order.state.maker = OTHER.pk;
    req.legs.push(leg);
    const claimed = strayInto(kob.build(req), Y, ASK_X);
    const o = orderOf(claimed, OWN_COV);
    expect(() => signAndValidate(claimed)).not.toThrow();
    // the real UTXO at O's outpoint is the wallet's ask: same covenant id, its maker the wallet
    const real = claimMaker(claimed, o, MAKER.pk);
    expect(() => signAndValidate(real)).toThrow(new RegExp(`input ${o}: VerifyError`));
  });
});

describe('a take spends no input outside the orders it fills', () => {
  it('a full fill of another key\'s curve ask next to the take of X, its custody left in X: valid on chain, refused', () => {
    const req = takeRequest('take.ask.partial');
    const curve = takeRequest('take.curve.close').legs[0];
    req.legs.push(curve);
    const amount = BigInt(curve.custody.state.amount);
    const b = strayInto(kob.build(req), amount, ASK_X);
    const c = orderOf(b, curve.order.covenantId);
    expect(() => signAndValidate(b)).not.toThrow();
    const d = frame(b).decoded!;
    expect(d.blocking).toEqual([]);
    // the wallet pays the curve's maker, and the curve's custody, released, is read as X's remainder
    expect(d.take!.fills.map((f) => f.input)).toEqual([orderOf(b, ASK_X)]);
    expect(d.outputs.find((u) => u.token?.amount === amount)).toMatchObject({ kind: 'fill-continue', token: { escrowOf: ASK_X } });
    expectRefused(b, OUTSIDE_REFUSAL);
    expect(ownOrderUnsigned(d)).toBeNull();
    expect(outsideTake(d)?.index).toBe(c);
  });

  it('an extra covenant-owned token input no taken order owns, its tokens left in X', () => {
    const b = clone(kob.build(takeRequest('take.ask.partial')));
    const at = leaderAt(b);
    const extra = { ...clone(b.tx.inputs[at]!), transactionId: '0f'.repeat(32), index: 15 };
    const state = tokenState(500n, 'c9'.repeat(32), 4);
    extra.utxo = { ...extra.utxo, scriptPublicKey: kob.tokenScriptPublicKey('KCC20Ref', state) };
    b.tx.inputs.push(extra);
    b.plans.push({ kind: 'tokenDelegator', template: 'KCC20Ref', state, witness: { kind: 'covenantId' } } as SigPlan);
    b.roles.push('KCC20Ref.delegator.covid');
    const leader = b.plans[at] as Leader;
    const rest = leader.nextStates.findIndex((s) => s.owner === ASK_X);
    leader.nextStates[rest] = { ...leader.nextStates[rest]!, amount: (BigInt(leader.nextStates[rest]!.amount) + 500n).toString() };
    const outs = b.tx.outputs.map((u, j) => (u.covenant?.authorizingInput === at ? j : -1)).filter((j) => j >= 0);
    b.tx.outputs[outs[rest]!]!.scriptPublicKey = kob.tokenScriptPublicKey('KCC20Ref', leader.nextStates[rest]!);
    b.tx.outputs[b.fee.changeOutput!]!.value = (BigInt(b.tx.outputs[b.fee.changeOutput!]!.value) + BigInt(extra.utxo.amount)).toString();
    const d = frame(b).decoded!;
    expect(d.blocking).toEqual([]);
    expect(d.net.tokens[0]!.released).toBe(500n);
    expectRefused(b, OUTSIDE_REFUSAL);
    expect(outsideTake(d)?.index).toBe(b.tx.inputs.length - 1);
  });
});

describe('the honest takes still pass', () => {
  // Every golden these rules refuse is one the decoder already blocks on its own:
  // - a top-up of the bid maker's receive UTXO, an unsigned UTXO of another key (the app fills a
  //   bid with no delivery form, kob/take.ts);
  // - a stop triggered, armed or trailed next to its evidence fill, an executor's batch whose
  //   conditional continues in an output the wallet cannot read.
  it('no golden take of another key\'s orders that the decoder reads is refused by these rules', () => {
    const names = golden().transactions.map((g) => g.name);
    const passing: string[] = [];
    const refused: string[] = [];
    for (const n of names) {
      let b: BuiltTx;
      try {
        b = kob.build(takeRequest(n));
      } catch {
        continue;
      }
      if (!b.sign.some((r) => r.pubkey === MAKER.pk)) continue;
      const s = frame(b);
      if (!s.decoded!.inputs.some((x) => !x.willSign && x.type === 'order')) continue;
      if (s.problemCodes.length === 0) passing.push(n);
      const why = s.lines.find((l) => l.label === REFUSED)?.value ?? '';
      if ((OWN_REFUSAL.test(why) || OUTSIDE_REFUSAL.test(why)) && !s.decoded!.blocking.length) refused.push(n);
    }
    expect(refused).toEqual([]);
    // the plain takes of both sides and families, and the fills of conditional and curve orders
    // that end and pay the wallet what they held
    expect(passing).toEqual(expect.arrayContaining(['take.ask.partial', 'take.ask.market', 'take.bid.partial', 'take.sell.twoBids', 'take.bid.acc.close', 'take.bid.topup.plain', 'kron.take.bid.partial', 'kron2732.take.bid.partial', 'take.curve.close', 'cond.ask.takeProfit.close', 'cond.bid.acc.close']));
    expect(passing.length).toBeGreaterThanOrEqual(38);
  });
});
