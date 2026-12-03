// The frame counts what the wallet's own mode-1 bid has bought as held by the bid when the bid
// continues (kob/decode.ts `outputSideHoldings`), unless the spend is a claim of it.
//
// A sweep or an amend continues the bid under the same script, so it keeps `bought`, and every
// fill and the refund of the bid then need a UTXO of exactly `bought` units owned by the bid.
// KobBid.cancel checks only the maker's signature, and KCC-20 owner scheme 0x04 asks only that the
// bid's input be in the transaction. Of an input the wallet does not sign, its signature binds
// only the outpoint. So an app can list the real bought-custody as a stray of another amount and
// make up the difference with a second UTXO owned by the bid: the frame sees no input of exactly
// `bought`, and the chain moves the custody to the wallet. The bid lives on with nothing to fill
// or refund from. The engine test of the same spend is
// `crates/kob-tests/tests/audit/bid_custody_swept.rs`.
import { describe, expect, it } from 'vitest';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import { boughtOf, decodeSigning } from '../kob/decode';
import type { BuiltTx, Kcc20State, OrderState, TokenUtxo } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { MAKER, keyUtxo, nodeFactsOf, strayFor, tokenUtxo } from '../testing/chain-fixtures';
import { BOUGHT, askOf, holding } from '../testing/claim-fixtures';
import { frameShape } from './shapes';
import { summarize } from './summary';
import { claimWithPrevTxs, withPrevTxs, withRealPrevTxs } from '../testing/prev-tx-fixtures';

const kob = loadKobNode();
const sdk = loadKaspaSdkNode();
const KAS = 100_000_000n;
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
/** The frame on a request that is honest about its inputs, given their previous transactions. */
const frame = (b: BuiltTx) => {
  const { built, prevTxs } = withPrevTxs(kob, b);
  return summarize(kob, built, MAKER.pk, [], undefined, undefined, { txs: prevTxs });
};
/**
 * The frame on the app's claim alone, with no previous transactions and none required: the
 * decoder's and the shapes' rules, which stay a backstop behind the previous-transaction check.
 */
const onClaim = (b: BuiltTx) => summarize(kob, b, MAKER.pk, [], undefined, undefined, { required: false });
const codes = (xs: { code: string }[]) => xs.map((x) => x.code);
type Entry = Extract<BuiltTx['plans'][number], { kind: 'entry' }>;
type TokenPlan = Extract<BuiltTx['plans'][number], { kind: 'tokenLeader' | 'tokenDelegator' }>;
/** The second UTXO owned by the bid: what an attacker sends to its id. */
const S = 5n;

/** A UTXO of `amount` of the bid's token owned by the bid (scheme 0x04, no borrowing). */
function ownedByBid(snap: ReturnType<typeof holding>['snap'], amount: bigint, n: number): TokenUtxo {
  const b = boughtOf(snap.order.state)!;
  const u = strayFor(snap, amount, n, 20_000_000n);
  u.covenantId = b.token;
  (u.state as Kcc20State).extension_commitment = b.ext;
  return u;
}

/** `b` with its order input 0 and continuation output 0 under the state `st`. */
function asOrder(b0: BuiltTx, st: OrderState): BuiltTx {
  const b = clone(b0);
  (b.plans[0] as Entry).state = kob.encodeState(st);
  b.tx.inputs[0]!.utxo.scriptPublicKey = kob.scriptPublicKey(st);
  b.tx.outputs[0]!.scriptPublicKey = b.tx.inputs[0]!.utxo.scriptPublicKey;
  return b;
}

/** `b` with the claimed state of its token input of `amount` units saying `claimed`. */
function claimAmount(b: BuiltTx, amount: bigint, claimed: bigint): void {
  const k = b.plans.findIndex((p) => (p.kind === 'tokenLeader' || p.kind === 'tokenDelegator') && BigInt(p.state.amount) === amount);
  expect(k).toBeGreaterThan(0);
  const p = b.plans[k] as TokenPlan;
  p.state = { ...p.state, amount: claimed.toString() };
  b.tx.inputs[k]!.utxo.scriptPublicKey = kob.tokenScriptPublicKey(p.template, p.state);
}

/**
 * The maker's sweep of its bid in place with the real bought-custody (BOUGHT) and a stray of S,
 * both to the wallet. `real` is the transaction as the chain sees it, `claimed` as the app
 * describes it: the custody as a stray of BOUGHT + 1 and the stray as S - 1.
 */
function sweepMovingTheCustody(): { real: BuiltTx; claimed: BuiltTx } {
  const { snap, custody } = holding('create.bid.acc');
  // the builder never sweeps the bought-custody, so the sweep is built for the same bid in mode 0
  const mode0 = clone(snap.order);
  Object.assign(mode0.state.state, { mode: '0', bought: '0' });
  const built = kob.build({ action: 'sweepOrder', order: mode0, strays: [custody, ownedByBid(snap, S, 91)], funding: [keyUtxo(MAKER.pk, 50n * KAS, 201)] } as never);
  const real = asOrder(built, snap.order.state);
  const claimed = clone(real);
  claimAmount(claimed, BOUGHT, BOUGHT + 1n);
  claimAmount(claimed, S, S - 1n);
  return { real, claimed };
}

