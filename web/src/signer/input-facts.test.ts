// The frame's check of the inputs it does not sign against their previous transactions
// (signer/input-facts.ts), with honest previous transactions made for every golden request.
import { describe, expect, it } from 'vitest';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import { buildUnlock, creatorLock } from '../kob/creator-lock';
import { KCC20_SCHEME_P2SH } from '../kob/token-state';
import type { PrevTxs } from '../kob/prev-tx';
import type { BuiltTx } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { t } from '../i18n';
import { MAKER, OTHER, TOKEN, golden, goldenRequest, tokenUtxo } from '../testing/chain-fixtures';
import { claim } from '../testing/claim-fixtures';
import { bindPrevTxs, buildWithPrevTxs, prevTxOf, unsignedInputs } from '../testing/prev-tx-fixtures';
import { createSignerCore } from './core';
import { inputFacts, PREV_TX_REQUIRED } from './input-facts';
import { SIGNER_PROTOCOL, parseAppMessage, type SignerToApp } from './protocol';
import { summarize, unsignedNote } from './summary';

const kob = loadKobNode();
const sdk = loadKaspaSdkNode();
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
const GOLDEN_MAKER = '1b84c5567b126440995d3ed5aaba0565d71e1834604819ff9c17f5e9d5dd078f';
const GOLDEN_TAKER = '462779ad4aad39514614751a71085f2f10e1c7a593e4e030efb5b8721ce55b0b';
const takeRequest = (name: string) => JSON.parse(JSON.stringify(golden().transactions.find((g) => g.name === name)!.request).split(GOLDEN_MAKER).join(OTHER.pk).split(GOLDEN_TAKER).join(MAKER.pk));
const REFUSED = t('signer.shape.refused');
const frame = (b: BuiltTx, txs?: PrevTxs, required?: boolean) => summarize(kob, b, MAKER.pk, [], undefined, undefined, { ...(txs ? { txs } : {}), ...(required !== undefined ? { required } : {}) });
const refusal = (b: BuiltTx, txs?: PrevTxs, required?: boolean) => {
  const s = frame(b, txs, required);
  expect(s.problemCodes).toContain('frame-prev-tx');
  return s.lines.find((l) => l.label === REFUSED)!.value;
};

/** Every request of the golden vectors that `MAKER` signs, as maker and as taker. */
function signedGoldens(): { name: string; request: unknown }[] {
  const out: { name: string; request: unknown }[] = [];
  for (const g of golden().transactions) {
    for (const [name, request] of [[g.name, goldenRequest(g.name, MAKER.pk)], [`${g.name} (taken)`, takeRequest(g.name)]] as const) {
      try {
        if (kob.build(request as never).sign.some((r) => r.pubkey === MAKER.pk)) out.push({ name, request });
      } catch {
        // a request this key cannot build in that role
      }
    }
  }
  return out;
}

