// The frame admits an unsigned input next to an order the wallet signs only as one of that order's
// holdings (its custodies and its bought-custody, of exactly the state the order names), never as a
// stray, and never with a token amount of zero (signer/shapes.ts `unsignedNotAdmitted`).
//
// Of an unsigned input SIGHASH_ALL binds only the outpoint: not the script, not the KAS amount. The
// fee the frame shows is the claimed inputs less the outputs. `KobBid.fill` needs no signature and
// pins the delivery and the refund of the remainder, not the price it pays for the tokens. So an app
// can put the wallet's own resting bid B at an outpoint it calls a zero-unit stray of the order the
// wallet cancels: on chain B is filled with that order's custody on its way back to the wallet, and
// B's price is fee. The screen is that of an honest cancel. The engine test of the same spend is
// `crates/kob-tests/tests/audit/stray_claim_burns_bid.rs`.
//
// A KRON custody of an order that continues, claimed as the wallet's own unit (authorised by the
// presence of the wallet's coin), is not netted against that order's custody (kob/decode.ts
// `outputSideHoldings`): on chain the order's input authorises its custody with no signature.
import { describe, expect, it } from 'vitest';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import { buildUnlock, creatorLock } from '../kob/creator-lock';
import { KCC20_SCHEME_P2SH } from '../kob/token-state';
import type { BuiltTx, KronState, OrderState, SigPlan } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { MAKER, TOKEN, golden, goldenRequest, keyUtxo, placeGolden, tokenState, tokenUtxo } from '../testing/chain-fixtures';
import { claim } from '../testing/claim-fixtures';
import { frameShape, unsignedNotAdmitted } from './shapes';
import { summarize } from './summary';
import { withPrevTxs, withRealPrevTxs } from '../testing/prev-tx-fixtures';

const kob = loadKobNode();
const sdk = loadKaspaSdkNode();
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
/**
 * The frame on `b` with previous transactions that show exactly the entries it claims. For an
 * honest request that is the chain. For a relabelled outpoint it is the claim, which the shape and
 * decoder rules still refuse.
 */
const frame = (b: BuiltTx) => {
  const bound = withPrevTxs(kob, b);
  return summarize(kob, bound.built, MAKER.pk, [], undefined, undefined, { txs: bound.prevTxs });
};
const REFUSED = 'This signer does not sign this transaction';
const UNSIGNED_REFUSAL = /^Input \d+ is spent without your signature, .*this action needs a wallet extension \(KasWare or Kaspire\)\.$/;
/** The KAS the app claims for the stray, and what the claimed fee adds for the extra input. */
const V = 20_000_000n;
const EXTRA_FEE = 1_000_000n;
/** The wallet's resting bid B: its covenant id and the units that end it. */
const B_COV = 'b2'.repeat(32);
const Y = 10_000n;
type Entry = Extract<SigPlan, { kind: 'entry' }>;
type Kron = Extract<SigPlan, { kind: 'kronToken' }>;

/** Signs `b` as the frame does and runs the script engine on it. Throws when consensus refuses it. */
function signAndValidate(b: BuiltTx): void {
  signClaimedRunReal(b, b);
}

/**
 * Signs `claimed` as the frame does (the SDK computes each digest from the transaction itself)
 * and runs the script engine on `real` with those signatures.
 */
function signClaimedRunReal(claimed: BuiltTx, real: BuiltTx): void {
  const tx = sdk.Transaction.deserializeFromSafeJSON(JSON.stringify(claimed.tx));
  const key = new sdk.PrivateKey(MAKER.sk);
  const sigs = claimed.sign.map((r) => ({ inputIndex: r.inputIndex, signature: sdk.createInputSignature(tx, r.inputIndex, key, sdk.SighashType.All).slice(2) }));
  kob.validate(kob.finalize({ ...real, sign: [] }, sigs, { tightenBudgets: false }));
}

/**
 * The frame refuses `b` for an unsigned input (`at` when given), with nothing but its shape
 * unless `also` names the decoder's codes that come with it.
 */
