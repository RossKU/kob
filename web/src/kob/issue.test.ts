// Issuance: form validation, planning over kob-wasm, and the strongest oracle available: the
// planned creation (the KCC-23 preparation and the genesis spending it), each signed locally and
// finalized with tightened budgets, passes kob-wasm `validate` (the script engine runs the
// covenants and checks the storage-mass commitment and fee floor), and its launch proof verifies.
import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { loadKobNode } from './wasm.node';
import { pubkeyOf, signBuilt } from '../testing/local-signer';
import {
  emptyIssueForm, formatUnits, IssueFormError, issueLimits, issuedTokenUtxos, normalizeTicker, parseDecimal, planIssue,
  metadataBytes, registryEntryFromIssue, socialUrl, spendsPreparation, validateIssueForm,
  type IssueForm, type IssueLimits, type IssuePlan, type PlanIssueOptions,
} from './issue';
import type { KeyUtxo } from './types';
import { decodeDeclaration, verifyLaunchProof } from './kcc23';
import { curveTable, defaultSaleForm, type SaleForm } from './curve';

const kob = loadKobNode();
const limits: IssueLimits = issueLimits(kob);
const KAS = 100_000_000n;
const SK = '33'.repeat(32);
const maker = pubkeyOf(SK);
const otherKey = pubkeyOf('44'.repeat(32));

function utxo(index: number, sompi: bigint, pubkey = maker): KeyUtxo {
  return { transactionId: '07'.repeat(32), index, amount: sompi.toString(), blockDaaScore: '5000', pubkey };
}
function form(over: Partial<IssueForm> = {}): IssueForm {
  return { ...emptyIssueForm(), name: 'Test Token', ticker: 'TEST', decimals: 8, supply: '1000', ...over };
}
function opts(over: Partial<PlanIssueOptions> = {}): PlanIssueOptions {
  return { funding: [utxo(1, 500n * KAS)], maker, network: 'testnet-10', ...over };
}
const codes = (f: IssueForm, tickers?: string[]) => validateIssueForm(f, limits, tickers).map((i) => i.code);

/**
 * plan -> local signatures of both transactions -> finalize(tightenBudgets) -> validate; returns
 * the signed genesis
 */
function signAndValidate(plan: IssuePlan) {
  const one = (b: IssuePlan['built']) => {
    const signed = kob.finalize(b, signBuilt(b, [SK]), { tightenBudgets: true });
    const report = kob.validate(signed) as { fee: string; minFee: string };
    expect(BigInt(report.fee)).toBeGreaterThanOrEqual(BigInt(report.minFee));
    return signed;
  };
  const prep = one(plan.prep);
  const signed = one(plan.built);
  // the genesis spends the preparation as signed (its id does not depend on signatures or budgets)
  expect(signed.tx.inputs[0]!.transactionId).toBe(prep.tx.id);
  expect(spendsPreparation(plan.prep, plan.built)).toBe(true);
  return signed;
}

describe('limits', () => {
  it('come from kob-wasm and match the protocol rules', () => {
    expect(limits.maxSupply).toBe('2900000000000000000');
    expect(limits.maxGenesisOutputs).toBe(64);
    expect(limits.txMassLimits).toEqual({ compute: '500000', transient: '1000000', storage: '500000' });
    expect(limits.massMarginPercent).toBe(90);
    expect(limits.defaultCarrier).toBe((10n * KAS).toString());
    expect([limits.maxTokenInputs, limits.maxTokenOutputs, limits.maxDecimals]).toEqual([3, 3, 18]);
    expect(limits.program).toBe('KCC20Ref');
    expect([limits.publicMint.program, limits.publicMint.maxTokenInputs, limits.publicMint.maxTokenOutputs]).toEqual(['KCC20PublicMint', 3, 3]);
    expect(issueLimits(kob)).toBe(limits);
  });
});

describe('amount helpers', () => {
  it('parses decimal text exactly with bigint', () => {
    expect(parseDecimal('1000', 8)).toEqual({ value: 100_000_000_000n });
    expect(parseDecimal('0.00000001', 8)).toEqual({ value: 1n });
    expect(parseDecimal('12.5', 2)).toEqual({ value: 1250n });
    expect(parseDecimal('1.500', 2)).toEqual({ value: 150n });
    expect(parseDecimal('2900000000.000000000', 8)).toEqual({ value: 290_000_000_000_000_000n });
    expect(parseDecimal('1.005', 2)).toEqual({ error: 'precision' });
    // The shared rule of typed numbers (kob/number-text.ts): '.5' and '1.' are 0.5 and 1 as in the ticket.
    expect(parseDecimal('.5', 8)).toEqual({ value: 50_000_000n });
    expect(parseDecimal('1.', 8)).toEqual({ value: 100_000_000n });
    for (const bad of ['', '.', '-1', '+1', '1e3', '1,000', '1,5', '1 500', '0x10', '１', ' ']) expect(parseDecimal(bad, 8), bad).toEqual({ error: 'syntax' });
    // beyond 2^53: exact
    expect(parseDecimal('9007199254740993', 0)).toEqual({ value: 9007199254740993n });
  });

  it('formats base units', () => {
    expect(formatUnits(1250n, 2)).toBe('12.5');
    expect(formatUnits(1200n, 2)).toBe('12');
    expect(formatUnits(5n, 8)).toBe('0.00000005');
    expect(formatUnits(7n, 0)).toBe('7');
    expect(formatUnits(0n, 3)).toBe('0');
  });

  it('normalises tickers like the registry', () => {
    expect(normalizeTicker('KR0N')).toBe('KR0N');
    expect(normalizeTicker('LIO')).toBe(normalizeTicker('110'));
    expect(normalizeTicker('kron')).toBe('KR0N');
  });
});