describe('honest previous transactions: every golden with an unsigned input reads the same, verified', () => {
  it('the same findings as on the claim alone, every unsigned input verified, required or not', () => {
    const passing: string[] = [];
    let withUnsigned = 0;
    for (const { name, request } of signedGoldens()) {
      const { built, prevTxs } = buildWithPrevTxs(kob, request);
      const unsigned = unsignedInputs(built);
      if (unsigned.length === 0) continue;
      withUnsigned++;
      const claimOnly = frame(built, undefined, false);
      expect(frame(built).problemCodes, name).toContain('frame-prev-tx');
      const checked = frame(built, prevTxs);
      expect(checked.problemCodes, name).toEqual(claimOnly.problemCodes);
      expect(checked.unsignedChecked, name).toEqual({ verified: unsigned, unverified: [] });
      expect(unsignedNote(checked), name).toBe(t('signer.unsignedVerified'));
      expect(frame(built, prevTxs, false).problemCodes, name).toEqual(claimOnly.problemCodes);
      if (claimOnly.problemCodes.length === 0) passing.push(name);
    }
    expect(withUnsigned).toBeGreaterThan(150);
    // cancels with custody, refunds, takes of both sides and families, and KRON actions
    expect(passing).toEqual(expect.arrayContaining([
      'cancel.ask', 'cancel.curve', 'cancel.position.repeatSellFirst', 'cancelReplace.ask', 'refund.ask.idle90d.keeperChange', 'pair.refund.bid',
      'take.ask.partial (taken)', 'take.bid.partial (taken)', 'take.sell.twoBids (taken)', 'kron.take.bid.partial (taken)', 'kron2732.take.bid.partial (taken)',
      'kron.cancel.ask', 'kron.cancelReplace.ask', 'kron.send.tokens', 'pair.cancel.ask', 'pair.kron-kron.create.ask',
    ]));
    expect(passing.length).toBeGreaterThan(90);
  });

  it('a claim of bought tokens, with and without a merge', () => {
    for (const c of [claim('create.bid.acc'), claim('create.bid.acc', { tokens: [tokenUtxo(300n, MAKER.pk, 150)] })]) {
      const b = clone(c.built);
      expect(unsignedInputs(b).length).toBeGreaterThan(0);
      const { prevTxs } = bindPrevTxs(kob, b);
      const s = frame(b, prevTxs, true);
      expect(s.problemCodes).toEqual([]);
      expect(s.unsignedChecked).toEqual({ verified: unsignedInputs(b), unverified: [] });
    }
  });

  it('an unlock of a creator lock', () => {
    const UNTIL = '1798761600000';
    const lock = creatorLock(kob, { until: UNTIL, key: MAKER.pk });
    const share = tokenUtxo(10_000n, lock.authority, 0xe1, 1_000_000_000n, KCC20_SCHEME_P2SH);
    const coin = { transactionId: 'c0'.repeat(32), index: 0, amount: '200000000', blockDaaScore: '500' };
    const b = buildUnlock(kob, { token: { covenantId: TOKEN.covenantId, program: TOKEN.program }, lock: { until: UNTIL, key: MAKER.pk }, tokens: [share], coin, ownKeys: [MAKER.pk] });
    expect(unsignedInputs(b).length).toBeGreaterThan(0);
    const { prevTxs } = bindPrevTxs(kob, b);
    const s = frame(b, prevTxs, true);
    expect(s.problemCodes).toEqual([]);
    expect(s.decoded.kind).toBe('unlock');
    expect(s.unsignedChecked).toEqual({ verified: unsignedInputs(b), unverified: [] });
  });

  it('some inputs verified, not required: the screen names which are checked and which are the app\'s word', () => {
    const b = kob.build(takeRequest('take.sell.twoBids'));
    const unsigned = unsignedInputs(b);
    expect(unsigned.length).toBeGreaterThan(1);
    const { prevTxs } = bindPrevTxs(kob, b, [unsigned[0]!]);
    const s = frame(b, prevTxs, false);
    const verified = unsigned.filter((i) => b.tx.inputs[i]!.transactionId === b.tx.inputs[unsigned[0]!]!.transactionId);
    expect(s.unsignedChecked).toEqual({ verified, unverified: unsigned.filter((i) => !verified.includes(i)) });
    expect(unsignedNote(s)).toBe(t('signer.unsignedPartly', { verified: verified.join(', '), unverified: unsigned.filter((i) => !verified.includes(i)).join(', ') }));
    // without previous transactions, not required, the note is the app's report
    expect(unsignedNote(frame(b, undefined, false))).toBe(t('signer.unsignedKas'));
  });
});

describe('the option that makes previous transactions mandatory', () => {
  it('is on: an unsigned input with no previous transaction is refused, and `required: false` judges the claim', () => {
    expect(PREV_TX_REQUIRED).toBe(true);
    const b = kob.build(goldenRequest('cancel.ask', MAKER.pk) as never);
    const required = t('signer.prevTx.required', { inputs: unsignedInputs(b).join(', ') });
    expect(refusal(b)).toBe(required);
    expect(inputFacts(kob, b, undefined)).toEqual({ ok: false, reason: required });
    expect(frame(b, undefined, false).problemCodes).toEqual([]);
    expect(inputFacts(kob, b, undefined, false)).toEqual({ ok: true, verified: [], unverified: unsignedInputs(b) });
  });

  it('on: an unsigned input with no previous transaction is refused, and naming every one', () => {
    const b = kob.build(goldenRequest('cancel.ask', MAKER.pk) as never);
    expect(refusal(b, undefined, true)).toBe(t('signer.prevTx.required', { inputs: unsignedInputs(b).join(', ') }));
    // a transaction whose inputs are all signed needs none
    const send = kob.build(goldenRequest('cancel.bid', MAKER.pk) as never);
    expect(unsignedInputs(send)).toEqual([]);
    expect(frame(send, undefined, true).problemCodes).toEqual(frame(send).problemCodes);
  });

  it('on: one input left without its previous transaction is refused', () => {
    const b = kob.build(takeRequest('take.sell.twoBids'));
    const unsigned = unsignedInputs(b);
    const { prevTxs } = bindPrevTxs(kob, b, [unsigned[0]!]);
    expect(refusal(b, prevTxs, true)).toMatch(/^Inputs [\d, ]+ are spent without your signature, and no previous transaction shows what they hold\./);
  });
});