function expectRefused(b: BuiltTx, at: number | null, also: string[] = []): void {
  const s = frame(b);
  expect(s.problemCodes).toEqual([...also, 'frame-shape']);
  expect(s.lines.find((l) => l.label === REFUSED)!.value).toMatch(UNSIGNED_REFUSAL);
  const k = unsignedNotAdmitted(s.decoded!, b, kob, MAKER.pk);
  expect(k).not.toBeNull();
  if (at !== null) expect(k!.index).toBe(at);
}

/** The wallet's bid B: the golden bid of the token, mode 0, GTC, funded for exactly Y. */
function bidB(): OrderState {
  const st = clone(goldenRequest<Record<string, any>>('cancel.bid', MAKER.pk).order.state) as OrderState;
  return st;
}
/** B's escrow: the price of Y at B's rate and one delivery carrier. */
function escrowB(): bigint {
  const s = bidB().state as unknown as Record<string, string>;
  const used = (Y * (BigInt(s.price!) + BigInt(s.tip!)) + BigInt(s.scale!) - 1n) / BigInt(s.scale!);
  return used + BigInt(s.deliveryCarrier!);
}

/** `b` with its change raised by V less EXTRA_FEE: the claimed fee of one more small input. */
function payV(b: BuiltTx): void {
  const c = b.fee.changeOutput === null || b.fee.changeOutput === undefined ? undefined : b.tx.outputs[b.fee.changeOutput];
  if (!c) {
    // no change output: one more, to the wallet's key
    b.tx.outputs.push({ value: (V - EXTRA_FEE).toString(), scriptPublicKey: `000020${MAKER.pk}ac`, covenant: null } as never);
    b.fee.changeOutput = b.tx.outputs.length - 1;
    b.fee.fee = (BigInt(b.fee.fee) + EXTRA_FEE).toString();
    return;
  }
  c.value = (BigInt(c.value) + V - EXTRA_FEE).toString();
  b.fee.fee = (BigInt(b.fee.fee) + EXTRA_FEE).toString();
}

/**
 * The cancel of the wallet's golden ask O (custody Y) reordered as C, X, O with the change first.
 * X is input 1, so output 1 is its delivery when X is B: the Y that C returns to the wallet.
 * `claimed` calls X a zero-unit stray of O worth V; in `real` it is B, filled with Y from input 0.
 */
function cancelWithBid(): { claimed: BuiltTx; real: BuiltTx } {
  const honest = kob.build(goldenRequest('cancel.ask', MAKER.pk) as never);
  expect(honest.roles.map((r) => r.split('@')[0]!.split('.').slice(0, 2).join('.'))).toEqual(['KobAsk.cancel', 'KCC20Ref.leader']);
  const oCov = honest.tx.inputs[0]!.utxo.covenantId!;
  const stray = tokenState(0n, oCov, 4);
  const claimed = clone(honest);
  const x = { ...clone(honest.tx.inputs[1]!), transactionId: '3b'.repeat(32), index: 3, computeBudget: 60 };
  x.utxo = { ...x.utxo, amount: V.toString(), scriptPublicKey: kob.tokenScriptPublicKey(TOKEN.program, stray), covenantId: TOKEN.covenantId };
  claimed.tx.inputs = [clone(honest.tx.inputs[1]!), x, clone(honest.tx.inputs[0]!)];
  claimed.plans = [clone(honest.plans[1]!), { kind: 'tokenDelegator', template: TOKEN.program, state: stray, witness: { kind: 'covenantId' } }, clone(honest.plans[0]!)];
  claimed.roles = [honest.roles[1]!, 'KCC20Ref.delegator.covid', honest.roles[0]!];
  claimed.sign = honest.sign.map((r) => ({ ...r, inputIndex: 2 }));
  const token = clone(honest.tx.outputs[0]!);
  token.covenant = { ...token.covenant!, authorizingInput: 0 };
  claimed.tx.outputs = [clone(honest.tx.outputs[1]!), token];
  claimed.fee.changeOutput = 0;
  payV(claimed);
  const real = clone(claimed);
  const b = bidB();
  real.tx.inputs[1]!.utxo = { ...real.tx.inputs[1]!.utxo, amount: escrowB().toString(), scriptPublicKey: kob.scriptPublicKey(b), covenantId: B_COV };
  const le = Array.from({ length: 8 }, (_, k) => Number((Y >> BigInt(8 * k)) & 0xffn).toString(16).padStart(2, '0')).join('');
  real.plans[1] = { kind: 'entry', template: 'KobBid', state: kob.encodeState(b), entry: 'fill', args: [{ kind: 'bytes', value: le }, { kind: 'int', value: '0' }, { kind: 'int', value: '0' }, { kind: 'int', value: '0' }, { kind: 'int', value: '0' }] } as Entry;
  real.roles[1] = 'KobBid.fill.close@KCC20Ref';
  return { claimed, real };
}