/**
 * The same spend as an in-place amend of the bid to a lower price: an AMEND record names the
 * continuation, whose `bought` is the bid's.
 */
function amendMovingTheCustody(): { real: BuiltTx; claimed: BuiltTx } {
  const { real: sweep } = sweepMovingTheCustody();
  const st = kob.decodeState((sweep.plans[0] as Entry).template, (sweep.plans[0] as Entry).state) as OrderState;
  const amended = clone(st);
  const price = amended.state as unknown as Record<string, string>;
  price.price = (BigInt(price.price!) - 1_000_000n).toString();
  const real = clone(sweep);
  real.tx.outputs[0]!.scriptPublicKey = kob.scriptPublicKey(amended);
  real.tx.payload = kob.encodePayload([{ type: 'amend', output: 0, input: 0, family: 1, template: amended.kind, state: kob.encodeState(amended) }]);
  // the longer payload's mass is paid from the change
  const extraFee = 1_000_000n;
  const change = real.tx.outputs[real.fee.changeOutput!]!;
  change.value = (BigInt(change.value) - extraFee).toString();
  real.fee.fee = (BigInt(real.fee.fee) + extraFee).toString();
  const claimed = clone(real);
  claimAmount(claimed, BOUGHT, BOUGHT + 1n);
  claimAmount(claimed, S, S - 1n);
  return { real, claimed };
}

/**
 * The sweep with less than BOUGHT reaching the wallet: BOUGHT - 1 of the custody goes to the
 * wallet, the rest with the stray to a new UTXO owned by the bid (S + 1, not the custody's state).
 */
function sweepLeavingPartAtTheBid(): { real: BuiltTx; claimed: BuiltTx } {
  const { real: sweep } = sweepMovingTheCustody();
  const real = clone(sweep);
  const at = real.plans.findIndex((p) => p.kind === 'tokenLeader');
  const leader = real.plans[at] as Extract<BuiltTx['plans'][number], { kind: 'tokenLeader' }>;
  const k = leader.nextStates.findIndex((st) => st.owner === MAKER.pk);
  const outs = real.tx.outputs.map((u, j) => (u.covenant?.authorizingInput === at ? j : -1)).filter((j) => j >= 0);
  const to = outs[k]!;
  const bidId = real.tx.inputs[0]!.utxo.covenantId!;
  const toWallet = leader.nextStates[k] as Kcc20State;
  leader.nextStates[k] = { ...toWallet, amount: (BOUGHT - 1n).toString() };
  const atBid: Kcc20State = { ...toWallet, amount: (S + 1n).toString(), owner: bidId, owner_scheme: 4 };
  leader.nextStates.splice(k + 1, 0, atBid);
  real.tx.inputs[at]!.computeBudget += 2;
  const out = real.tx.outputs[to]!;
  out.scriptPublicKey = kob.tokenScriptPublicKey(leader.template, leader.nextStates[k]!);
  const carrier = 20_000_000n;
  const extraFee = 10_000_000n;
  real.tx.outputs.splice(to + 1, 0, { ...clone(out), value: carrier.toString(), scriptPublicKey: kob.tokenScriptPublicKey(leader.template, atBid) });
  const change = real.fee.changeOutput! + (real.fee.changeOutput! > to ? 1 : 0);
  real.fee.changeOutput = change;
  real.tx.outputs[change]!.value = (BigInt(real.tx.outputs[change]!.value) - carrier - extraFee).toString();
  real.fee.fee = (BigInt(real.fee.fee) + extraFee).toString();
  const claimed = clone(real);
  claimAmount(claimed, BOUGHT, BOUGHT + 1n);
  claimAmount(claimed, S, S - 1n);
  return { real, claimed };
}

/**
 * Signs `claimed` as the frame does (the SDK computes each digest from the transaction itself)
 * and runs the script engine on `real` with those signatures. Throws when consensus refuses it.
 */
function signClaimedRunReal(claimed: BuiltTx, real: BuiltTx): void {
  const tx = sdk.Transaction.deserializeFromSafeJSON(JSON.stringify(claimed.tx));
  const key = new sdk.PrivateKey(MAKER.sk);
  const sigs = claimed.sign.map((r) => ({ inputIndex: r.inputIndex, signature: sdk.createInputSignature(tx, r.inputIndex, key, sdk.SighashType.All).slice(2) }));
  kob.validate(kob.finalize({ ...real, sign: [] }, sigs, { tightenBudgets: false }));
}

const attacks: [string, () => { real: BuiltTx; claimed: BuiltTx }, string][] = [
  ['a sweep in place', sweepMovingTheCustody, 'sweep'],
  ['an amend in place', amendMovingTheCustody, 'cancel-replace'],
];