describe('validateIssueForm', () => {
  it('accepts a normal form', () => {
    expect(validateIssueForm(form(), limits)).toEqual([]);
    expect(codes(form({ ticker: 'AB' }))).toEqual([]);
    expect(codes(form({ ticker: 'ABCDEFGHIJ12', decimals: 0 }))).toEqual([]);
  });

  it('checks name and ticker', () => {
    expect(codes(form({ name: '  ' }))).toEqual(['name.empty']);
    expect(codes(form({ name: 'x'.repeat(65) }))).toEqual(['name.too_long']);
    expect(codes(form({ name: 'x'.repeat(64) }))).toEqual([]);
    expect(codes(form({ name: 'a‮b' }))).toEqual(['name.bad_chars']);
    expect(codes(form({ name: 'a​b' }))).toEqual(['name.bad_chars']);
    for (const t of ['', 'T', 'ABCDEFGHIJKLM']) expect(codes(form({ ticker: t })), t).toEqual(['ticker.length']);
    for (const t of ['test', 'TE ST', 'T-ST', 'TÉST']) expect(codes(form({ ticker: t })), t).toEqual(['ticker.chars']);
  });

  it('warns about existing and lookalike tickers, never refuses them', () => {
    expect(codes(form({ ticker: 'TEST' }), ['TEST', 'OTHER'])).toEqual(['ticker.exists']);
    expect(codes(form({ ticker: 'KR0N' }), ['KRON'])).toEqual(['ticker.lookalike']);
    expect(codes(form({ ticker: 'LI0N' }), ['110N'])).toEqual(['ticker.lookalike']);
    expect(codes(form({ ticker: 'TEST' }), ['TEXT', 'ZZZZ'])).toEqual([]);
    const i = validateIssueForm(form({ ticker: 'KR0N' }), limits, ['KRON'])[0];
    expect(i.severity).toBe('warning');
    expect(i.field).toBe('ticker');
    expect(validateIssueForm(form({ ticker: 'TEST' }), limits, ['TEST'])[0].severity).toBe('warning');
    expect(i.params).toEqual({ ticker: 'KR0N', existing: 'KRON' });
  });

  it('checks decimals and supply bounds', () => {
    expect(codes(form({ decimals: 19 }))).toEqual(['decimals.invalid']);
    expect(codes(form({ decimals: -1 }))).toEqual(['decimals.invalid']);
    expect(codes(form({ decimals: 1.5 }))).toEqual(['decimals.invalid']);
    expect(codes(form({ decimals: 18, supply: '1' }))).toEqual([]);
    expect(codes(form({ supply: '' }))).toEqual(['supply.invalid']);
    expect(codes(form({ supply: 'abc' }))).toEqual(['supply.invalid']);
    expect(codes(form({ supply: '0' }))).toEqual(['supply.zero']);
    expect(codes(form({ supply: '0.00000000' }))).toEqual(['supply.zero']);
    expect(codes(form({ supply: '1.123456789', decimals: 8 }))).toEqual(['supply.precision']);
    // MAX_SUPPLY = 2.9e18 base units: exactly the maximum is fine, one base unit above is not
    expect(codes(form({ decimals: 0, supply: '2900000000000000000' }))).toEqual([]);
    expect(codes(form({ decimals: 0, supply: '2900000000000000001' }))).toEqual(['supply.too_large']);
    expect(codes(form({ decimals: 8, supply: '29000000000' }))).toEqual([]);
    expect(codes(form({ decimals: 8, supply: '29000000000.00000001' }))).toEqual(['supply.too_large']);
    expect(codes(form({ decimals: 18, supply: '2.9' }))).toEqual([]);
    expect(codes(form({ decimals: 18, supply: '2.900000000000000001' }))).toEqual(['supply.too_large']);
  });

  it('checks holders: sums, owners, schemes, amounts', () => {
    const h = (owner: string, ownerScheme: number, amount: string) => ({ owner, ownerScheme, amount });
    expect(codes(form({ holders: [h(maker, 0, '600'), h('c4'.repeat(32), 4, '400')] }))).toEqual([]);
    expect(codes(form({ holders: [h(maker, 0, '600'), h('c4'.repeat(32), 4, '399')] }))).toEqual(['holders.sum_mismatch']);
    expect(codes(form({ holders: [h(maker, 0, '1001')] }))).toEqual(['holders.sum_mismatch']);
    expect(codes(form({ holders: [h('abcd', 0, '1000')] }))).toEqual(['holder.owner.invalid']);
    expect(codes(form({ holders: [h('zz'.repeat(32), 1, '1000')] }))).toEqual(['holder.owner.invalid']);
    expect(codes(form({ holders: [h(maker, 9, '1000')] }))).toEqual(['holder.scheme.invalid']);
    expect(codes(form({ holders: [h(maker, 0, '0'), h(maker, 0, '1000')] }))).toEqual(['holder.amount.zero']);
    expect(codes(form({ holders: [h(maker, 0, 'x')] }))).toEqual(['holder.amount.invalid']);
    expect(codes(form({ holders: [h(maker, 0, '1000.000000001')] }))).toEqual(['holder.amount.precision']);
    // scheme 0 needs a real x-only key (an off-curve value would burn the tokens); hashes and
    // covenant ids are opaque
    const offCurve = '00'.repeat(31) + '05';
    expect(codes(form({ holders: [h(offCurve, 0, '1000')] }))).toEqual(['holder.owner.not_a_key']);
    expect(codes(form({ holders: [h(offCurve, 1, '1000')] }))).toEqual([]);
    // sum arithmetic is exact past 2^53
    const big = form({ decimals: 0, supply: '2900000000000000000', holders: [h(maker, 0, '2900000000000000000')] });
    expect(codes(big)).toEqual([]);
    const off = form({ decimals: 0, supply: '2900000000000000000', holders: [h(maker, 0, '2899999999999999999'), h(maker, 0, '2')] });
    expect(codes(off)).toEqual(['holders.sum_mismatch']);
  });

  it('applies the borrow rules', () => {
    const cov = { owner: 'c4'.repeat(32), ownerScheme: 4, amount: '1000', borrowScheme: 1, borrowGuard: '01'.repeat(32) };
    expect(codes(form({ holders: [cov] }))).toEqual(['holder.borrow.covenant']);
    expect(codes(form({ holders: [cov], allowBorrow: true }))).toEqual(['holder.borrow.covenant']);
    const p2pk = { owner: maker, ownerScheme: 0, amount: '1000', borrowScheme: 1, borrowGuard: '01'.repeat(32) };
    expect(codes(form({ holders: [p2pk] }))).toEqual(['holder.borrow.flag']);
    expect(codes(form({ holders: [p2pk], allowBorrow: true }))).toEqual([]);
    expect(codes(form({ holders: [{ ...p2pk, borrowScheme: 0 }], allowBorrow: true }))).toEqual(['holder.borrow.guard']);
    expect(codes(form({ holders: [{ ...p2pk, borrowScheme: 7 }], allowBorrow: true }))).toEqual(['holder.borrow.scheme']);
  });

  it('warns about many holders and refuses more than the genesis maximum', () => {
    const many = (n: number) =>
      form({ supply: String(n), holders: Array.from({ length: n }, (_, i) => ({ owner: (i + 1).toString(16).padStart(2, '0').repeat(32), ownerScheme: 1, amount: '1' })) });
    // the public-mint build and the standalone 3 / 3 program both move at most 3 token outputs
    // together
    expect(validateIssueForm(many(3), limits)).toEqual([]);
    expect(validateIssueForm({ ...many(3), program: 'public-mint' }, limits)).toEqual([]);
    expect(validateIssueForm({ ...many(3), program: '3x3' }, limits)).toEqual([]);
    const four = validateIssueForm(many(4), limits);
    expect(four.map((i) => [i.code, i.severity, i.params?.maxInputs])).toEqual([['holders.consolidation', 'warning', 3]]);
    expect(validateIssueForm({ ...many(4), program: 'public-mint' }, limits).map((i) => i.code)).toEqual(['holders.consolidation']);
    expect(validateIssueForm({ ...many(4), program: '3x3' }, limits).map((i) => i.code)).toEqual(['holders.consolidation']);
    const nine = validateIssueForm(many(9), limits);
    expect(nine.map((i) => [i.code, i.severity])).toEqual([['holders.consolidation', 'warning']]);
    expect(codes(many(64))).toEqual(['holders.consolidation']);
    expect(codes(many(65))).toEqual(['holders.too_many']);
  });

  it('checks carrier and display fields', () => {
    expect(codes(form({ carrier: '' }))).toEqual([]);
    expect(codes(form({ carrier: '10' }))).toEqual([]);
    expect(codes(form({ carrier: '0.5' }))).toEqual([]);
    expect(codes(form({ carrier: '0' }))).toEqual(['carrier.zero']);
    expect(codes(form({ carrier: 'ten' }))).toEqual(['carrier.invalid']);
    expect(codes(form({ carrier: '1.000000001' }))).toEqual(['carrier.precision']);
    expect(codes(form({ website: 'http://example.org' }))).toEqual(['website.https']);
    expect(codes(form({ website: 'https://example.org' }))).toEqual([]);
    expect(codes(form({ icon: 'data:image/png;base64,AA' }))).toEqual(['icon.scheme']);
    expect(codes(form({ icon: 'ipfs://bafy' }))).toEqual([]);
    expect(codes(form({ icon: 'https://example.org/i.png' }))).toEqual([]);
    // the picture's hash: 64 hex characters, only next to an address
    const hash = 'ab'.repeat(32);
    expect(codes(form({ icon: 'https://example.org/i.png', imageHash: hash }))).toEqual([]);
    expect(codes(form({ icon: 'https://example.org/i.png', imageHash: hash.toUpperCase() }))).toEqual([]);
    expect(codes(form({ icon: 'https://example.org/i.png', imageHash: 'ab' }))).toEqual(['imagehash.invalid']);
    expect(codes(form({ icon: 'https://example.org/i.png', imageHash: `sha256:${hash}` }))).toEqual(['imagehash.invalid']);
    expect(codes(form({ imageHash: hash }))).toEqual(['imagehash.needs_icon']);
    expect(codes(form({ description: 'd'.repeat(513) }))).toEqual(['description.invalid']);
    expect(codes(form({ description: 'd'.repeat(512) }))).toEqual([]);
    expect(codes(form({ description: 'a\nb' }))).toEqual(['description.invalid']);
  });

  it('reports every problem at once with the field of each', () => {
    const issues = validateIssueForm(form({ name: '', ticker: 'x', supply: '0' }), limits);
    expect(issues.map((i) => [i.code, i.field])).toEqual([['name.empty', 'name'], ['ticker.length', 'ticker'], ['supply.zero', 'supply']]);
    expect(issues.every((i) => i.severity === 'error' && i.message.length > 0)).toBe(true);
  });
});