/**
 * `b` with an unsigned input added at its end: a zero-unit stray of the order at input `order`
 * worth V, in the order's token program. The change takes V less the extra fee.
 */
function withZeroStray(b0: BuiltTx, order: number): BuiltTx {
  const b = clone(b0);
  const cov = b.tx.inputs[order]!.utxo.covenantId!;
  const like = b.plans.findIndex((p) => p.kind === 'tokenLeader' || p.kind === 'tokenDelegator' || p.kind === 'kronToken');
  const base = like >= 0 ? b.tx.inputs[like]! : b.tx.inputs[0]!;
  const input = { ...clone(base), transactionId: '3b'.repeat(32), index: 3, signatureScript: '' };
  const kron = like >= 0 && b.plans[like]!.kind === 'kronToken';
  if (kron) {
    const p = clone(b.plans[like] as Kron);
    p.state = { owner: cov, id_type: 2, amount: '0', is_minter: 0 } as KronState;
    input.utxo = { ...input.utxo, amount: V.toString(), scriptPublicKey: kob.tokenScriptPublicKey(p.template, p.state), covenantId: b.tx.inputs[like]!.utxo.covenantId };
    b.plans.push(p);
    b.roles.push(`${p.template}.token.covid`);
  } else {
    const st = tokenState(0n, cov, 4);
    input.utxo = { ...input.utxo, amount: V.toString(), scriptPublicKey: kob.tokenScriptPublicKey(TOKEN.program, st), covenantId: TOKEN.covenantId };
    b.plans.push({ kind: 'tokenDelegator', template: TOKEN.program, state: st, witness: { kind: 'covenantId' } });
    b.roles.push('KCC20Ref.delegator.covid');
  }
  b.tx.inputs.push(input);
  payV(b);
  return b;
}

const orderAt = (b: BuiltTx) => b.plans.findIndex((p, i) => p.kind === 'entry' && b.sign.some((r) => r.inputIndex === i));

describe('the wallet\'s resting bid at an outpoint claimed as a zero-unit stray of the order it cancels is refused', () => {
  it('a cancel of an ask: valid in both worlds with one signature, B\'s price is fee, refused', () => {
    const { claimed, real } = cancelWithBid();
    // the frame's own engine run of the claimed transaction passes
    expect(() => signAndValidate(claimed)).not.toThrow();
    // and the signature it makes holds in the real one, where input 1 is B
    expect(() => signClaimedRunReal(claimed, real)).not.toThrow();
    const sum = (b: BuiltTx) => b.tx.inputs.reduce((a, i) => a + BigInt(i.utxo.amount), 0n) - b.tx.outputs.reduce((a, o) => a + BigInt(o.value), 0n);
    expect(sum(real) - sum(claimed)).toBe(escrowB() - V);
    const d = frame(claimed).decoded!;
    expect(d.blocking).toEqual([]);
    expect(d.kind).toBe('cancel');
    expect(d.inputs[1]).toMatchObject({ type: 'token', willSign: false, token: { amount: 0n } });
    expectRefused(claimed, 1);
  });

  it('the same stray with one unit is refused as well: a stray is the app\'s word', () => {
    const { claimed } = cancelWithBid();
    const b = clone(claimed);
    const p = b.plans[1] as Extract<SigPlan, { kind: 'tokenDelegator' }>;
    p.state = { ...p.state, amount: '1' };
    b.tx.inputs[1]!.utxo.scriptPublicKey = kob.tokenScriptPublicKey(p.template, p.state);
    // the unit has no output in this transaction: the decoder says so too
    expectRefused(b, 1, ['token-unbalanced']);
  });
});

