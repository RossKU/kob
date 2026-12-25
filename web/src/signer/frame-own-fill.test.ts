// The frame admits an input the wallet does not sign only from a closed list: a taken order or a
// UTXO it owns, a holding of an order the wallet signs, the wallet's own KRON unit or lock share,
// or the wallet's own order in its refund (signer/shapes.ts `unsignedNotAdmitted`).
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
import { unsignedNotAdmitted } from './shapes';
import { bundle } from '../testing/hostile-tx';
import { summarize } from './summary';
import { withPrevTxs, withRealPrevTxs } from '../testing/prev-tx-fixtures';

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
const UNSIGNED_REFUSAL = /^Input \d+ is spent without your signature, .*this action needs a wallet extension \(KasWare or Kaspire\)\.$/;

/**
 * The frame on `b` with previous transactions that show exactly the entries it claims. For an
 * honest request, and for the attacks here whose every claimed state is true, that is the chain.
 * For a relabelled input it is the claim, which the shape rules still refuse.
 */
const frame = (b: BuiltTx) => {
  const bound = withPrevTxs(kob, b);
  return summarize(kob, bound.built, MAKER.pk, [], undefined, undefined, { txs: bound.prevTxs });
};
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
 * owned by `owner` (scheme 0x04, a stray of that covenant, unless `scheme` says otherwise). The
 * leader's next states say so, so the token program accepts it. When the wallet's output holds
 * more, it is split: the new output has a carrier and the leader's budget and the fee grow, all
 * from the change.
 */
function strayInto(b0: BuiltTx, amount: bigint, owner: string, scheme = 4): BuiltTx {
  const b = clone(b0);
  const at = leaderAt(b);
  const leader = b.plans[at] as Leader;
  const k = leader.nextStates.findIndex((s) => s.owner === MAKER.pk && BigInt(s.amount) >= amount);
  expect(k).toBeGreaterThanOrEqual(0);
  // the k-th next state is the k-th output of the token bound to the leader
  const outs = b.tx.outputs.map((u, j) => (u.covenant?.authorizingInput === at && u.covenant.covenantId === TOKEN.covenantId ? j : -1)).filter((j) => j >= 0);
  const to = outs[k]!;
  const stray = tokenState(amount, owner, scheme);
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
    expectRefused(b, UNSIGNED_REFUSAL);
    expect(unsignedNotAdmitted(d, b, kob, MAKER.pk)?.index).toBe(o);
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
    expectRefused(b, UNSIGNED_REFUSAL);
    expect(unsignedNotAdmitted(d, b, kob, MAKER.pk)?.index).toBe(o);
  });

  it('the maker\'s own refund paid from a coin of the key passes, and names the order it closes', () => {
    // kob/cancel.ts planRefund with reclaimTip, as ui/orders/actions.ts sends it
    const refund = kob.build(goldenRequest('refund.ask.idle90d.keeperChange', MAKER.pk) as never);
    expect(refund.sign.map((r) => r.pubkey)).toContain(MAKER.pk);
    const s = frame(refund);
    expect(s.decoded!.inputs.some((x) => !x.willSign && x.order?.makerIsWallet && x.order.action === 'refund')).toBe(true);
    expect(s.problemCodes).toEqual([]);
    expect(s.lines.find((l) => l.label === 'Closes order')!.value).toMatch(/KobAsk, sell/);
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
    expectRefused(b, UNSIGNED_REFUSAL);
    expect(unsignedNotAdmitted(d, b, kob, MAKER.pk)?.index).toBe(c);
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
    expectRefused(b, UNSIGNED_REFUSAL);
    expect(unsignedNotAdmitted(d, b, kob, MAKER.pk)?.index).toBe(b.tx.inputs.length - 1);
  });
});

