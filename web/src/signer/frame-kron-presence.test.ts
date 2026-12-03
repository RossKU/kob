// The frame refuses an unsigned KRON token input that is not the wallet's own holding when a signed
// coin of the wallet's key is in the transaction (signer/shapes.ts `kronByPresence`).
//
// A KRON holding of the wallet (id_type 3, address presence) needs no signature of its own: any P2PK
// coin of the wallet's key authorises it on chain. Of an unsigned input SIGHASH_ALL binds only the
// outpoint. So an app can put the wallet's own KRON unit into a transaction under the claimed UTXO
// entry of another unit, such as an ask's custody or the custody of the wallet's own order.
//
// Each refusal test also runs the refused transaction as it would be on chain: the wallet's unit
// with its real UTXO entry, the signature script an app would submit, and the signatures the frame
// would have given. kob.validate runs it through the script engine. That is the proof that the
// refused transaction would have been valid.
import { describe, expect, it } from 'vitest';
import type { BuiltTx, KronState } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { golden, goldenRequest, keyUtxo, MAKER, OTHER, signAndValidate } from '../testing/chain-fixtures';
import { bytesToHex, signBuilt } from '../testing/local-signer';
import { blake2b } from '@noble/hashes/blake2.js';
import { decodeSigning } from '../kob/decode';
import { kronByPresence } from './shapes';
import { summarize } from './summary';
import { forgedPrevTxs, unsignedInputs, withPrevTxs, withRealPrevTxs } from '../testing/prev-tx-fixtures';
import { t } from '../i18n';

const kob = loadKobNode();
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
/** The golden vectors' maker and taker keys. */
const GOLDEN_MAKER = '1b84c5567b126440995d3ed5aaba0565d71e1834604819ff9c17f5e9d5dd078f';
const GOLDEN_TAKER = '462779ad4aad39514614751a71085f2f10e1c7a593e4e030efb5b8721ce55b0b';
const ORDER_COV = 'a1'.repeat(32);
const CUSTODY = { transactionId: '0b'.repeat(32), index: 11 };
const REFUSAL = /is a KRON token input that is not your own holding, next to a coin of your key\..*this action needs a wallet extension\.$/;
/** A KRON unit the wallet holds by address presence (the holder type of KronToken2433 and 2732). */
const held = (n: number, amount: string): { transactionId: string; index: number; state: KronState } => ({
  transactionId: n.toString(16).padStart(2, '0').repeat(32), index: n, state: { owner: MAKER.pk, id_type: 3, amount, is_minter: 0 } as KronState,
});
type Kron = { kind: 'kronToken'; template: 'KronToken2433' | 'KronToken2732'; state: KronState; witnesses: string; nextStates: KronState[] };
/**
 * The frame on `b` with previous transactions that show exactly the entries it claims. For an
 * honest request that is the chain. For a swapped outpoint it is the claim the frame could not tell
 * from the chain without them, and the shape rule still refuses it.
 */
const frame = (b: BuiltTx) => {
  const bound = withPrevTxs(kob, b);
  return summarize(kob, bound.built, MAKER.pk, [], undefined, undefined, { txs: bound.prevTxs });
};
/** The frame on the app's claim alone, with no previous transactions and none required. */
const onClaim = (b: BuiltTx) => summarize(kob, b, MAKER.pk, [], undefined, undefined, { required: false });
/**
 * The frame refuses `b` with previous transactions that show its claimed entries under its own
 * outpoints: their ids are not those outpoints' ids.
 */