describe('a zero-unit stray of the order next to every spend of the wallet\'s own order is refused', () => {
  const kcc20: [string, () => BuiltTx][] = [
    ['a cancel of an ask', () => kob.build(goldenRequest('cancel.ask', MAKER.pk) as never)],
    ['a cancel-replace topped up with the wallet\'s free tokens', () => kob.build(goldenRequest('cancelReplace.ask.topUp', MAKER.pk) as never)],
    ['a cancel of two orders (a position)', () => kob.build(goldenRequest('cancel.position.repeatSellFirst', MAKER.pk) as never)],
    ['an amend in place', () => kob.build(goldenRequest('amend.ask', MAKER.pk) as never)],
    ['a cancel-replace', () => kob.build(goldenRequest('cancelReplace.ask', MAKER.pk) as never)],
    ['a cancel of a KRON ask (the KRON bid twin)', () => kob.build(goldenRequest('kron.cancel.ask', MAKER.pk) as never)],
  ];
  for (const [name, make] of kcc20) {
    it(name, () => {
      const honest = make();
      const b = withZeroStray(honest, orderAt(honest));
      expect(frame(b).decoded!.blocking).toEqual([]);
      expectRefused(b, b.tx.inputs.length - 1);
    });
  }

  it('a sweep in place: refused at its first stray, the zero-unit one or a real one', () => {
    const snap = placeGolden(kob, 'create.ask').snapshots[0]!;
    const stray = { ...tokenUtxo(1n, snap.covenantId, 91, 20_000_000n, 4), covenantId: TOKEN.covenantId };
    const honest = kob.build({ action: 'sweepOrder', order: snap.order, strays: [stray], funding: [keyUtxo(MAKER.pk, 50n * 100_000_000n, 201)] } as never);
    expectRefused(honest, 1);
    const b = withZeroStray(honest, 0);
    expect(frame(b).decoded!.blocking).toEqual([]);
    expectRefused(b, 1);
  });

  it('a claim of bought tokens: the decoder\'s claim rule refuses any other input the bid owns', () => {
    const honest = claim('create.bid.acc').built;
    const s = frame(withZeroStray(honest, orderAt(honest)));
    expect(s.decoded!.blocking.map((x) => x.code)).toContain('claim-invalid');
    expect(s.problems).toBeGreaterThan(0);
  });

  it('an unlock, a zero-unit share of the lock', () => {
    const UNTIL = '1798761600000';
    const lock = creatorLock(kob, { until: UNTIL, key: MAKER.pk });
    const share = tokenUtxo(10_000n, lock.authority, 0xe1, 1_000_000_000n, KCC20_SCHEME_P2SH);
    const coin = { transactionId: 'c0'.repeat(32), index: 0, amount: '200000000', blockDaaScore: '500' };
    const honest = buildUnlock(kob, { token: { covenantId: TOKEN.covenantId, program: TOKEN.program }, lock: { until: UNTIL, key: MAKER.pk }, tokens: [share], coin, ownKeys: [MAKER.pk] });
    expect(frame(honest).problemCodes).toEqual([]);
    const b = clone(honest);
    const st = tokenState(0n, lock.authority, KCC20_SCHEME_P2SH);
    const at = b.tx.inputs.length;
    b.tx.inputs.push({ ...clone(b.tx.inputs[1]!), transactionId: '3b'.repeat(32), index: 3, utxo: { ...b.tx.inputs[1]!.utxo, amount: V.toString(), scriptPublicKey: kob.tokenScriptPublicKey(TOKEN.program, st) } });
    b.plans.push({ kind: 'tokenDelegator', template: TOKEN.program, state: st, witness: { kind: 'p2sh', value: 0 } });
    b.roles.push('KCC20Ref.delegator.p2sh');
    payV(b);
    expect(frame(b).decoded!.blocking).toEqual([]);
    expectRefused(b, at);
  });

  it('another resting order of the wallet and its custody, claimed as strays of the cancelled order', () => {
    // the golden sweep of one stray in a cancel: the stray's outpoint may be any UTXO of the wallet
    const b = kob.build(goldenRequest('cancel.ask.sweepStray', MAKER.pk) as never);
    const s = frame(b);
    expect(s.decoded!.blocking).toEqual([]);
    expectRefused(b, s.decoded!.inputs.find((x) => !x.willSign && x.token && x.token.amount < 10_000n)!.index);
  });
});