describe('the honest takes still pass', () => {
  // Beyond the goldens the decoder already blocks on its own, the rule refuses only fills of order
  // kinds that the decoder reads as no take and kob/take.ts never builds: the conditional and curve
  // orders of another key, filled in full. Those the decoder blocks are:
  // - a top-up of the bid maker's receive UTXO, an unsigned UTXO of another key (the app fills a
  //   bid with no delivery form, kob/take.ts);
  // - a stop triggered, armed or trailed next to its evidence fill, an executor's batch whose
  //   conditional continues in an output the wallet cannot read.
  it('every golden take of another key\'s plain order passes, and only fills of other kinds are refused', () => {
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
      if (UNSIGNED_REFUSAL.test(why) && s.problemCodes.length === 1) {
        // a fill the decoder reads as no take: an order kind kob/take.ts does not fill
        expect(s.decoded!.take, n).toBeNull();
        refused.push(n);
      }
    }
    expect(refused).toEqual(['cond.ask.takeProfit.close', 'cond.bid.stop.auction.close', 'rpt.bid.takeProfit.afterUntil', 'rpt.ask.takeProfit.afterUntil', 'cond.bid.acc.close', 'kron.cond.bid.stop.auction.close', 'kron.rpt.ask.takeProfit.afterUntil', 'take.curve.close']);
    // the plain takes of both sides and families
    expect(passing).toEqual(expect.arrayContaining(['take.ask.partial', 'take.ask.market', 'take.bid.partial', 'take.sell.twoBids', 'take.bid.acc.close', 'take.bid.topup.plain', 'kron.take.bid.partial', 'kron2732.take.bid.partial']));
    expect(passing.length).toBeGreaterThanOrEqual(30);
  });
});

type Delegator = Extract<SigPlan, { kind: 'tokenDelegator' }>;
/**
 * `b` paying `extra` more fee from its change, and input `grow` (if any) with one more unit of
 * compute budget.
 */
function moreFee(b0: BuiltTx, extra: bigint, grow?: number): BuiltTx {
  const b = clone(b0);
  if (grow !== undefined) b.tx.inputs[grow]!.computeBudget += 1;
  const c = b.tx.outputs[b.fee.changeOutput!]!;
  c.value = (BigInt(c.value) - extra).toString();
  b.fee.fee = (BigInt(b.fee.fee) + extra).toString();
  return b;
}
/** The wallet's own ask O alone, filled in full without its signature, its custody sent to OTHER. */
function loneOwnAskToOther(): BuiltTx {
  const req = takeRequest('take.ask.partial');
  req.legs = [ownAskLeg()];
  return strayInto(kob.build(req), Y, OTHER.pk, 0);
}

/**
 * `b` with its inputs in the order `perm` (new index to old index). Each order's output i moves
 * with its input, as its fill pins it there. The bindings, the sign requests, the change and each
 * order's custody input argument (`args[1]`) follow.
 */
function reorder(b0: BuiltTx, perm: number[]): BuiltTx {
  const b = clone(b0);
  const at = new Map(perm.map((old, k) => [old, k]));
  b.tx.inputs = perm.map((i) => clone(b0.tx.inputs[i]!));
  b.plans = perm.map((i) => clone(b0.plans[i]!));
  b.roles = perm.map((i) => b0.roles[i]!);
  b.sign = b0.sign.map((r) => ({ ...r, inputIndex: at.get(r.inputIndex)! }));
  for (const p of b.plans) if (p.kind === 'entry' && p.args[1]?.kind === 'int') p.args[1] = { kind: 'int', value: String(at.get(Number(p.args[1].value))) };
  const rebound = (j: number) => {
    const o = clone(b0.tx.outputs[j]!);
    return { j, o: o.covenant ? { ...o, covenant: { ...o.covenant, authorizingInput: at.get(o.covenant.authorizingInput)! } } : o };
  };
  const orders = b0.plans.map((p, i) => (p.kind === 'entry' ? i : -1)).filter((i) => i >= 0).sort((x, y) => at.get(x)! - at.get(y)!);
  const outs = b0.tx.outputs.map((_, j) => j).filter((j) => !orders.includes(j)).map(rebound);
  for (const i of orders) outs.splice(at.get(i)!, 0, rebound(i));
  b.tx.outputs = outs.map((x) => x.o);
  b.fee.changeOutput = outs.findIndex((x) => x.j === b0.fee.changeOutput);
  return b;
}

/**
 * The claim of the attack: order input `order` and its custody `custody` (a token input after the
 * leader, or the leader itself) said to be KCC-20 UTXOs of the token owned by the token's own
 * covenant id (scheme 0x04). The custody keeps its amount less `a`, and the order holds `a`. Any
 * input of the token authorises such a UTXO.
 */