describe('planIssue', () => {
  it('declares the picture as image, then image_hash (lowercase), and the declaration reads back', () => {
    const f = form({ icon: 'https://raw.githubusercontent.com/RossKU/kob/master/a.png', imageHash: 'AB'.repeat(32) });
    const plan = planIssue(kob, f, opts());
    expect(plan.declaration.json).toBe(
      `{"name":"Test Token","symbol":"TEST","decimals":8,"image":"https://raw.githubusercontent.com/RossKU/kob/master/a.png","image_hash":"${'ab'.repeat(32)}"}`,
    );
    expect(metadataBytes(f)).toBe(plan.prep.tx.payload.length / 2);
    expect(decodeDeclaration(kob, plan.prep.tx.payload).token).toMatchObject({ image: 'https://raw.githubusercontent.com/RossKU/kob/master/a.png', imageHash: 'ab'.repeat(32) });
  });

  it('plans, signs, finalizes and validates a default issuance (everything to the maker)', () => {
    const plan = planIssue(kob, form({ description: 'A test token', website: 'https://example.org' }), opts());
    const { built, token, prep } = plan;
    expect(token).toMatchObject({ program: 'KCC20PublicMint', ticker: 'TEST', name: 'Test Token', decimals: 8, supply: '100000000000' });
    expect(token.carrier).toBe((10n * KAS).toString());
    expect(token.outputs).toHaveLength(1);
    expect(token.outputs[0]).toMatchObject({ index: 0, amount: '100000000000', owner: maker, ownerScheme: 0, borrowScheme: 0 });
    // the preparation: the funding, output 0 to the maker (the genesis's carrier and fee), change;
    // the payload declares the token
    expect(prep.plans).toEqual([{ kind: 'p2pk', pubkey: maker }]);
    expect(prep.tx.inputs[0]!.utxo.blockDaaScore).toBe('5000');
    expect(prep.tx.outputs).toHaveLength(2);
    expect(prep.tx.outputs[0]!.scriptPublicKey).toBe(`000020${maker}ac`);
    expect(prep.fee.changeOutput).toBe(1);
    expect(plan.declaration.json).toBe('{"name":"Test Token","symbol":"TEST","decimals":8,"description":"A test token","website":"https://example.org"}');
    expect(prep.tx.payload).toBe(plan.declaration.payload);
    expect(decodeDeclaration(kob, prep.tx.payload).token).toMatchObject({ name: 'Test Token', symbol: 'TEST', decimals: 8, description: 'A test token' });
    expect(metadataBytes(form({ description: 'A test token', website: 'https://example.org' }))).toBe(prep.tx.payload.length / 2);
    // the genesis: one P2PK plan and one SIGHASH_ALL request for its one input (the preparation's
    // output 0), no change
    expect(built.plans).toEqual([{ kind: 'p2pk', pubkey: maker }]);
    expect(built.sign).toHaveLength(1);
    expect(built.sign[0]).toMatchObject({ inputIndex: 0, pubkey: maker, sighashType: 1, redeemScript: null });
    expect(built.tx.outputs).toHaveLength(1);
    expect(built.fee.changeOutput).toBeNull();
    expect(BigInt(prep.tx.outputs[0]!.value)).toBe(10n * KAS + BigInt(built.fee.fee));
    expect(plan.fee).toBe(BigInt(prep.fee.fee) + BigInt(built.fee.fee));
    // the covenant id of the token is the one of the genesis group and of the output binding
    expect(built.covenants).toHaveLength(1);
    expect(built.covenants[0].covenantId).toBe(token.covenantId);
    expect(built.covenants[0].outputs).toEqual([0]);
    expect(built.tx.outputs[0].covenant).toEqual({ authorizingInput: 0, covenantId: token.covenantId });
    expect(built.tx.inputs[0].utxo.blockDaaScore).toBe('0');
    // signing pipeline
    const signed = signAndValidate(plan);
    expect(signed.tx.id).toBe(built.tx.id);
    expect(signed.tx.outputs).toEqual(built.tx.outputs);
    // the launch proof binds the declaration to the token id
    const v = verifyLaunchProof(kob, plan.docs.launchProof);
    expect(v).toMatchObject({ covenantId: token.covenantId, preparationTxid: prep.tx.id, genesisTxid: built.tx.id, json: plan.declaration.json });
    expect(v.token.decimals).toBe(8);
  });

  it('the genesis payload names the states of its outputs, so any wallet of the key and an indexer find the issued tokens (KOBG)', () => {
    const plan = planIssue(kob, form({ supply: '1000' }), opts());
    const bytes = Buffer.from(plan.built.tx.payload, 'hex');
    // KOBG | version 1 | count | count x (length | 112-byte state span)
    expect(bytes.subarray(0, 4).toString()).toBe('KOBG');
    expect([bytes[4], bytes[5]]).toEqual([1, plan.token.outputs.length]);
    let i = 6;
    const spans: Buffer[] = [];
    for (let k = 0; k < bytes[5]!; k++) {
      const len = bytes[i++]!;
      spans.push(bytes.subarray(i, i + len));
      i += len;
    }
    expect(i).toBe(bytes.length);
    // each span is the encoded state of the output it names, and the output's script is the one
    // that state commits to
    const claimed = issuedTokenUtxos(plan);
    expect(spans).toHaveLength(claimed.length);
    claimed.forEach((u, k) => {
      expect(spans[k]!.toString('hex')).toBe(kob.encodeTokenState(u.state));
      expect(kob.tokenScriptPublicKey(plan.token.program, u.state)).toBe(plan.built.tx.outputs[u.index]!.scriptPublicKey);
    });
    // it is part of what the genesis signs, not of the token's identity: the same states under
    // another declaration name the same payload
    const other = planIssue(kob, form({ supply: '1000', description: 'other' }), opts());
    expect(other.built.tx.payload).toBe(plan.built.tx.payload);
    expect(other.token.covenantId).not.toBe(plan.token.covenantId);
  });

  it('token UTXOs decode and re-derive the output script public keys', () => {
    const plan = planIssue(kob, form(), opts());
    const utxos = issuedTokenUtxos(plan);
    expect(utxos).toHaveLength(1);
    for (const u of utxos) {
      const out = plan.built.tx.outputs[u.index];
      expect(u.transactionId).toBe(plan.built.tx.id);
      expect(u.covenantId).toBe(plan.token.covenantId);
      expect(u.amount).toBe(out.value);
      const hex = kob.encodeTokenState(u.state);
      expect(kob.decodeTokenState(hex)).toEqual(u.state);
      expect(kob.tokenScriptPublicKey('KCC20PublicMint', u.state)).toBe(out.scriptPublicKey);
    }
    // the template hash of the token info is the one the program is pinned to
    expect(kob.templates().find((t) => t.name === 'KCC20PublicMint')!.hash).toBe(plan.token.templateHash);
  });

  it('issues the published public-mint build by default and when the form chooses it, the standalone 3 / 3 only when chosen', () => {
    const plan = planIssue(kob, form({ program: 'public-mint' }), opts());
    expect(plan.spec.program).toBe('public-mint');
    expect(plan.token.program).toBe('KCC20PublicMint');
    expect(kob.templates().find((t) => t.name === 'KCC20PublicMint')!.hash).toBe(plan.token.templateHash);
    for (const u of issuedTokenUtxos(plan)) {
      expect(kob.tokenScriptPublicKey('KCC20PublicMint', u.state)).toBe(plan.built.tx.outputs[u.index].scriptPublicKey);
    }
    expect(registryEntryFromIssue(plan.token, plan.docs)).toMatchObject({ template_id: 'kcc20-ref-public-mint', max_token_inputs: 3, max_token_outputs: 3 });
    signAndValidate(plan);
    // the default form issues the same program, named in the request
    const dflt = planIssue(kob, form(), opts());
    expect([dflt.spec.program, dflt.token.program]).toEqual(['public-mint', 'KCC20PublicMint']);
    // the standalone 3 / 3 build is issued only when the form chooses it
    const std = planIssue(kob, form({ program: '3x3' }), opts());
    expect([std.spec.program, std.token.program]).toEqual(['3x3', 'KCC20Ref']);
    expect(registryEntryFromIssue(std.token, std.docs)).toMatchObject({ template_id: 'kcc20-ref-3x3', max_token_inputs: 3, max_token_outputs: 3 });
    expect(kob.templates().find((t) => t.name === 'KCC20Ref')!.hash).toBe(std.token.templateHash);
    for (const u of issuedTokenUtxos(std)) expect(kob.tokenScriptPublicKey('KCC20Ref', u.state)).toBe(std.built.tx.outputs[u.index].scriptPublicKey);
    signAndValidate(std);
  });

  it('issues to several holders, including a covenant-held one with borrowing disabled', () => {
    const covOwner = 'c4'.repeat(32);
    const f = form({
      supply: '1000.5',
      decimals: 2,
      holders: [
        { owner: maker, ownerScheme: 0, amount: '600.25' },
        { owner: covOwner, ownerScheme: 4, amount: '300.25' },
        { owner: otherKey, ownerScheme: 0, amount: '100' },
      ],
    });
    const plan = planIssue(kob, f, opts());
    expect(plan.token.supply).toBe('100050');
    expect(plan.token.outputs.map((o) => o.amount)).toEqual(['60025', '30025', '10000']);
    expect(plan.token.outputs.reduce((s, o) => s + BigInt(o.amount), 0n)).toBe(100050n);
    expect(plan.token.outputs[1]).toMatchObject({ owner: covOwner, ownerScheme: 4, borrowScheme: 0, borrowGuard: '00'.repeat(32) });
    expect(plan.built.covenants[0].outputs).toEqual([0, 1, 2]);
    for (const u of issuedTokenUtxos(plan)) {
      expect(kob.tokenScriptPublicKey('KCC20PublicMint', u.state)).toBe(plan.built.tx.outputs[u.index].scriptPublicKey);
      expect(plan.built.tx.outputs[u.index].covenant!.covenantId).toBe(plan.token.covenantId);
    }
    signAndValidate(plan);
  });

  it('honours carrier, fee rate, change key and extension defaults', () => {
    const plan = planIssue(kob, form({ carrier: '2.5' }), opts({ feeRate: 200n, changeTo: otherKey }));
    expect(plan.built.tx.outputs[0].value).toBe((250_000_000n).toString());
    expect(plan.built.fee.feeRate).toBe('200');
    expect(BigInt(plan.built.fee.minFee)).toBe(BigInt(plan.built.fee.mass.feeMass) * 200n);
    // the change of the funding returns from the preparation; its output 0 stays the maker's (the
    // genesis spends it)
    expect(plan.prep.tx.outputs[1]!.scriptPublicKey).toBe(`0000${'20' + otherKey + 'ac'}`);
    expect(plan.prep.tx.outputs[0]!.scriptPublicKey).toBe(`000020${maker}ac`);
    expect(plan.prep.fee.feeRate).toBe('200');
    expect(plan.token.extensionCommitment).toBe('00'.repeat(32));
    signAndValidate(plan);
  });

  it('warns when the genesis has more outputs than a transfer can consolidate', () => {
    const f = form({
      supply: '900',
      decimals: 0,
      holders: Array.from({ length: 9 }, (_, i) => ({ owner: (i + 1).toString(16).padStart(2, '0').repeat(32), ownerScheme: 1, amount: '100' })),
    });
    const plan = planIssue(kob, f, opts({ funding: [utxo(0, 2000n * KAS)] }));
    expect(plan.warnings.some((w) => w.includes('9 genesis outputs'))).toBe(true);
    signAndValidate(plan);
  });

  it('selects the fewest funding UTXOs, largest first, only the maker\'s plain P2PK ones', () => {
    // one 200 KAS UTXO covers the 10 KAS carrier: the small ones stay untouched
    const funding = [utxo(1, 6n * KAS), utxo(2, 200n * KAS), utxo(3, 30n * KAS), utxo(4, 500n * KAS, otherKey)];
    const plan = planIssue(kob, form(), opts({ funding }));
    expect(plan.prep.tx.inputs.map((i) => i.index)).toEqual([2]);
    // 4 UTXOs of 6 KAS: two are needed for the 10 KAS carrier plus fee
    const small = [1, 2, 3, 4].map((i) => utxo(i, 6n * KAS));
    const plan2 = planIssue(kob, form(), opts({ funding: small }));
    expect(plan2.prep.tx.inputs).toHaveLength(2);
    expect(plan2.prep.sign.map((s) => s.inputIndex)).toEqual([0, 1]);
    signAndValidate(plan2);
    // a UTXO carrying a covenant id is not plain P2PK
    const cov = { ...utxo(9, 500n * KAS), covenantId: '11'.repeat(32) };
    expect(() => planIssue(kob, form(), opts({ funding: [cov] }))).toThrow(IssueFormError);
  });

  it('uses another UTXO when the first selection is a little short for the fee', () => {
    // exactly the carrier in the largest UTXO: the fee needs the second one
    const plan = planIssue(kob, form(), opts({ funding: [utxo(1, 10n * KAS), utxo(2, KAS)] }));
    expect(plan.prep.tx.inputs).toHaveLength(2);
    signAndValidate(plan);
  });

  it('reports insufficient funds as a form error', () => {
    const shortfall = (funding: KeyUtxo[]) => {
      try {
        planIssue(kob, form(), opts({ funding }));
      } catch (e) {
        expect(e).toBeInstanceOf(IssueFormError);
        return (e as IssueFormError).issues;
      }
      throw new Error('expected a failure');
    };
    for (const funding of [[], [utxo(1, 5n * KAS)], [utxo(1, 10n * KAS)], [utxo(1, 10n * KAS + 1000n)], [utxo(1, 500n * KAS, otherKey)]]) {
      const i = shortfall(funding);
      expect(i).toHaveLength(1);
      expect(i[0].code).toBe('funds.insufficient');
    }
  });

  it('refuses invalid forms before touching the wasm', () => {
    try {
      planIssue(kob, form({ ticker: 'bad', supply: '0' }), opts());
      throw new Error('expected a failure');
    } catch (e) {
      expect(e).toBeInstanceOf(IssueFormError);
      expect((e as IssueFormError).issues.map((i) => i.code)).toEqual(['ticker.chars', 'supply.zero']);
    }
    // a shared or look-alike ticker plans like any other (the warning is shown, nothing is refused)
    expect(planIssue(kob, form({ ticker: 'KR0N' }), opts({ registryTickers: ['KRON'] })).built).toBeDefined();
  });

  it('a mismatching signature is refused by finalize', () => {
    const plan = planIssue(kob, form(), opts());
    const wrong = signBuilt(plan.built, [SK]).map((s) => ({ ...s, signature: s.signature.replace(/^../, (b) => (b === '00' ? '01' : '00')) }));
    expect(() => kob.finalize(plan.built, wrong)).toThrow();
  });
});