/**
 * The sweep in place of the wallet's KRON ask that moves its custody (10000 units, id type 2) to the
 * wallet. `real` lists the custody as it is; `claimed` calls it the wallet's own unit (id type 3,
 * authorised by the presence of the wallet's coin at input 2).
 */
function kronSweepMovingTheCustody(): { real: BuiltTx; claimed: BuiltTx } {
  const snap = placeGolden(kob, 'kron.create.ask').snapshots[0]!;
  const custody = snap.custody!;
  // the builder never sweeps the custody, so the sweep is built for a one-unit stray and made the custody's
  const one = { ...clone(custody), transactionId: '91'.repeat(32), index: 91, state: { ...(custody.state as KronState), amount: '1' } };
  const real = kob.build({ action: 'sweepOrder', order: snap.order, strays: [one], funding: [keyUtxo(MAKER.pk, 50n * 100_000_000n, 201)] } as never);
  expect(real.plans.map((p) => p.kind)).toEqual(['entry', 'kronToken', 'p2pk']);
  const k = real.plans[1] as Kron;
  k.state = clone(custody.state as KronState);
  k.nextStates = [{ ...k.nextStates[0]!, amount: k.state.amount }];
  Object.assign(real.tx.inputs[1]!, { transactionId: custody.transactionId, index: custody.index });
  real.tx.inputs[1]!.utxo = { ...real.tx.inputs[1]!.utxo, amount: custody.amount, scriptPublicKey: kob.tokenScriptPublicKey(k.template, k.state) };
  real.tx.outputs[1]!.scriptPublicKey = kob.tokenScriptPublicKey(k.template, k.nextStates[0]!);
  const claimed = clone(real);
  const p = claimed.plans[1] as Kron;
  p.state = { owner: MAKER.pk, id_type: 3, amount: '10000', is_minter: 0 } as KronState;
  p.witnesses = '02';
  claimed.tx.inputs[1]!.utxo.scriptPublicKey = kob.tokenScriptPublicKey(p.template, p.state);
  return { real, claimed };
}

describe('a KRON custody of an order that continues, claimed as the wallet\'s own unit, is refused', () => {
  it('a sweep in place: valid on chain with the signature made over the claimed one, refused by the decoder', () => {
    const { real, claimed } = kronSweepMovingTheCustody();
    expect(() => signClaimedRunReal(claimed, real)).not.toThrow();
    const s = frame(claimed);
    expect(s.decoded!.kind).toBe('sweep');
    expect(s.decoded!.blocking.map((x) => x.code)).toContain('sweep-custody-spent');
    expect(s.problems).toBeGreaterThan(0);
    // the shape admits the unit: the decoder's count is what refuses it
    expect(frameShape(s.decoded!, claimed, MAKER.pk, kob).ok).toBe(true);
  });

  it('an amend in place of the same order', () => {
    const { claimed: sweep } = kronSweepMovingTheCustody();
    const st = kob.decodeState((sweep.plans[0] as Entry).template, (sweep.plans[0] as Entry).state) as OrderState;
    const amended = clone(st);
    const terms = amended.state as unknown as Record<string, string>;
    terms.price = (BigInt(terms.price!) + 1_000_000n).toString();
    const b = clone(sweep);
    b.tx.outputs[0]!.scriptPublicKey = kob.scriptPublicKey(amended);
    b.tx.payload = kob.encodePayload([{ type: 'amend', output: 0, input: 0, family: 2, template: amended.kind, state: kob.encodeState(amended) }]);
    const s = frame(b);
    expect(s.decoded!.blocking.map((x) => x.code)).toContain('sweep-custody-spent');
    expect(s.problems).toBeGreaterThan(0);
  });
});