function asTokenOwnId(b0: BuiltTx, order: number, custody: number, a: bigint): BuiltTx {
  const b = clone(b0);
  const c = b.plans[custody] as Leader | Delegator;
  const cs = tokenState(BigInt((c.state as Kcc20State).amount) - a, TOKEN.covenantId, 4);
  b.plans[custody] = { ...c, state: cs } as SigPlan;
  b.tx.inputs[custody]!.utxo = { ...b.tx.inputs[custody]!.utxo, scriptPublicKey: kob.tokenScriptPublicKey('KCC20Ref', cs) };
  const os = tokenState(a, TOKEN.covenantId, 4);
  b.plans[order] = { kind: 'tokenDelegator', template: 'KCC20Ref', state: os, witness: { kind: 'covenantId' } } as SigPlan;
  b.roles[order] = 'KCC20Ref.delegator.covid';
  b.tx.inputs[order]!.utxo = { ...b.tx.inputs[order]!.utxo, scriptPublicKey: kob.tokenScriptPublicKey('KCC20Ref', os), covenantId: TOKEN.covenantId };
  return b;
}

/**
 * The wallet's placement of a bid (golden `create.bid`) and then `x`, in one transaction. The
 * placement comes first, so its genesis ids hold. Coins of the wallet's key go between them, so
 * that each order of `x` keeps its output i at its own index. Their KAS go to the change.
 */
function withPlacement(x: BuiltTx): BuiltTx {
  const place = kob.build(goldenRequest('create.bid', MAKER.pk) as never);
  const pad = place.tx.outputs.length - place.tx.inputs.length;
  expect(pad).toBeGreaterThanOrEqual(0);
  const b = bundle(kob, place, x);
  const at = place.tx.inputs.length;
  const coins = Array.from({ length: pad }, (_, k) => keyUtxo(MAKER.pk, CARRIER, 230 + k));
  b.tx.inputs.splice(at, 0, ...coins.map((u) => ({ ...clone(place.tx.inputs[0]!), transactionId: u.transactionId, index: u.index, utxo: { ...clone(place.tx.inputs[0]!.utxo), amount: u.amount } })));
  b.plans.splice(at, 0, ...coins.map(() => ({ kind: 'p2pk', pubkey: MAKER.pk }) as SigPlan));
  b.roles.splice(at, 0, ...coins.map(() => 'p2pk'));
  b.sign = b.sign.map((r) => (r.inputIndex >= at ? { ...r, inputIndex: r.inputIndex + pad } : r));
  b.sign.push(...coins.map((_, k) => ({ ...b.sign[0]!, inputIndex: at + k })));
  for (const o of b.tx.outputs) if (o.covenant && o.covenant.authorizingInput >= at) o.covenant.authorizingInput += pad;
  // the custody input argument of each order of x
  for (const p of b.plans.slice(at + pad)) if (p.kind === 'entry' && p.args[1]?.kind === 'int') p.args[1] = { kind: 'int', value: String(Number(p.args[1].value) + at + pad) };
  const change = b.tx.outputs.length - 1;
  b.tx.outputs[change]!.value = (BigInt(b.tx.outputs[change]!.value) + CARRIER * BigInt(pad)).toString();
  b.fee.fee = (BigInt(place.fee.fee) + BigInt(x.fee.fee)).toString();
  b.fee.changeOutput = change;
  return b;
}

