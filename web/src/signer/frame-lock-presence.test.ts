// The frame signs the coin of a creator lock only in that lock's unlock (signer/shapes.ts
// `lockOutsideUnlock`).
//
// A token UTXO of owner scheme 0x03 needs no signature of its own: the KCC-20 programs authorise it
// when the transaction spends an input at `P2SH(owner)`. A manual creator lock's script checks only
// the time and the key's signature, so once the lock is open, the coin the wallet signs authorises
// the lock's tokens in any transaction. Of an unsigned input SIGHASH_ALL binds only the outpoint.
// So an app could put the lock's tokens in under the claimed UTXO entry of an ask's custody, or of
// the custody of the wallet's own order, next to the signed lock coin. The engine test of the same
// spend on chain is `crates/kob-tests/tests/kcc20/creator_lock_tests.rs`
// (`an_open_lock_coin_authorises_the_locked_utxo_in_a_take_shaped_spend`).
import { describe, expect, it } from 'vitest';
import { LOCK_COIN, buildUnlock, creatorLock } from '../kob/creator-lock';
import { KCC20_SCHEME_P2SH } from '../kob/token-state';
import type { BuiltTx, Kcc20State, SigPlan, TokenUtxo } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { golden, goldenRequest, keyUtxo, MAKER, OTHER, TOKEN, tokenUtxo } from '../testing/chain-fixtures';
import { kronByPresence, lockOutsideUnlock } from './shapes';
import { summarize } from './summary';
import { forgedPrevTxs, unsignedInputs, withPrevTxs, withRealPrevTxs } from '../testing/prev-tx-fixtures';

const kob = loadKobNode();
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
const GOLDEN_MAKER = '1b84c5567b126440995d3ed5aaba0565d71e1834604819ff9c17f5e9d5dd078f';
const GOLDEN_TAKER = '462779ad4aad39514614751a71085f2f10e1c7a593e4e030efb5b8721ce55b0b';
/** 2027-01-01T00:00:00Z: the lock is open at a lock time of `UNTIL`. */
const UNTIL = '1798761600000';
const LOCK = creatorLock(kob, { until: UNTIL, key: MAKER.pk });
/** The wallet's locked share: 10000 units held by the lock (the ask custody's amount). */
const SHARE = tokenUtxo(10_000n, LOCK.authority, 0xe1, 1_000_000_000n, KCC20_SCHEME_P2SH);
/** The lock's coin at its address. */
const COIN = { transactionId: 'c0'.repeat(32), index: 0, amount: LOCK_COIN.toString(), blockDaaScore: '500' };
const REFUSAL = /^It spends the coin of a creator lock in more than that lock's unlock \(see input \d+\)\..*this action needs a wallet extension\.$/;
const REFUSED = 'This signer does not sign this transaction';

/**
 * The frame on `b` with previous transactions that show exactly the entries it claims. For an
 * honest request that is the chain. For a swapped outpoint it is the claim the frame could not tell
 * from the chain without them, and the shape rule still refuses it.
 */
const frame = (b: BuiltTx) => {
  const bound = withPrevTxs(kob, b);
  return summarize(kob, bound.built, MAKER.pk, [], undefined, undefined, { txs: bound.prevTxs });
};
/**
 * The frame refuses `b` with previous transactions that show its claimed entries under its own
 * outpoints: their ids are not those outpoints' ids.
 */
function expectForgedRefused(b: BuiltTx): void {
  const s = summarize(kob, b, MAKER.pk, [], undefined, undefined, { txs: forgedPrevTxs(b) });
  expect(s.problemCodes).toContain('frame-prev-tx');
  expect(s.problemCodes).not.toContain('frame-shape');
  expect(s.lines.find((l) => l.label === REFUSED)!.value).toMatch(new RegExp(`^Input ${unsignedInputs(b)[0]}: the previous transaction the app gives for it has the id `));
}
const takeRequest = (name: string) => JSON.parse(JSON.stringify(golden().transactions.find((t) => t.name === name)!.request).split(GOLDEN_MAKER).join(OTHER.pk).split(GOLDEN_TAKER).join(MAKER.pk));
const withOutpoint = (o: { transactionId: string; index: number }, at: { transactionId: string; index: number }) => Object.assign(o, { transactionId: at.transactionId, index: at.index });
const custodyAt = (b: BuiltTx) => b.plans.findIndex((p) => p.kind === 'tokenLeader' || p.kind === 'tokenDelegator');