function expectForgedRefused(b: BuiltTx): void {
  const s = summarize(kob, b, MAKER.pk, [], undefined, undefined, { txs: forgedPrevTxs(b) });
  expect(s.problemCodes).toContain('frame-prev-tx');
  expect(s.problemCodes).not.toContain('frame-shape');
  const line = s.lines.find((l) => l.label === 'This signer does not sign this transaction')!.value;
  expect(line).toMatch(new RegExp(`^Input ${unsignedInputs(b)[0]}: the previous transaction the app gives for it has the id `));
}
const kronAt = (b: BuiltTx) => b.plans.findIndex((p) => p.kind === 'kronToken');
const coinAt = (b: BuiltTx) => b.plans.findIndex((p) => p.kind === 'p2pk');
const orderAt = (b: BuiltTx) => b.plans.findIndex((p) => p.kind === 'entry');
/** A golden take with the ask's (or bid's) maker OTHER and the wallet as the taker. */
const takeRequest = (name: string) => JSON.parse(JSON.stringify(golden().transactions.find((t) => t.name === name)!.request).split(GOLDEN_MAKER).join(OTHER.pk).split(GOLDEN_TAKER).join(MAKER.pk));
const withOutpoint = (o: { transactionId: string; index: number }, at: { transactionId: string; index: number }) => Object.assign(o, { transactionId: at.transactionId, index: at.index });

/** The frame refuses `b` for its KRON input at `k`, with the shape's sentence. */
function expectRefused(b: BuiltTx, k: number): void {
  const s = frame(b);
  expect(s.problems).toBeGreaterThan(0);
  expect(s.problemCodes).toContain('frame-shape');
  const line = s.lines.find((l) => l.label === 'This signer does not sign this transaction')!;
  expect(line.value).toMatch(REFUSAL);
  expect(line.value).toContain(`Input ${k} `);
}

/** P2SH of the one-byte redeem script OP_TRUE: a covenant script that accepts any spend. */
const PERMISSIVE_SPK = `0000aa20${bytesToHex(blake2b(Uint8Array.of(0x51), { dkLen: 32 }))}87`;

/**
 * The transaction as it is on chain: the token input at `k` is the wallet's unit `h` (its real UTXO
 * script), and its signature script is the app's (the KRON witness byte names the wallet's P2PK
 * coin at `coin`). With `permissive`, the order input at that index is in truth the app's own
 * covenant (same covenant id, script OP_TRUE). Signed with the signatures the frame would give for
 * the claimed transaction, then run through the script engine (kob.validate: every input, the
 * covenant context, mass and fee). Throws when consensus refuses it.
 */
function realWorld(claimed: BuiltTx, k: number, h: ReturnType<typeof held>, coin: number, permissive?: number): void {
  const sigs = signBuilt(claimed, [MAKER.sk]);
  const r = clone(claimed);
  const plan = r.plans[k] as unknown as Kron;
  expect(plan.kind).toBe('kronToken');
  plan.state = clone(h.state);
  plan.witnesses = coin.toString(16).padStart(2, '0');
  r.tx.inputs[k]!.utxo = { ...r.tx.inputs[k]!.utxo, scriptPublicKey: kob.tokenScriptPublicKey(plan.template, h.state) };
  // finalize assembles the signature scripts. The budgets are the builder's, with no engine run.
  const signed = kob.finalize(r, sigs);
  if (permissive !== undefined) {
    const x = signed.tx.inputs[permissive]!;
    x.utxo = { ...x.utxo, scriptPublicKey: PERMISSIVE_SPK };
    x.signatureScript = '0151';
  }
  kob.validate(signed);
}