describe('the wallet\'s own resting order and its custody, claimed as tokens of the token\'s own id, are refused', () => {
  it('in a send: the custody goes to another key on chain, and the screen shows no order', () => {
    // the custody first, so that it is the token's first input in both worlds
    const real = moreFee(reorder(loneOwnAskToOther(), [1, 0, 2]), 10_000_000n);
    expect(() => signAndValidate(real)).not.toThrow();
    const claimed = asTokenOwnId(real, 1, 0, 1n);
    // the frame's own engine run of the claimed transaction passes
    expect(() => signAndValidate(claimed)).not.toThrow();
    const d = frame(claimed).decoded!;
    expect(d.inputs.filter((x) => x.type === 'order')).toEqual([]);
    expect(d.kind).toBe('send');
    expect(d.net.tokens[0]).toMatchObject({ walletDelta: 0n, released: Y, toOthers: Y });
    expectRefused(claimed, UNSIGNED_REFUSAL);
    expect(unsignedNotAdmitted(d, claimed, kob, MAKER.pk)?.index).toBe(0);
  });

  it('in a placement: the same next to a new order of the wallet', () => {
    const send = moreFee(reorder(loneOwnAskToOther(), [1, 0, 2]), 10_000_000n);
    const real = withPlacement(send);
    expect(() => signAndValidate(real)).not.toThrow();
    const claimed = withPlacement(asTokenOwnId(send, 1, 0, 1n));
    expect(() => signAndValidate(claimed)).not.toThrow();
    const s = frame(claimed);
    expect(s.decoded!.kind).toBe('create');
    expect(s.decoded!.orders.length).toBe(1);
    expect(s.problemCodes).toEqual(['frame-shape']);
    expect(s.lines.find((l) => l.label === REFUSED)!.value).toMatch(UNSIGNED_REFUSAL);
  });

  it('next to a full fill of another key\'s curve ask', () => {
    const req = takeRequest('take.ask.partial');
    req.legs = [takeRequest('take.curve.close').legs[0], ownAskLeg()];
    // O's custody to OTHER, and O after both custodies
    const real = moreFee(reorder(strayInto(kob.build(req), Y, OTHER.pk, 0), [0, 2, 3, 1, 4]), 10_000_000n, 1);
    expect(() => signAndValidate(real)).not.toThrow();
    const claimed = asTokenOwnId(real, 3, 2, 1n);
    expect(() => signAndValidate(claimed)).not.toThrow();
    const d = frame(claimed).decoded!;
    expect(d.take).toBeNull();
    expect(d.inputs.filter((x) => x.type === 'order').map((x) => x.order!.makerIsWallet)).toEqual([false]);
    expectRefused(claimed, UNSIGNED_REFUSAL);
  });
});

/** `b` with output `j` paying OTHER's key instead. */
function payOther(b0: BuiltTx, j: number): BuiltTx {
  const b = clone(b0);
  b.tx.outputs[j]!.scriptPublicKey = `000020${OTHER.pk}ac`;
  return b;
}