/**
 * `b` with the lock's coin added as a signed input of the wallet, the transaction's lock time the
 * lock's, and the coin's KAS added to the change. The sign request's digest is left blank: the
 * frame's verdict is reached before it signs, and the engine test shows the spend on chain.
 */
function withLockCoin(b: BuiltTx, terms = { until: UNTIL, key: MAKER.pk }): BuiltTx {
  const r = clone(b);
  const lock = creatorLock(kob, terms);
  const at = r.tx.inputs.length;
  r.tx.inputs.push({ ...clone(r.tx.inputs[0]!), transactionId: COIN.transactionId, index: at, sequence: '0', signatureScript: '', utxo: { ...r.tx.inputs[0]!.utxo, amount: COIN.amount, scriptPublicKey: lock.scriptPublicKey, covenantId: null } });
  r.plans.push({ kind: 'creatorLock', until: terms.until, key: terms.key });
  r.roles.push('creator-lock');
  r.sign.push({ inputIndex: at, pubkey: MAKER.pk, sighashType: 1, sighash: '00'.repeat(32), redeemScript: lock.script });
  r.tx.lockTime = terms.until;
  const change = r.fee.changeOutput!;
  r.tx.outputs[change]!.value = (BigInt(r.tx.outputs[change]!.value) + LOCK_COIN).toString();
  return r;
}

/** The frame refuses `b` for spending the lock's coin outside its unlock. */
function expectRefused(b: BuiltTx): void {
  const s = frame(b);
  expect(s.problemCodes).toContain('frame-shape');
  expect(s.lines.find((l) => l.label === REFUSED)!.value).toMatch(REFUSAL);
  expect(lockOutsideUnlock(s.decoded!, b, MAKER.pk, kob)).not.toBeNull();
}

describe('a KCC-20 buy whose ask custody is the wallet\'s locked share, next to the open lock\'s coin, is refused', () => {
  it('a partial take: the frame shows an honest take, and refuses it', () => {
    const req = takeRequest('take.ask.partial');
    withOutpoint(req.legs[0].custody, SHARE);
    const b = withLockCoin(kob.build(req));
    const k = custodyAt(b);
    expect(b.tx.inputs[k]).toMatchObject({ transactionId: SHARE.transactionId, index: SHARE.index });
    // the claimed entry is the ask's custody: scheme 4, owned by the ask, the share's 10000 units
    expect((b.plans[k] as Extract<SigPlan, { kind: 'tokenLeader' }>).state).toMatchObject({ owner: 'a1'.repeat(32), owner_scheme: 4, amount: '10000' });
    const s = frame(b);
    // the decoder reads an honest take: the wallet gets the 4000 it pays for, and the coin is its own
    expect(s.decoded!.blocking).toEqual([]);
    expect(s.decoded!.take?.amount).toBe(4000n);
    expect(s.decoded!.inputs[b.tx.inputs.length - 1]).toMatchObject({ type: 'kas', ownedBy: 'maker', willSign: true });
    expect(kronByPresence(s.decoded!, b, MAKER.pk)).toBeNull();
    expect(s.problemCodes).toEqual(['frame-shape']);
    expectRefused(b);
    expectForgedRefused(b);
  });

  it('a full take of the share is refused', () => {
    const req = takeRequest('take.ask.partial');
    withOutpoint(req.legs[0].custody, SHARE);
    req.legs[0].amount = '10000';
    const b = withLockCoin(kob.build(req));
    expectRefused(b);
    expectForgedRefused(b);
  });
});