describe('a KRON buy from the book is refused: the ask custody it spends may be the wallet\'s own unit', () => {
  const H = held(0xd1, '10000');

  it('a partial take whose custody outpoint is the wallet\'s own unit is refused, and would have been valid on chain', () => {
    const honest = kob.build(takeRequest('kron.take.ask.partial'));
    // the same take with the custody's outpoint replaced by the wallet's unit, the claimed UTXO entry
    // kept (owner: the ask's covenant, id_type 2, 10000)
    const req = takeRequest('kron.take.ask.partial');
    withOutpoint(req.legs[0].custody, H);
    const b = kob.build(req);
    const k = kronAt(b);
    const coin = coinAt(b);
    expect(b.tx.inputs[k]).toMatchObject({ transactionId: H.transactionId, index: H.index });
    expect((b.plans[k] as unknown as Kron).state).toMatchObject({ owner: ORDER_COV, id_type: 2, amount: '10000' });
    expect(b.sign.map((r) => r.inputIndex)).toEqual([coin]);
    expectRefused(b, k);
    expectForgedRefused(b);
    // the honest take looks the same to the frame and is refused alike
    expectRefused(honest, kronAt(honest));
    expect(frame(b).lines).toEqual(frame(honest).lines);

    // the claimed transaction passes the frame's own finalize and validate
    expect(() => signAndValidate(kob, b, [MAKER.sk])).not.toThrow();
    // a genuine KobAskKron at the ask's outpoint refuses the swap (its settle checks its custody)
    const ask = orderAt(b);
    expect(() => realWorld(b, k, H, coin)).toThrow(new RegExp(`input ${ask}: VerifyError`));
    // with an app covenant that accepts anything, it is valid with the frame's signatures: the
    // wallet's unit is authorised by the presence of the wallet's signed KAS coin
    expect(() => realWorld(b, k, H, coin, ask)).not.toThrow();
    // controls: the engine runs the KRON program on that input
    expect(() => realWorld(b, k, { ...H, state: { ...H.state, owner: OTHER.pk } }, coin, ask)).toThrow(new RegExp(`input ${k}:`));
    expect(() => realWorld(b, k, H, ask, ask)).toThrow(new RegExp(`input ${k}:`));
    // on chain the wallet spends its 10000 units, gets 4000 back and 6000 go to the app's covenant
    const next = (b.plans[k] as unknown as Kron).nextStates;
    expect(next.filter((x) => x.owner === MAKER.pk && x.id_type === 3).map((x) => x.amount)).toEqual(['4000']);
    expect(next.filter((x) => x.owner === ORDER_COV && x.id_type === 2).map((x) => x.amount)).toEqual(['6000']);
  });

  it('a full take with the wallet\'s unit as the custody is refused, and would have been valid on chain', () => {
    const req = takeRequest('kron.take.ask.partial');
    withOutpoint(req.legs[0].custody, H);
    req.legs[0].amount = '10000';
    const b = kob.build(req);
    expectRefused(b, kronAt(b));
    expectForgedRefused(b);
    expect(() => realWorld(b, kronAt(b), H, coinAt(b), orderAt(b))).not.toThrow();
  });

  it('on the newer program (KronToken2732) the same take is refused, and would have been valid on chain', () => {
    const H2 = held(0xd3, '10000');
    const req = takeRequest('kron2732.take.ask.partial');
    withOutpoint(req.legs[0].custody, H2);
    const b = kob.build(req);
    const k = kronAt(b);
    expect((b.plans[k] as unknown as Kron).template).toBe('KronToken2732');
    expectRefused(b, k);
    expectForgedRefused(b);
    expect(() => realWorld(b, k, H2, coinAt(b), orderAt(b))).not.toThrow();
  });
});

describe('a KRON cancel paid from a coin of the key is refused: its custody input may be a stand-in unit of the wallet', () => {
  const request = (name: string, custody: { transactionId: string; index: number }) => {
    const req = goldenRequest<Record<string, any>>(name, MAKER.pk);
    req.funding = [keyUtxo(MAKER.pk, 2_000_000_000n, 201)];
    withOutpoint(req.custody, custody);
    return req;
  };
  for (const [name, n] of [['kron.cancel.ask', 0xd2], ['kron2732.cancel.ask', 0xd4]] as const) {
    it(`${name} with a fee coin and the wallet's unit as the custody is refused; on chain the real custody would be left behind`, () => {
      const H = held(n, '10000');
      const honest = kob.build(request(name, CUSTODY) as never);
      expectRefused(honest, kronAt(honest));
      const b = kob.build(request(name, H) as never);
      const k = kronAt(b);
      expect(b.tx.inputs[k]).toMatchObject({ transactionId: H.transactionId, index: H.index });
      expect(BigInt((b.plans[k] as unknown as Kron).state.amount)).toBe(10000n);
      expectRefused(b, k);
      expectForgedRefused(b);
      expect(frame(b).lines).toEqual(frame(honest).lines);
      expect(() => signAndValidate(kob, b, [MAKER.sk])).not.toThrow();
      // the genuine order's cancel entry accepts the swap: no other covenant is needed
      expect(() => realWorld(b, k, H, coinAt(b))).not.toThrow();
      // the order ends (no output is bound to its covenant) and its real custody is not spent
      expect(b.tx.outputs.some((o) => o.covenant?.covenantId === ORDER_COV)).toBe(false);
      expect(b.tx.inputs.some((i) => i.transactionId === CUSTODY.transactionId && i.index === CUSTODY.index)).toBe(false);
      expect((b.plans[k] as unknown as Kron).nextStates).toEqual([{ owner: MAKER.pk, id_type: 3, amount: '10000', is_minter: 0 }]);
    });
  }
});