describe('registry entry', () => {
  // structural check against registry/tokens.schema.json ($defs.token and $defs.display)
  const schema = JSON.parse(readFileSync(fileURLToPath(new URL('../../../registry/tokens.schema.json', import.meta.url)), 'utf8'));
  type Prop = { type?: string | string[]; enum?: unknown[]; const?: unknown; pattern?: string; minimum?: number; maximum?: number; minLength?: number; maxLength?: number; oneOf?: Prop[]; $ref?: string;
    properties?: Record<string, Prop>; required?: string[]; additionalProperties?: boolean };
  const resolve = (p: Prop): Prop => (p.$ref ? { ...resolve(schema.$defs[p.$ref.split('/').pop()!]), ...p, $ref: undefined } : p);
  function check(value: unknown, raw: Prop, path: string): void {
    const p = resolve(raw);
    if (p.oneOf) {
      expect(p.oneOf.some((alt) => { try { check(value, alt, path); return true; } catch { return false; } }), path).toBe(true);
      return;
    }
    if (p.const !== undefined) expect(value, path).toBe(p.const);
    if (p.enum) expect(p.enum, path).toContain(value);
    const types = p.type === undefined ? [] : Array.isArray(p.type) ? p.type : [p.type];
    if (types.length) {
      const actual = value === null ? 'null' : Number.isInteger(value) ? 'integer' : typeof value;
      expect(types.includes(actual) || (actual === 'integer' && types.includes('number')), `${path}: ${actual} not in ${types}`).toBe(true);
    }
    if (typeof value === 'string') {
      if (p.pattern) expect(new RegExp(p.pattern).test(value), `${path} matches ${p.pattern}`).toBe(true);
      if (p.minLength !== undefined) expect(value.length, path).toBeGreaterThanOrEqual(p.minLength);
      if (p.maxLength !== undefined) expect(value.length, path).toBeLessThanOrEqual(p.maxLength);
    }
    if (typeof value === 'number') {
      if (p.minimum !== undefined) expect(value, path).toBeGreaterThanOrEqual(p.minimum);
      if (p.maximum !== undefined) expect(value, path).toBeLessThanOrEqual(p.maximum);
    }
    const props = p.properties;
    if (props && value && typeof value === 'object') {
      const obj = value as Record<string, unknown>;
      for (const k of p.required ?? []) expect(obj, `${path}.${k} required`).toHaveProperty(k);
      for (const [k, v] of Object.entries(obj)) {
        if (p.additionalProperties === false) expect(Object.keys(props), `${path}.${k} allowed`).toContain(k);
        if (props[k]) check(v, props[k], `${path}.${k}`);
      }
    }
  }

  it('is the token facts in the shape of a registry/tokens.schema.json entry: unverified, no listing status', () => {
    const plan = planIssue(kob, form({ description: 'A test token', website: 'https://example.org', icon: 'ipfs://bafy' }), opts());
    const entry = registryEntryFromIssue(plan.token, plan.docs);
    expect(entry).toMatchObject({
      ticker: 'TEST', name: 'Test Token', family: 'kcc20', covenant_id: plan.token.covenantId, template_id: 'kcc20-ref-public-mint',
      extension_commitment: '00'.repeat(32), extension_class: 'fixed-supply-standard', decimals: 8,
      max_token_inputs: 3, max_token_outputs: 3, verified: false,
    });
    expect(entry).not.toHaveProperty('status');
    expect(entry.display).toMatchObject({ description: 'A test token', website: 'https://example.org', icon: 'ipfs://bafy' });
    // the declaration as made on chain (KOB's fields; facts the chain states itself, like the
    // supply, are not declared again)
    expect(entry.display!.kcc23).toEqual({ name: 'Test Token', symbol: 'TEST', decimals: 8, description: 'A test token', image: 'ipfs://bafy', website: 'https://example.org' });
    check(entry, schema.$defs.token, 'entry');
    // the template hash is the one the shipped registry pins for kcc20-ref-public-mint
    const registry = JSON.parse(readFileSync(fileURLToPath(new URL('../../../registry/tokens.json', import.meta.url)), 'utf8'));
    const tpl = registry.templates.find((t: { id: string }) => t.id === entry.template_id);
    expect(tpl.template_hash).toBe(plan.token.templateHash);
    expect([tpl.max_token_inputs, tpl.max_token_outputs]).toEqual([3, 3]);
  });

  it('the schema check itself rejects a wrong entry', () => {
    const plan = planIssue(kob, form(), opts());
    const entry = registryEntryFromIssue(plan.token, plan.docs);
    expect(() => check({ ...entry, verified: 'yes' }, schema.$defs.token, 'entry')).toThrow();
    expect(() => check({ ...entry, extra: 1 }, schema.$defs.token, 'entry')).toThrow();
    expect(() => check({ ...entry, covenant_id: 'ABC' }, schema.$defs.token, 'entry')).toThrow();
  });

  it('refuses docs that describe another token', () => {
    const a = planIssue(kob, form(), opts());
    const b = planIssue(kob, form({ ticker: 'OTHR' }), opts());
    expect(() => registryEntryFromIssue(a.token, b.docs)).toThrow(/does not describe/);
  });
});