describe('the wallet\'s own order without its signature is admitted only in its refund', () => {
  it('a full fill of its own ask alone, its custody sent to another key: valid on chain, refused', () => {
    const b = loneOwnAskToOther();
    expect(() => signAndValidate(b)).not.toThrow();
    const s = frame(b);
    expect(s.decoded!.kind).toBe('other');
    // no T loss on the token net line, and no line names the order
    expect(s.decoded!.net.tokens[0]).toMatchObject({ walletDelta: 0n, released: Y, toOthers: Y });
    expect(s.lines.some((l) => l.label === 'Closes order')).toBe(false);
    expectRefused(b, UNSIGNED_REFUSAL);
  });

  it('a full fill of its own curve ask alone, its custody sent to another key: valid on chain, refused', () => {
    const honest = kob.build(goldenRequest('take.curve.close', MAKER.pk) as never);
    const curve = honest.plans.findIndex((p) => p.kind === 'entry');
    const custody = BigInt(((honest.plans[leaderAt(honest)] as Leader).state as Kcc20State).amount);
    const b = strayInto(honest, custody, OTHER.pk, 0);
    expect(() => signAndValidate(b)).not.toThrow();
    const d = frame(b).decoded!;
    expect(d.inputs[curve]!.order).toMatchObject({ kind: 'KobCurveAsk', makerIsWallet: true, action: 'fill' });
    expect(d.net.tokens[0]!.walletDelta).toBe(0n);
    expectRefused(b, UNSIGNED_REFUSAL);
    expect(unsignedNotAdmitted(d, b, kob, MAKER.pk)?.index).toBe(curve);
  });

  it('a final fill of its own KRON bid with its own units, the bid\'s payment sent to another key: valid on chain, refused', () => {
    const honest = kob.build(goldenRequest('kron.take.bid.ioc', MAKER.pk) as never);
    const bid = honest.plans.findIndex((p) => p.kind === 'entry');
    // The bid pins its delivery at output i and its refund at the output its fill names, and not
    // the KAS it pays for the units. The builder pays them into the wallet's change, the last
    // output. Here they go to OTHER, in an output put before the change, so the bid's pins keep
    // their places.
    const change = honest.fee.changeOutput!;
    expect(change).toBeGreaterThan(bid);
    let b = clone(honest);
    b.tx.outputs.splice(change, 0, { ...clone(b.tx.outputs[change]!), value: CARRIER.toString(), scriptPublicKey: `000020${OTHER.pk}ac` });
    b.fee.changeOutput = change + 1;
    b.tx.outputs[change + 1]!.value = (BigInt(b.tx.outputs[change + 1]!.value) - CARRIER).toString();
    const pay = change;
    b = moreFee(b, 10_000_000n);
    expect(() => signAndValidate(b)).not.toThrow();
    const s = frame(b);
    expect(s.decoded!.inputs[bid]!.order).toMatchObject({ kind: 'KobBidKron', makerIsWallet: true, action: 'fill' });
    expect(s.decoded!.outputs[pay]!.kind).toBe('payment-out');
    expectRefused(b, UNSIGNED_REFUSAL);
  });

  it('a fill whose role is labelled a refund is refused: the claimed entry fills n > 0', () => {
    const b = clone(loneOwnAskToOther());
    const o = b.plans.findIndex((p) => p.kind === 'entry');
    b.roles[o] = 'KobAsk.refund@KCC20Ref';
    const d = frame(b).decoded!;
    expect(d.inputs[o]!.order!.action).toBe('refund');
    expectRefused(b, UNSIGNED_REFUSAL);
    expect(unsignedNotAdmitted(d, b, kob, MAKER.pk)?.index).toBe(o);
  });

  it('every golden refund of the wallet\'s own order without its signature passes, and names the order', () => {
    const names = golden().transactions.map((g) => g.name).filter((n) => /(^|\.)refund\./.test(n));
    const passed: string[] = [];
    for (const n of names) {
      let b: BuiltTx;
      try {
        b = kob.build(goldenRequest(n, MAKER.pk) as never);
      } catch {
        continue;
      }
      if (!b.sign.some((r) => r.pubkey === MAKER.pk)) continue;
      const s = frame(b);
      const own = s.decoded!.inputs.find((x) => !x.willSign && x.order?.makerIsWallet);
      if (!own) continue;
      expect(own.order!.action, n).toBe('refund');
      expect(s.lines.find((l) => l.label === REFUSED)?.value ?? '', n).not.toMatch(UNSIGNED_REFUSAL);
      if (s.problemCodes.length) continue;
      expect(s.lines.some((l) => l.label === 'Closes order'), n).toBe(true);
      passed.push(n);
    }
    expect(passed).toEqual(expect.arrayContaining(['refund.ask.idle90d.keeperChange', 'pair.refund.ask', 'pair.refund.bid', 'pair.refund.condAsk', 'pair.refund.condBid', 'pair.refund.ifdAsk', 'pair.refund.ifdBid']));
  });

  it('a refund that also pays another key is refused', () => {
    const b = kob.build(goldenRequest('refund.ask.idle90d.keeperChange', MAKER.pk) as never);
    const s = frame(payOther(b, b.fee.changeOutput!));
    expect(s.problemCodes).toEqual(['frame-shape']);
    expect(s.lines.find((l) => l.label === REFUSED)!.value).toMatch(UNSIGNED_REFUSAL);
  });
});