describe('the honest spends of the wallet\'s own orders still sign', () => {
  const names = ['cancel.ask', 'cancel.bid', 'cancel.condAsk', 'cancel.ifdAsk', 'cancel.curve', 'cancel.position.repeatBuyFirst', 'cancel.position.repeatSellFirst', 'cancelReplace.ask', 'cancelReplace.ask.topUp', 'cancelReplace.askToOco.partial', 'cancelReplace.bid', 'amend.ask', 'amend.ask.funded', 'amend.bid', 'amend.bid.funded', 'refund.ask.idle90d.keeperChange', 'kron.cancel.ask', 'kron.cancelReplace.ask', 'kron.amend.ask', 'kron.amend.ask.funded', 'kron.send.tokens', 'pair.cancel.ask', 'pair.cancel.ifdAsk', 'pair.refund.ifdAsk', 'pair.kcc20-kron.cancel.ask'];
  for (const n of names) {
    it(n, () => {
      const b = kob.build(goldenRequest(n, MAKER.pk) as never);
      expect(frame(b).problemCodes).toEqual([]);
    });
  }

  it('a claim of bought tokens, with a merge, and a claim that places and ends', () => {
    for (const c of [claim('create.bid.acc'), claim('create.bid.acc', { tokens: [tokenUtxo(300n, MAKER.pk, 150)] })]) expect(frame(c.built).problemCodes).toEqual([]);
  });

  it('every golden spend of the wallet\'s own orders with an unsigned input still signs, but the sweeps of strays', () => {
    const changed: string[] = [];
    for (const g of golden().transactions) {
      let b: BuiltTx;
      try {
        b = kob.build(goldenRequest(g.name, MAKER.pk) as never);
      } catch {
        continue;
      }
      if (!b.sign.some((r) => r.pubkey === MAKER.pk)) continue;
      const s = frame(b);
      const d = s.decoded!;
      if (!d.inputs.some((x) => !x.willSign) || d.blocking.length || d.kind === 'take' || d.kind === 'other') continue;
      // what the frame refuses for an unsigned input it does not admit
      if (UNSIGNED_REFUSAL.test(s.lines.find((l) => l.label === REFUSED)?.value ?? "")) changed.push(g.name);
    }
    expect(changed).toEqual(['cancel.ask.sweepStray', 'cancel.bid.sweepStray', 'kron.cancel.ask.sweepStray', 'kron.cancel.bid.sweepStray', 'pair.cancel.bid.sweepStrays']);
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

describe('with the real previous transaction of the swapped outpoint, the frame refuses on its facts', () => {
  it('the wallet\'s resting bid claimed as a zero-unit stray: its KAS is not the claimed', () => {
    const { claimed, real } = cancelWithBid();
    expectFactsRefused(claimed, real, (c, r) => expect(() => signClaimedRunReal(c, r)).not.toThrow());
  });

  it('a KRON custody of an order that continues, claimed as the wallet\'s own unit: its script is not the claimed', () => {
    const { claimed, real } = kronSweepMovingTheCustody();
    expectFactsRefused(claimed, real, (c, r) => expect(() => signClaimedRunReal(c, r)).not.toThrow());
  });
});