describe("the token's X and Telegram accounts (declared on chain, and in the registry entry)", () => {
  it("takes a handle or the account's address and keeps the https:// address", () => {
    expect(socialUrl('x', '@kob_token')).toBe('https://x.com/kob_token');
    expect(socialUrl('x', 'https://twitter.com/kob_token/')).toBe('https://x.com/kob_token');
    expect(socialUrl('telegram', 'kobchat')).toBe('https://t.me/kobchat');
    expect(socialUrl('telegram', 'https://t.me/kob_chat')).toBe('https://t.me/kob_chat');
    for (const bad of ['http://x.com/a', '@has space', 'https://evil.com/x.com/a', '@' + 'a'.repeat(16)]) expect(socialUrl('x', bad), bad).toBeNull();
    expect(socialUrl('telegram', '@abc')).toBeNull(); // Telegram names are 5 to 32 characters
    expect(codes(form({ x: 'not a handle!' }))).toContain('x.invalid');
    expect(codes(form({ telegram: 'https://t.me/a' }))).toContain('telegram.invalid');
    expect(codes(form({ x: '@kob', telegram: '@kob_chat' }))).toEqual([]);
  });

  it('declares them on chain and puts them in the proposed registry entry; the token id commits to them', () => {
    const plain = planIssue(kob, form(), opts());
    const p = planIssue(kob, form({ x: '@kob', telegram: '@kob_chat' }), opts());
    expect(p.docs.registryEntry.display).toMatchObject({ x: 'https://x.com/kob', telegram: 'https://t.me/kob_chat' });
    expect(p.docs.metadata).toMatchObject({ x: 'https://x.com/kob', telegram: 'https://t.me/kob_chat' });
    expect(registryEntryFromIssue(p.token, p.docs).display).toMatchObject({ x: 'https://x.com/kob' });
    expect(p.declaration.json.endsWith(',"x":"https://x.com/kob","telegram":"https://t.me/kob_chat"}')).toBe(true);
    // the genesis payload names the states of its token outputs (KOBG, docs/spec/token-metadata.md
    // 3), not the declaration: that is the preparation's, and another declaration is another token
    expect(p.built.tx.payload).toMatch(/^4b4f4247010170[0-9a-f]{224}$/);
    expect(plain.built.tx.payload).toBe(p.built.tx.payload);
    expect(p.prep.tx.id).not.toBe(plain.prep.tx.id);
    expect(p.token.covenantId).not.toBe(plain.token.covenantId);
  });

  it('a declaration over the payload limit is a form error', () => {
    expect(limits.maxMetadataBytes).toBe(1024);
    expect(codes(form({ description: 'a'.repeat(400) }))).toEqual([]);
    expect(codes(form({ description: '\u00e9'.repeat(500) }))).toContain('metadata.too_large');
  });
});