describe('an input claimed as a UTXO of the wallet\'s signed order, or as its own holding, cannot pay another key', () => {
  it('the strays of a cancelled order are not admitted, whether they come back to the wallet or not', () => {
    // whatever those inputs really are (another resting order of the wallet, its custody, its bid),
    // the frame cannot tell from bound data (signer/frame-stray-claim.test.ts)
    const honest = kob.build(goldenRequest('cancel.ask.sweepStray', MAKER.pk) as never);
    const s0 = frame(honest);
    expect(s0.decoded!.blocking).toEqual([]);
    const strays = s0.decoded!.inputs.filter((x) => !x.willSign && x.token?.escrowOf && x.token.amount < 10_000n);
    expect(strays.length).toBeGreaterThan(0);
    expectRefused(honest, UNSIGNED_REFUSAL);
    const amount = strays.reduce((a, x) => a + x.token!.amount, 0n);
    expect(frame(strayInto(honest, amount, OTHER.pk, 0)).problemCodes).toContain('frame-shape');
  });

  it('the wallet\'s order and its custody claimed as its own KCC-20 tokens count as the wallet\'s spend, and are refused unsigned', () => {
    const b = reorder(loneOwnAskToOther(), [1, 0, 2]);
    for (const [i, kind] of [[0, 'tokenLeader'], [1, 'tokenDelegator']] as const) {
      const st = tokenState(i === 0 ? Y - 1n : 1n, MAKER.pk, 0);
      const p = b.plans[i] as Leader;
      b.plans[i] = (kind === 'tokenLeader' ? { ...p, state: st, witness: { kind: 'p2pk' } } : { kind, template: 'KCC20Ref', state: st, witness: { kind: 'p2pk' } }) as SigPlan;
      b.tx.inputs[i]!.utxo = { ...b.tx.inputs[i]!.utxo, scriptPublicKey: kob.tokenScriptPublicKey('KCC20Ref', st), covenantId: TOKEN.covenantId };
    }
    const s = frame(b);
    // counted as the wallet's: the token line shows the loss of Y, and the screen names the key
    expect(s.decoded!.net.tokens[0]).toMatchObject({ fromWallet: Y, walletDelta: -Y, toOthers: Y });
    expect(s.lines.some((l) => /to other keys/.test(l.label))).toBe(true);
    // a KCC-20 token of the wallet's key needs its signature: unsigned, it is not admitted
    expectRefused(b, UNSIGNED_REFUSAL);
    // the real previous transactions of the two inputs show the order and its custody
    expectFactsRefused(b, reorder(loneOwnAskToOther(), [1, 0, 2]));
  });
});

/**
 * The frame refuses `claimed0` when the app gives the REAL previous transactions of its swapped
 * outpoints (signer/input-facts.ts): the facts of the first swapped input differ from the claim.
 * The claimed transaction's signatures still hold in the real one with the outpoints moved.
 */
function expectFactsRefused(claimed0: BuiltTx, real0: BuiltTx, onChain?: (claimed: BuiltTx, real: BuiltTx) => void): void {
  const { claimed, real, prevTxs, swapped } = withRealPrevTxs(kob, claimed0, real0);
  if (onChain) onChain(claimed, real);
  const s = summarize(kob, claimed, MAKER.pk, [], undefined, undefined, { txs: prevTxs });
  expect(s.problemCodes).toContain('frame-prev-tx');
  expect(s.problemCodes).not.toContain('frame-shape');
  const line = s.lines.find((l) => l.label === 'This signer does not sign this transaction')!.value;
  expect(line).toMatch(new RegExp(`^Input ${swapped[0]}: the app claims (\\S+ KAS|the script|the covenant id) `));
}

describe('with the real previous transactions of the relabelled outpoints, the frame refuses on their facts', () => {
  it('the wallet\'s own ask and its custody claimed as tokens of the token\'s own id, in a send', () => {
    const real = moreFee(reorder(loneOwnAskToOther(), [1, 0, 2]), 10_000_000n);
    expectFactsRefused(asTokenOwnId(real, 1, 0, 1n), real, (c, r) => expect(() => signAndValidate(r)).not.toThrow());
  });

  it('the same next to a new order of the wallet', () => {
    const send = moreFee(reorder(loneOwnAskToOther(), [1, 0, 2]), 10_000_000n);
    expectFactsRefused(withPlacement(asTokenOwnId(send, 1, 0, 1n)), withPlacement(send));
  });

  it('the same next to a full fill of another key\'s curve ask', () => {
    const req = takeRequest('take.ask.partial');
    req.legs = [takeRequest('take.curve.close').legs[0], ownAskLeg()];
    const real = moreFee(reorder(strayInto(kob.build(req), Y, OTHER.pk, 0), [0, 2, 3, 1, 4]), 10_000_000n, 1);
    expectFactsRefused(asTokenOwnId(real, 3, 2, 1n), real);
  });

  it('the wallet\'s own ask claimed as an order of another key', () => {
    const { b, o } = ownAskIntoAsk();
    const claimed = claimMaker(b, o, OTHER.pk);
    expectFactsRefused(claimed, claimMaker(claimed, o, MAKER.pk));
  });
});