describe('a previous transaction that does not hold what the request claims is refused', () => {
  /** The golden cancel of an ask, its custody (input 1, unsigned) with its previous transaction. */
  function cancel(): { b: BuiltTx; prevTxs: PrevTxs; at: number } {
    const b = kob.build(goldenRequest('cancel.ask', MAKER.pk) as never);
    const at = unsignedInputs(b)[0]!;
    const { prevTxs } = bindPrevTxs(kob, b);
    expect(frame(b, prevTxs).problemCodes).toEqual([]);
    return { b, prevTxs, at };
  }

  it('another id: a previous transaction given for an outpoint it is not', () => {
    const { b, prevTxs, at } = cancel();
    const txid = b.tx.inputs[at]!.transactionId;
    const wrong = clone(prevTxs);
    wrong[txid]!.lockTime = '1';
    const got = kob.prevOutput(wrong[txid]!, 0).transactionId;
    expect(refusal(b, wrong)).toBe(t('signer.prevTx.otherId', { input: at, got, txid }));
    // the transaction the outpoint names in the request is never replaced by the one given
    const other = prevTxOf([{ index: b.tx.inputs[at]!.index, utxo: b.tx.inputs[at]!.utxo }], 'ee'.repeat(32));
    expect(refusal(b, { [txid]: other })).toMatch(/^Input \d+: the previous transaction the app gives for it has the id /);
  });

  it('no output at the index', () => {
    const { b, prevTxs, at } = cancel();
    const txid = b.tx.inputs[at]!.transactionId;
    const short = clone(prevTxs);
    short[txid]!.outputs = short[txid]!.outputs.slice(0, b.tx.inputs[at]!.index);
    expect(refusal(b, short)).toBe(t('signer.prevTx.noOutput', { input: at, index: b.tx.inputs[at]!.index, txid }));
  });

  it('a malformed transaction, another version or one no input spends', () => {
    const { b, prevTxs, at } = cancel();
    const txid = b.tx.inputs[at]!.transactionId;
    const unreadable = t('signer.prevTx.unreadable', { input: at });
    for (const bad of [{ version: 1 }, { ...prevTxs[txid]!, mass: '0' }, { ...prevTxs[txid]!, version: 0 }, { ...prevTxs[txid]!, payload: 'zz' }, { ...prevTxs[txid]!, subnetworkId: '' }]) {
      expect(refusal(b, { [txid]: bad as never })).toBe(unreadable);
    }
    const spare = prevTxOf([{ index: 0, utxo: b.tx.inputs[at]!.utxo }], 'dd'.repeat(32));
    const spareId = kob.prevOutput(spare, 0).transactionId;
    expect(refusal(b, { ...prevTxs, [spareId]: spare })).toBe(t('signer.prevTx.unused', { txid: spareId }));
  });

  it('the KAS, the script or the covenant id the request claims differs from the fact', () => {
    const { b, prevTxs, at } = cancel();
    const u = b.tx.inputs[at]!.utxo;
    const lie = (f: (x: typeof u) => void) => {
      const c = clone(b);
      f(c.tx.inputs[at]!.utxo);
      return c;
    };
    expect(refusal(lie((x) => (x.amount = '1')), prevTxs)).toBe(t('signer.prevTx.amount', { input: at, claimed: '0.00000001', fact: '10' }));
    const spk = `0000aa20${'77'.repeat(32)}87`;
    expect(refusal(lie((x) => (x.scriptPublicKey = spk)), prevTxs)).toBe(t('signer.prevTx.script', { input: at, claimed: spk, fact: u.scriptPublicKey }));
    expect(refusal(lie((x) => (x.covenantId = '77'.repeat(32))), prevTxs)).toBe(t('signer.prevTx.covenant', { input: at, claimed: '77'.repeat(32), fact: u.covenantId! }));
    expect(refusal(lie((x) => (x.covenantId = null)), prevTxs)).toBe(t('signer.prevTx.covenant', { input: at, claimed: t('signer.prevTx.noCovenant'), fact: u.covenantId! }));
    // hex is compared as the module writes it, in lower case
    expect(refusal(lie((x) => (x.scriptPublicKey = x.scriptPublicKey.toUpperCase())), prevTxs)).toMatch(/the app claims the script /);
  });

  it('a signed input with a previous transaction is checked as well', () => {
    const b = kob.build(goldenRequest('cancel.ask', MAKER.pk) as never);
    const signedAt = b.sign[0]!.inputIndex;
    const { prevTxs } = bindPrevTxs(kob, b, [signedAt, ...unsignedInputs(b)]);
    expect(frame(b, prevTxs).problemCodes).toEqual([]);
    b.tx.inputs[signedAt]!.utxo.amount = String(BigInt(b.tx.inputs[signedAt]!.utxo.amount) + 1n);
    expect(refusal(b, prevTxs)).toMatch(new RegExp(`^Input ${signedAt}: the app claims `));
  });
});