describe('a KCC-20 cancel whose custody input is the wallet\'s locked share, with the lock\'s coin as the fee coin, is refused', () => {
  it('cancel.ask: on chain the real custody would be left behind', () => {
    const req = goldenRequest<Record<string, any>>('cancel.ask', MAKER.pk);
    withOutpoint(req.custody, SHARE);
    req.funding = [keyUtxo(MAKER.pk, 2_000_000_000n, 201)];
    const b = withLockCoin(kob.build(req as never));
    const s = frame(b);
    expect(s.decoded!.blocking).toEqual([]);
    expect(s.problemCodes).toEqual(['frame-shape']);
    expectRefused(b);
    expectForgedRefused(b);
  });
});

describe('the unlocks the app and the CLI build still sign', () => {
  const two = [SHARE, tokenUtxo(2_500n, LOCK.authority, 0xe2, 1_000_000_000n, KCC20_SCHEME_P2SH)];
  const unlock = (extra: Partial<Parameters<typeof buildUnlock>[1]> = {}) => buildUnlock(kob, { token: { covenantId: TOKEN.covenantId, program: TOKEN.program }, lock: { until: UNTIL, key: MAKER.pk }, tokens: [SHARE], coin: COIN, ownKeys: [MAKER.pk], ...extra });
  const shapes: [string, BuiltTx][] = [
    ['one locked UTXO, the fee from the coin (Portfolio "Unlock")', unlock()],
    ['two locked UTXOs', unlock({ tokens: two })],
    ['a funding coin of the key next to the lock\'s coin (the CLI with --funding)', unlock({ coin: { ...COIN, amount: '1000' }, funding: [keyUtxo(MAKER.pk, 2_000_000_000n, 201)] })],
  ];
  for (const [name, b] of shapes) {
    it(name, () => {
      expect(b.plans[0]).toEqual({ kind: 'creatorLock', until: UNTIL, key: MAKER.pk });
      const s = frame(b);
      expect(s.problemCodes).toEqual([]);
      expect(s.decoded!.kind).toBe('unlock');
      expect(lockOutsideUnlock(s.decoded!, b, MAKER.pk, kob)).toBeNull();
    });
  }
  it('a transaction with no lock coin is not concerned', () => {
    const b = kob.build(goldenRequest('cancel.ask', MAKER.pk) as never);
    const s = frame(b);
    expect(lockOutsideUnlock(s.decoded!, b, MAKER.pk, kob)).toBeNull();
  });
});