describe('a KRON input the app calls the wallet\'s own holding is not refused: the frame counts it as spent by the wallet', () => {
  it('the ask custody of a take claimed as the wallet\'s own unit is shown as the wallet\'s spend, never as a gain', () => {
    const real = kob.build(takeRequest('kron.take.ask.partial'));
    const b = clone(real);
    const k = kronAt(b);
    const plan = b.plans[k] as unknown as Kron;
    plan.state = { owner: MAKER.pk, id_type: 3, amount: '10000', is_minter: 0 } as KronState;
    b.tx.inputs[k]!.utxo = { ...b.tx.inputs[k]!.utxo, scriptPublicKey: kob.tokenScriptPublicKey(plan.template, plan.state) };
    // on the claim alone
    const s = onClaim(b);
    expect(s.problemCodes).not.toContain('frame-prev-tx');
    expect(kronByPresence(s.decoded!, b, MAKER.pk)).toBeNull();
    // the wallet is shown spending 10000 and receiving 4000, a net of -6000: the take does not add up
    const tok = s.decoded!.net.tokens.find((x) => x.ref.covenantId === '70'.repeat(32))!;
    expect(tok.walletDelta).toBe(-6000n);
    expect(s.problems).toBeGreaterThan(0);
    // with the real previous transaction of the custody, its script is not the one claimed
    const facts = withRealPrevTxs(kob, b, real);
    expect(facts.swapped).toEqual([k]);
    const f = summarize(kob, facts.claimed, MAKER.pk, [], undefined, undefined, { txs: facts.prevTxs });
    expect(f.problemCodes).toContain('frame-prev-tx');
    expect(f.lines.find((l) => l.label === 'This signer does not sign this transaction')!.value).toBe(
      t('signer.prevTx.script', { input: k, claimed: b.tx.inputs[k]!.utxo.scriptPublicKey, fact: real.tx.inputs[k]!.utxo.scriptPublicKey }),
    );
  });
});

describe('a KRON program whose holders sign their own inputs is not concerned by the rule', () => {
  it('the same take read under KForgeToken1785 (holder type 0) is not caught by kronByPresence', () => {
    const b = kob.build(takeRequest('kron.take.ask.partial'));
    const s = decodeSigning({ kob, built: b, maker: MAKER.pk, registry: null });
    expect(kronByPresence(s, b, MAKER.pk)?.index).toBe(kronAt(b));
    const kforge = clone(b);
    (kforge.plans[kronAt(b)] as unknown as { template: string }).template = 'KForgeToken1785';
    expect(kronByPresence(s, kforge, MAKER.pk)).toBeNull();
  });
});