describe('the frame core passes previous transactions on every path to a signature', () => {
  const P = SIGNER_PROTOCOL;
  function setup() {
    const sent: SignerToApp[] = [];
    const core = createSignerCore({ sdk, kob, post: (m) => sent.push(structuredClone(m)) });
    core.importKey(MAKER.sk);
    const send = (m: Record<string, unknown>) => core.receive(parseAppMessage(structuredClone({ p: P, ...m }))!);
    return { core, sent, send };
  }

  it('a request with its previous transactions is shown as verified and signs', () => {
    const { built, prevTxs } = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const { core, sent, send } = setup();
    const p = send({ type: 'sign', id: 'r1', built, tokens: [], prevTxs })!;
    expect(p.summary.problemCodes).toEqual([]);
    expect(unsignedNote(p.summary)).toBe(t('signer.unsignedVerified'));
    expect(core.approve('r1')).toBe(true);
    expect(sent.at(-1)).toMatchObject({ type: 'signed', id: 'r1', txid: built.tx.id });
  });

  it('a request whose previous transaction contradicts it is shown refused and never signed', () => {
    const { built, prevTxs } = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const at = unsignedInputs(built)[0]!;
    const lie = clone(built);
    lie.tx.inputs[at]!.utxo.amount = '1';
    const { core, send } = setup();
    const p = send({ type: 'sign', id: 'r1', built: lie, tokens: [], prevTxs })!;
    expect(p.summary.problemCodes).toContain('frame-prev-tx');
    expect(core.approve('r1')).toBe(false);
  });

  it('an update carries its own previous transactions, and one that contradicts it is shown, not taken silently', () => {
    const { built, prevTxs } = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const at = unsignedInputs(built)[0]!;
    const { core, send } = setup();
    send({ type: 'sign', id: 'r1', built, tokens: [], prevTxs });
    expect(send({ type: 'update', id: 'r1', built, tokens: [], prevTxs })!.change).toBe('silent');
    const lie = clone(built);
    lie.tx.inputs[at]!.utxo.amount = '1';
    const u = send({ type: 'update', id: 'r1', built: lie, tokens: [], prevTxs })!;
    expect(u.change).toBe('shown');
    expect(u.summary.problemCodes).toContain('frame-prev-tx');
    expect(core.approve('r1')).toBe(false);
  });

  it('a request with an unsigned input and no previous transactions is shown refused and never signed', () => {
    const built = kob.build(goldenRequest('cancel.ask', MAKER.pk) as never);
    const { core, sent, send } = setup();
    const p = send({ type: 'sign', id: 'r1', built, tokens: [] })!;
    expect(p.summary.problemCodes).toContain('frame-prev-tx');
    expect(p.summary.lines.find((l) => l.label === REFUSED)!.value).toBe(t('signer.prevTx.required', { inputs: unsignedInputs(built).join(', ') }));
    expect(core.approve('r1')).toBe(false);
    expect(sent.some((m) => m.type === 'signed')).toBe(false);
  });
});