describe('an unlock with anything else is refused', () => {
  const base = () => buildUnlock(kob, { token: { covenantId: TOKEN.covenantId, program: TOKEN.program }, lock: { until: UNTIL, key: MAKER.pk }, tokens: [SHARE, tokenUtxo(2_500n, LOCK.authority, 0xe2, 1_000_000_000n, KCC20_SCHEME_P2SH)], coin: COIN, ownKeys: [MAKER.pk] });

  it('an unsigned token input the lock does not hold, claimed as an order\'s custody', () => {
    const b = clone(base());
    const plan = b.plans[2] as Extract<SigPlan, { kind: 'tokenDelegator' }>;
    expect(plan.kind).toBe('tokenDelegator');
    plan.state = { ...plan.state, owner: 'a1'.repeat(32), owner_scheme: 4 } as Kcc20State;
    plan.witness = { kind: 'covenantId' };
    b.tx.inputs[2]!.utxo = { ...b.tx.inputs[2]!.utxo, scriptPublicKey: kob.tokenScriptPublicKey(plan.template, plan.state) };
    const s = frame(b);
    expect(lockOutsideUnlock(s.decoded!, b, MAKER.pk, kob)?.index).toBe(2);
    expectRefused(b);
    expectFactsRefused(b, base());
  });

  it('the lock\'s coin called a P2PK coin: the decoder matches the script and blocks, and the locked tokens are no longer the wallet\'s', () => {
    const b = clone(base());
    b.plans[0] = { kind: 'p2pk', pubkey: MAKER.pk };
    const s = frame(b);
    expect(s.decoded!.blocking.map((x) => x.code)).toEqual(expect.arrayContaining(['input-script-mismatch', 'unlock-invalid']));
    expect(s.decoded!.inputs[1]!.ownedBy).toBe('other');
    expect(s.problems).toBeGreaterThan(0);
    // with the claimed script a P2PK one as well, the decoder still finds no lock for the tokens,
    // and the wallet's signature would commit to the P2PK script, which the real coin does not have
    b.tx.inputs[0]!.utxo = { ...b.tx.inputs[0]!.utxo, scriptPublicKey: `20${MAKER.pk}ac` };
    const p = frame(b);
    expect(p.decoded!.blocking.map((x) => x.code)).toContain('unlock-invalid');
    expect(p.problems).toBeGreaterThan(0);
  });

  it('a second lock coin of the same key', () => {
    const later = String(BigInt(UNTIL) - 1000n);
    const b = withLockCoin(base(), { until: later, key: MAKER.pk });
    b.tx.lockTime = UNTIL;
    const s = frame(b);
    expect(lockOutsideUnlock(s.decoded!, b, MAKER.pk, kob)?.index).toBe(b.tx.inputs.length - 1);
    expectRefused(b);
  });

  it('a share of another lock of the same key: the decoder finds no lock that holds it', () => {
    const b = clone(base());
    const other = creatorLock(kob, { until: String(BigInt(UNTIL) - 1000n), key: MAKER.pk });
    const plan = b.plans[2] as Extract<SigPlan, { kind: 'tokenDelegator' }>;
    plan.state = { ...plan.state, owner: other.authority };
    b.tx.inputs[2]!.utxo = { ...b.tx.inputs[2]!.utxo, scriptPublicKey: kob.tokenScriptPublicKey(plan.template, plan.state) };
    const s = frame(b);
    expect(s.decoded!.blocking.map((x) => x.code)).toContain('unlock-invalid');
    expect(lockOutsideUnlock(s.decoded!, b, MAKER.pk, kob)?.index).toBe(2);
    expect(s.problems).toBeGreaterThan(0);
    expectFactsRefused(b, base());
  });

  it('a payment from a coin of the key and a new order next to the lock\'s coin', () => {
    // a placement: the golden ask created from the wallet's coins and tokens, with the lock's coin
    const b = withLockCoin(kob.build(goldenRequest('create.ask', MAKER.pk) as never));
    expectRefused(b);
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

/** `b` as the chain holds it: the wallet's locked share at `k`. */
function realShare(b: BuiltTx, k: number): BuiltTx {
  const r = clone(b);
  r.tx.inputs[k]!.utxo = { ...r.tx.inputs[k]!.utxo, amount: SHARE.amount, scriptPublicKey: kob.tokenScriptPublicKey(TOKEN.program, SHARE.state), covenantId: SHARE.covenantId ?? null };
  return r;
}

describe('with the real previous transaction of the locked share, the frame refuses on its facts', () => {
  it('a KCC-20 take whose ask custody is the share, partial and full', () => {
    for (const amount of [null, '10000']) {
      const req = takeRequest('take.ask.partial');
      withOutpoint(req.legs[0].custody, SHARE);
      if (amount) req.legs[0].amount = amount;
      const b = withLockCoin(kob.build(req));
      expectFactsRefused(b, realShare(b, custodyAt(b)));
    }
  });

  it('a KCC-20 cancel whose custody input is the share', () => {
    const req = goldenRequest<Record<string, any>>('cancel.ask', MAKER.pk);
    withOutpoint(req.custody, SHARE);
    req.funding = [keyUtxo(MAKER.pk, 2_000_000_000n, 201)];
    const b = withLockCoin(kob.build(req as never));
    expectFactsRefused(b, realShare(b, custodyAt(b)));
  });
});