describe('"After creation": a sale', () => {
  const sale = (over: Partial<SaleForm>): SaleForm => ({ ...defaultSaleForm(), ...over });

  it('sells on a curve created in the genesis: unbound, custody owned by the curve, signed and validated', () => {
    const plan = planIssue(kob, form({ supply: '1000000', sale: sale({ mode: 'curve' }) }), opts());
    const c = plan.curve!;
    expect(plan.sale).toMatchObject({ mode: 'curve', sell: 1_000_000n * 100_000_000n, keep: 0n, output: 0 });
    expect(plan.token.outputs).toHaveLength(1);
    expect(plan.token.outputs[0]).toMatchObject({ ownerScheme: 4, owner: c.covenantId, amount: (1_000_000n * 100_000_000n).toString() });
    expect(c.output).toBe(1);
    expect(c.custody).toBe(0);
    expect(c.state.kind).toBe('KobCurveAsk');
    expect(c.state.state).toMatchObject({ maker, tokenCovId: '0'.repeat(64), amountLeft: (1_000_000n * 100_000_000n).toString() });
    expect(c.state.state.table).toHaveLength(100);
    // the genesis declares both covenant groups
    expect(plan.built.covenants.map((x) => x.covenantId)).toEqual([plan.token.covenantId, c.covenantId]);
    expect(plan.built.tx.outputs[1]!.covenant?.covenantId).toBe(c.covenantId);
    expect(plan.sale!.curve!.numbers.total).toBeLessThanOrEqual(10_000n * KAS);
    // the default minimum fill: worth 10 KAS at the first level, at most one level
    const dm = kob.defaultMinFill(plan.sale!.sell, plan.sale!.curve!.table.table[0]!, 100_000_000n);
    expect(plan.sale!.curve!.minFill).toBe(dm < plan.sale!.curve!.table.levelSize ? dm : plan.sale!.curve!.table.levelSize);
    signAndValidate(plan);
  });

  it('keeps a share in a separate wallet output (supply x keep%)', () => {
    const plan = planIssue(kob, form({ supply: '1000000', sale: sale({ mode: 'curve', keepPct: '10', levels: '50', totalKas: '500', multiple: '2' }) }), opts());
    expect(plan.token.outputs.map((o) => [o.ownerScheme, o.amount])).toEqual([
      [4, (900_000n * 100_000_000n).toString()],
      [0, (100_000n * 100_000_000n).toString()],
    ]);
    expect(plan.token.outputs[1]!.owner).toBe(maker);
    expect(plan.curve!.state.state.table).toHaveLength(50);
    signAndValidate(plan);
  });

  it('sells on a chromatic curve: the genesis curve holds the protocol chromatic table', () => {
    const plan = planIssue(kob, form({ supply: '1000000', sale: sale({ mode: 'curve', shape: 'chromatic', octaves: '3', keepPct: '10' }) }), opts());
    const sell = 900_000n * 100_000_000n;
    const want = curveTable(kob, { amount: sell, levels: 37, total: 10_000n * KAS, multipleMilli: 5000n, scale: 100_000_000n, shape: 'chromatic', octaves: 3 });
    expect(plan.curve!.state.state.table).toEqual(want.table.map(String));
    expect(plan.curve!.state.state.levelSize).toBe(want.levelSize.toString());
    expect(plan.sale!.curve!.numbers).toMatchObject({ levels: 37, first: want.table[0], last: want.table[0]! << 3n });
    signAndValidate(plan);
  });

  it('sells at one price: the wallet output for sale and the kept one, no curve', () => {
    const plan = planIssue(kob, form({ supply: '1000', sale: sale({ mode: 'ask', keepPct: '25', price: '2' }) }), opts());
    expect(plan.curve).toBeUndefined();
    expect(plan.sale).toMatchObject({ mode: 'ask', sell: 750n * 100_000_000n, keep: 250n * 100_000_000n, output: 0, price: 2n * KAS, total: 1500n * KAS });
    expect(plan.token.outputs.map((o) => [o.owner, o.ownerScheme, o.amount])).toEqual([
      [maker, 0, (750n * 100_000_000n).toString()],
      [maker, 0, (250n * 100_000_000n).toString()],
    ]);
    signAndValidate(plan);
  });

  it('caps the default minimum fill of a small curve at one level (else no fill could take it)', () => {
    const plan = planIssue(kob, form({ supply: '1000000', sale: sale({ mode: 'curve', totalKas: '200' }) }), opts());
    expect(plan.sale!.curve!.minFill).toBe(plan.sale!.curve!.table.levelSize);
    signAndValidate(plan);
  });

  it('refuses a sale that leaves nothing to sell', () => {
    expect(() => planIssue(kob, form({ supply: '1000', sale: sale({ mode: 'curve', keepPct: '100' }) }), opts())).toThrow(IssueFormError);
  });
});