describe('the honest KRON flows the frame still signs', () => {
  const noProblem = (b: BuiltTx) => {
    const s = frame(b);
    expect(s.problemCodes).toEqual([]);
    expect(kronByPresence(s.decoded!, b, MAKER.pk)).toBeNull();
  };
  it('a sell into a bid: the wallet\'s own KRON units next to its coin', () => {
    const b = kob.build(takeRequest('kron.take.bid.partial'));
    expect(b.plans.some((p, i) => p.kind === 'kronToken' && !b.sign.some((r) => r.inputIndex === i))).toBe(true);
    noProblem(b);
  });
  for (const name of ['kron.send.tokens', 'kron.create.ask', 'kron2732.create.ask', 'kron.create.bid', 'kron.amend.ask', 'kron.amend.ask.funded', 'kron.cancel.ask', 'kron2732.cancel.ask', 'kron.cancelReplace.ask']) {
    it(name, () => noProblem(kob.build(goldenRequest(name, MAKER.pk) as never)));
  }
  // The pair cancels and refunds of a KRON leg, built as the app's cancel planner builds them first:
  // the fee from the orders' own KAS, no coin of the key. Those the wallet still signs pass the frame.
  // The others then need no signature of the wallet at all, so the frame is not asked.
  const pairs = golden().transactions.map((g) => g.name).filter((n) => /^pair\.(kron-kron|kron-kcc20|kcc20-kron)\.(cancel|refund)\./.test(n));
  it(`the ${pairs.length} KRON pair cancels and refunds, and a keeper-change refund, with no fee coin`, () => {
    const names = [...pairs, 'kron.refund.ask.idle90d.keeperChange'];
    const refused: string[] = [];
    const signed: string[] = [];
    const unsigned: string[] = [];
    for (const n of names) {
      const req = goldenRequest<Record<string, any>>(n, MAKER.pk);
      if (Array.isArray(req.funding)) req.funding = [];
      const b = kob.build(req as never);
      if (!b.sign.some((r) => r.pubkey === MAKER.pk)) {
        unsigned.push(n);
        continue;
      }
      signed.push(n);
      if (frame(b).problems) refused.push(n);
    }
    // a cancel that sweeps strays is refused for its strays (signer/frame-stray-claim.test.ts)
    expect(refused).toEqual(names.filter((n) => /sweepStrays$/.test(n)));
    expect(signed.length + unsigned.length).toBe(names.length);
    expect(signed.length).toBe(12);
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

/** `claimed` as the chain holds it: the wallet's unit `h` at `k`, and with `permissive` the app's covenant at that order input. */
function realBuilt(claimed: BuiltTx, k: number, h: ReturnType<typeof held>, permissive?: number): BuiltTx {
  const r = clone(claimed);
  const plan = r.plans[k] as unknown as Kron;
  r.tx.inputs[k]!.utxo = { ...r.tx.inputs[k]!.utxo, scriptPublicKey: kob.tokenScriptPublicKey(plan.template, h.state) };
  if (permissive !== undefined) r.tx.inputs[permissive]!.utxo = { ...r.tx.inputs[permissive]!.utxo, scriptPublicKey: PERMISSIVE_SPK };
  return r;
}

describe('with the real previous transaction of the wallet\'s unit, the frame refuses on its facts', () => {
  it('a KRON take whose custody outpoint is the wallet\'s own unit (and the ask the app\'s covenant)', () => {
    for (const [name, n] of [['kron.take.ask.partial', 0xd1], ['kron2732.take.ask.partial', 0xd3]] as const) {
      const H = held(n, '10000');
      const req = takeRequest(name);
      withOutpoint(req.legs[0].custody, H);
      const b = kob.build(req);
      expectFactsRefused(b, realBuilt(b, kronAt(b), H, orderAt(b)));
    }
  });

  it('a KRON cancel whose custody input is the wallet\'s own unit', () => {
    for (const [name, n] of [['kron.cancel.ask', 0xd2], ['kron2732.cancel.ask', 0xd4]] as const) {
      const H = held(n, '10000');
      const req = goldenRequest<Record<string, any>>(name, MAKER.pk);
      req.funding = [keyUtxo(MAKER.pk, 2_000_000_000n, 201)];
      withOutpoint(req.custody, H);
      const b = kob.build(req as never);
      expectFactsRefused(b, realBuilt(b, kronAt(b), H));
    }
  });
});