describe.each(attacks)('%s of the wallet\'s own mode-1 bid that moves its bought-custody is refused', (_, make, kind) => {
  it('valid on chain with the signature the frame makes over the claimed transaction', () => {
    const { real, claimed } = make();
    expect(() => signClaimedRunReal(claimed, real)).not.toThrow();
  });

  it('the frame refuses it on the claim alone: what reaches the wallet is not less than what the bid has bought', () => {
    const { claimed } = make();
    const s = onClaim(claimed);
    expect(s.problemCodes).not.toContain('frame-prev-tx');
    const d = s.decoded!;
    expect(d.kind).toBe(kind);
    expect(codes(d.blocking)).toContain('sweep-custody-spent');
    expect(codes(d.info)).not.toContain('swept-in-place');
    expect(s.problems).toBeGreaterThan(0);
  });

  it('the shape refuses it as well, for its inputs claimed as strays', () => {
    const { claimed } = make();
    expect(frameShape(onClaim(claimed).decoded!, claimed, MAKER.pk, kob).ok).toBe(false);
  });

  it('the true states are refused by the bought-custody check, with and without node facts', () => {
    const { real } = make();
    expect(codes(frame(real).decoded!.blocking)).toContain('sweep-custody-spent');
    const s = decodeSigning({ kob, built: real, maker: MAKER.pk, registry: null, nodeInputs: nodeFactsOf(real) });
    expect(codes(s.blocking)).toContain('sweep-custody-spent');
  });
});

describe('the other ways out of a continuing mode-1 bid are refused as well', () => {
  it('an amend of a bid that holds bought tokens: its terms are checked as a new order\'s', () => {
    const { claimed } = amendMovingTheCustody();
    expect(codes(onClaim(claimed).decoded!.blocking)).toContain('order-terms-invalid');
  });

  it('less than bought to the wallet and the rest to a new UTXO owned by the bid: valid on chain, refused', () => {
    const { real, claimed } = sweepLeavingPartAtTheBid();
    expect(() => signClaimedRunReal(claimed, real)).not.toThrow();
    const s = onClaim(claimed);
    expect(codes(s.decoded!.blocking)).toContain('token-to-unknown-owner');
    expect(s.problemCodes).not.toContain('frame-prev-tx');
    expect(s.problems).toBeGreaterThan(0);
  });
});

/** A sweep in place of the mode-1 order of `name` (bought BOUGHT) with strays of `amounts`. */
function honestSweep(name: string, amounts: bigint[]): BuiltTx {
  const { snap } = holding(name);
  const mode0 = clone(snap.order);
  Object.assign(mode0.state.state, { mode: '0', bought: '0' });
  const strays = amounts.map((a, k) => ownedByBid(snap, a, 91 + k));
  const built = kob.build({ action: 'sweepOrder', order: mode0, strays, funding: [keyUtxo(MAKER.pk, 50n * KAS, 201)] } as never);
  return asOrder(built, snap.order.state);
}

describe('the honest spends of a mode-1 order in the frame', () => {
  it.each(['create.bid.acc', 'create.condBid', 'pair.create.bid'])('%s: a sweep in place of strays that sum to less than bought is read, and refused by this signer for its strays only', (name) => {
    const b = honestSweep(name, [300n, 5n]);
    const s = frame(b);
    expect(s.decoded!.blocking).toEqual([]);
    expect(codes(s.decoded!.info)).toContain('swept-in-place');
    expect(s.problemCodes).toEqual(['frame-shape']);
    expect(frameShape(s.decoded!, b, MAKER.pk, kob)).toMatchObject({ ok: false, reason: expect.stringMatching(/^Input \d+ is spent without your signature/) });
  });

  it('strays that sum to bought or more: refused by this signer only, a wallet extension signs them', () => {
    const b = honestSweep('create.bid.acc', [BOUGHT - 1n, 1n]);
    expect(codes(frame(b).decoded!.blocking)).toEqual(['sweep-custody-spent']);
    const s = decodeSigning({ kob, built: b, maker: MAKER.pk, registry: null, nodeInputs: nodeFactsOf(b) });
    expect(s.blocking).toEqual([]);
  });

  it.each(['create.bid.acc', 'create.condBid', 'pair.create.bid'])('%s: a claim, a claim with a merge and (a bid) a claim that places and ends', (name) => {
    const claims = [claimWithPrevTxs(kob, name), claimWithPrevTxs(kob, name, { tokens: [tokenUtxo(300n, MAKER.pk, 150)] }), ...(name.startsWith('pair') ? [] : [claimWithPrevTxs(kob, name, { place: askOf(BOUGHT), end: true })])];
    for (const c of claims) {
      expect(summarize(kob, c.built, MAKER.pk, [], undefined, undefined, { txs: c.prevTxs }).problemCodes, name).toEqual([]);
    }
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
  const all: [string, () => { real: BuiltTx; claimed: BuiltTx }][] = [...attacks.map(([n, make]) => [n, make] as [string, () => { real: BuiltTx; claimed: BuiltTx }]), ['less than bought to the wallet and the rest left at the bid', sweepLeavingPartAtTheBid]];
  it.each(all)('%s', (_, make) => {
    const { claimed, real } = make();
    expectFactsRefused(claimed, real, (c, r) => expect(() => signClaimedRunReal(c, r)).not.toThrow());
  });
});
