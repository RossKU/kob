// A token's amounts in the signer frame are scaled, and its ticker is a unit, only from what the
// frame verified itself: a row of the token table built into it, or a declaration whose launch
// proof it verified. Anything the app names (a declared, issued, program or scale hint) is said as
// the app's word, and the amounts stay in smallest units. The cases are a hostile app's: it builds
// a send of many more base units than the user asked for and names decimals that would make it
// read as little.
import { describe, expect, it } from 'vitest';
import { createSignerCore } from './core';
import { SIGNER_PROTOCOL, parseAppMessage, type SignerToApp } from './protocol';
import type { RegistryRow } from './table';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import { emptyIssueForm, planIssue, type IssuePlan } from '../kob/issue';
import type { BuiltTx, Hex } from '../kob/types';
import { CARRIER, MAKER_PK, MAKER_SK, OTHER_PK, TOKEN_COV_ID, keyUtxo, sendTokensRequest, tokenState, tokenUtxo } from '../testing/token-fixtures';
import { kob } from '../testing/wallet-fixtures';
import { goldenRequest } from '../testing/golden';

const sdk = loadKaspaSdkNode();
const P = SIGNER_PROTOCOL;
const ID = TOKEN_COV_ID;
/** The pinned table: the token of the sends, 3 decimals. */
const TABLE: RegistryRow[] = [{ covenantId: ID, ticker: 'EXKCC', decimals: 3 }];
/** A pinned table that does not list it. */
const OTHER_TABLE: RegistryRow[] = [{ covenantId: 'ab'.repeat(32), ticker: 'OTHER', decimals: 8 }];
/** What leaves: 10^12 base units, which the app would like read as 1. */
const MANY = 10n ** 12n;

function setup(rows: RegistryRow[] = TABLE) {
  const sent: SignerToApp[] = [];
  const core = createSignerCore({ sdk, kob, post: (m) => sent.push(structuredClone(m)), table: rows });
  core.importKey(MAKER_SK);
  const send = (m: Record<string, unknown>) => {
    const parsed = parseAppMessage(structuredClone({ p: P, ...m }));
    expect(parsed, 'the message parses').not.toBeNull();
    return core.receive(parsed!);
  };
  return { core, sent, send };
}

/** A plain send of `MANY` base units of the fixture token to another key; every input is signed. */
const bigSend = (): BuiltTx => kob.build(sendTokensRequest({ tokens: [tokenUtxo(1, MANY), tokenUtxo(2, 5000n, 2)], amount: MANY }));

const lines = (r: { summary: { lines: { label: string; value: string }[] } } | null) => (r ? r.summary.lines.map((l) => `${l.label}: ${l.value}`) : []);
const tokenLines = (r: Parameters<typeof lines>[0]) => lines(r).filter((l) => l.startsWith(ID));

describe('the frame scales a token only from what it verified', () => {
  it("a listed token whose table the app withholds, with a declared hint of other decimals: the frame's own table's 3 decimals", () => {
    const c = setup();
    const r = c.send({ type: 'sign', id: 'w1', built: bigSend(), tokens: [{ covenantId: ID, ticker: 'EXKCC', decimals: 12, source: 'declared' }] });
    const name = `${ID} (EXKCC, 3 decimals, from the pinned token table)`;
    expect(tokenLines(r)).toEqual([`${name}: −1000000000 EXKCC`, `${name} to other keys: 1000000000 EXKCC to the key ${OTHER_PK}`]);
    expect(lines(r).join('\n')).not.toMatch(/(^|[^0-9])1 EXKCC|declared on chain|from its declaration/);
  });

  it('the same send with the pinned table: the table\'s 3 decimals, whatever the hint says', () => {
    const c = setup();
    const r = c.send({ type: 'sign', id: 'w2', built: bigSend(), tokens: [{ covenantId: ID, ticker: 'EXKCC', decimals: 12, source: 'declared' }], registry: TABLE });
    const name = `${ID} (EXKCC, 3 decimals, from the pinned token table)`;
    expect(tokenLines(r)).toEqual([`${name}: −1000000000 EXKCC`, `${name} to other keys: 1000000000 EXKCC to the key ${OTHER_PK}`]);
  });

  it('a token the pinned table does not list, under each source the app can name: raw amounts', () => {
    const raw = `${ID} (raw amounts: nothing this signer verified states its decimals)`;
    const cases: [Record<string, unknown>, string][] = [
      [{ ticker: 'NACHO', decimals: 12, source: 'declared' }, `${raw} the app calls it NACHO, 12 decimals by the app's word (not verified by this signer)`],
      [{ ticker: 'MINE', decimals: 12, source: 'issued' }, `${raw} the app calls it MINE, 12 decimals by the app's word (not verified by this signer)`],
      [{ ticker: '', decimals: 12, source: 'program', convention: 'declared on chain' }, `${raw} 12 decimals by the app's word (not verified by this signer)`],
      [{ ticker: '', decimals: 12, source: 'scale', appName: 'TUSD' }, `${raw} the app calls it TUSD, 12 decimals by the app's word (not verified by this signer)`],
      [{ ticker: '', decimals: 0, source: 'assumed', appName: 'TUSD' }, `${raw} the app calls it TUSD (not verified by this signer)`],
      [{ ticker: 'EXKCC', decimals: 12 }, raw],
    ];
    for (const [hint, name] of cases) {
      for (const rows of [undefined, OTHER_TABLE]) {
        const c = setup(OTHER_TABLE);
        const r = c.send({ type: 'sign', id: 'u1', built: bigSend(), tokens: [{ covenantId: ID, ...hint }], ...(rows ? { registry: rows } : {}) });
        expect(tokenLines(r), JSON.stringify([hint, !!rows])).toEqual([`${name}: −1000000000000 smallest units`, `${name} to other keys: 1000000000000 smallest units to the key ${OTHER_PK}`]);
      }
    }
  });

  it('a scale hint with no order in the transaction states no scale', () => {
    const c = setup(OTHER_TABLE);
    const r = c.send({ type: 'sign', id: 's1', built: bigSend(), tokens: [{ covenantId: ID, ticker: '', decimals: 12, source: 'scale' }] });
    expect(lines(r).join('\n')).not.toContain('from its price scale');
    expect(tokenLines(r)[0]).toBe(`${ID} (raw amounts: nothing this signer verified states its decimals) 12 decimals by the app's word (not verified by this signer): −1000000000000 smallest units`);
  });

  it('a scale hint next to an order of another scale: neither names the decimals, the order reads in smallest units', () => {
    const c = setup(OTHER_TABLE);
    const ask = kob.build(goldenRequest('create.ask', MAKER_PK));
    const r = c.send({ type: 'sign', id: 's2', built: ask, tokens: [{ covenantId: ID, ticker: '', decimals: 12, source: 'scale' }] });
    expect(r!.summary.orders[0]!.token).toBe(`${ID} (raw amounts: nothing this signer verified states its decimals) 12 decimals by the app's word (not verified by this signer). Its prices are per the number of smallest units that the price scale of the order names`);
    expect(r!.summary.orders[0]!.rows.find((x) => x.label === 'Amount')!.value).toBe('10000 smallest units');
    expect(r!.summary.problems).toBe(0);
  });

  it('a pinned ticker that reads as KAS is never a unit', () => {
    const rows: RegistryRow[] = [{ covenantId: ID, ticker: 'KAS', decimals: 3 }];
    const c = setup(rows);
    const r = c.send({ type: 'sign', id: 'k1', built: bigSend(), tokens: [{ covenantId: ID, ticker: 'KAS', decimals: 3 }], registry: rows });
    const name = `${ID} (token, 3 decimals, from the pinned token table)`;
    expect(tokenLines(r)).toEqual([`${name}: −1000000000 token`, `${name} to other keys: 1000000000 token to the key ${OTHER_PK}`]);
  });

  it('the app\'s decimals out of range refuse the message', () => {
    for (const decimals of [19, -1, 1.5]) {
      expect(parseAppMessage({ p: P, type: 'sign', id: 'b1', built: bigSend(), tokens: [{ covenantId: ID, ticker: 'EXKCC', decimals }] })).toBeNull();
    }
  });
});

describe('a declaration the frame verifies from its launch proof', () => {
  const issue = (ticker: string, decimals: number): IssuePlan =>
    planIssue(kob, { ...emptyIssueForm(), name: 'Nacho Coin', ticker, decimals, supply: '1000', description: 'on chain' }, {
      funding: [{ transactionId: '0c'.repeat(32), index: 0, amount: (500n * 100_000_000n).toString(), blockDaaScore: '1', pubkey: MAKER_PK }],
      maker: MAKER_PK,
      network: 'testnet-10',
    });
  const plan = issue('NACHO', 8);
  const cov: Hex = plan.token.covenantId;
  const utxo = (n: number, amount: bigint, index = 1) => ({ transactionId: n.toString(16).padStart(2, '0').repeat(32), index, amount: CARRIER, blockDaaScore: '500', covenantId: cov, state: tokenState(amount, MAKER_PK, plan.token.extensionCommitment) });
  const send = (): BuiltTx =>
    kob.build({ ...sendTokensRequest({ tokens: [utxo(1, MANY), utxo(2, 5000n, 2)], amount: MANY, funding: [keyUtxo(3)] }), token: { covenantId: cov, program: plan.token.program } });
  const proof = () => JSON.parse(JSON.stringify(plan.docs.launchProof)) as Record<string, unknown>;
  const declared = (r: Parameters<typeof lines>[0]) => lines(r).filter((l) => l.startsWith(cov));

  it('a valid proof: the declared ticker and decimals, said as verified', () => {
    const c = setup();
    // the app's hint says 12 decimals; the declaration says 8, and wins
    const r = c.send({ type: 'sign', id: 'd1', built: send(), tokens: [{ covenantId: cov, ticker: 'NACHO', decimals: 12, source: 'declared' }], declarations: { [cov]: proof() } });
    const name = `${cov} (NACHO, 8 decimals, from its declaration, verified by this signer)`;
    expect(declared(r)).toEqual([`${name}: −10000 NACHO`, `${name} to other keys: 10000 NACHO to the key ${OTHER_PK}`]);
    // with no hint at all
    const c2 = setup();
    expect(declared(c2.send({ type: 'sign', id: 'd2', built: send(), tokens: [], declarations: { [cov]: proof() } }))[0]).toBe(`${name}: −10000 NACHO`);
  });

  it('a declared ticker that the table gives another token is no unit, and the token is said not to be the listed one (finding R20A-2)', () => {
    const c = setup([...TABLE, { covenantId: 'ab'.repeat(32), ticker: 'NACHO', decimals: 8 }]);
    const r = c.send({ type: 'sign', id: 'd4', built: send(), tokens: [{ covenantId: cov, ticker: 'NACHO', decimals: 8, source: 'declared' }], declarations: { [cov]: proof() } });
    const name = `${cov} (8 decimals, from its declaration, verified by this signer. It declares the ticker NACHO, but it is not the listed NACHO)`;
    expect(declared(r)).toEqual([`${name}: −10000 token`, `${name} to other keys: 10000 token to the key ${OTHER_PK}`]);
  });

  it('a listed token whose verified declaration states other decimals: the table is used and the declaration is said (finding R20A-4)', () => {
    const c = setup([{ covenantId: cov, ticker: 'NACHO', decimals: 6 }]);
    const r = c.send({ type: 'sign', id: 'd5', built: send(), tokens: [], declarations: { [cov]: proof() } });
    const name = `${cov} (NACHO, 6 decimals, from the pinned token table. Its declaration, verified by this signer, states 8 decimals, and the table is used)`;
    expect(declared(r)).toEqual([`${name}: −1000000 NACHO`, `${name} to other keys: 1000000 NACHO to the key ${OTHER_PK}`]);
    expect(r!.summary.problems).toBe(0);
  });

  it('without the proof the same token is raw', () => {
    const c = setup();
    const r = c.send({ type: 'sign', id: 'd3', built: send(), tokens: [{ covenantId: cov, ticker: 'NACHO', decimals: 8, source: 'declared' }] });
    expect(declared(r)[0]).toBe(`${cov} (raw amounts: nothing this signer verified states its decimals) the app calls it NACHO, 8 decimals by the app's word (not verified by this signer): −1000000000000 smallest units`);
  });

  it('a forged proof, or one given for another covenant id, refuses the request', () => {
    const forged = proof();
    (forged.preparation as Record<string, unknown>).payload = `00${Buffer.from('{"name":"Nacho Coin","symbol":"NACHO","decimals":12}').toString('hex')}`;
    const otherId = proof();
    otherId.covenantId = 'ee'.repeat(32);
    for (const declarations of [{ [cov]: forged }, { [cov]: otherId }, { ['ee'.repeat(32)]: proof() }, { [cov]: { not: 'a proof' } }]) {
      const c = setup();
      expect(c.send({ type: 'sign', id: 'f1', built: send(), tokens: [{ covenantId: cov, ticker: 'NACHO', decimals: 12, source: 'declared' }], declarations })).toBeNull();
      expect(c.core.pending()).toBeNull();
      expect(c.sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'f1', reason: 'invalid' });
    }
  });

  it('an update with a forged proof is not shown; the screen keeps what it verified', () => {
    const c = setup();
    const first = c.send({ type: 'sign', id: 'v1', built: send(), tokens: [], declarations: { [cov]: proof() } })!;
    const forged = proof();
    (forged.preparation as Record<string, unknown>).payload = `00${Buffer.from('{"name":"Nacho Coin","symbol":"NACHO","decimals":12}').toString('hex')}`;
    expect(c.send({ type: 'update', id: 'v1', built: send(), tokens: [], declarations: { [cov]: forged } })).toBeNull();
    expect(c.core.pending()!.summary).toBe(first.summary);
  });

  it('a declaration whose ticker reads as KAS gives its decimals, never the ticker as a unit', () => {
    const p = issue('KAS', 8);
    const c = setup();
    const id = p.token.covenantId;
    const u = (n: number, amount: bigint, index = 1) => ({ transactionId: n.toString(16).padStart(2, '0').repeat(32), index, amount: CARRIER, blockDaaScore: '500', covenantId: id, state: tokenState(amount, MAKER_PK, p.token.extensionCommitment) });
    const b = kob.build({ ...sendTokensRequest({ tokens: [u(1, MANY), u(2, 5000n, 2)], amount: MANY }), token: { covenantId: id, program: p.token.program } });
    const r = c.send({ type: 'sign', id: 'k2', built: b, tokens: [], declarations: { [id]: JSON.parse(JSON.stringify(p.docs.launchProof)) } });
    expect(lines(r).find((l) => l.startsWith(id))).toBe(`${id} (8 decimals, from its declaration, verified by this signer): −10000 token`);
  });

  it('the proofs are bounded: too many, or a key that is not a covenant id, refuse the message', () => {
    const base = { p: P, type: 'sign', id: 'n1', built: send(), tokens: [] };
    expect(parseAppMessage({ ...base, declarations: Object.fromEntries(Array.from({ length: 17 }, (_, i) => [i.toString(16).padStart(64, '0'), proof()])) })).toBeNull();
    expect(parseAppMessage({ ...base, declarations: { NACHO: proof() } })).toBeNull();
    expect(parseAppMessage({ ...base, declarations: { [cov]: 'text' } })).toBeNull();
    expect(parseAppMessage({ ...base, declarations: {} })).toBeNull();
    expect(parseAppMessage({ ...base, declarations: { [cov]: { pad: 'x'.repeat(1_000_001) } } })).toBeNull();
    expect(parseAppMessage({ ...base, declarations: { [cov]: proof() } })).not.toBeNull();
  });
});

describe('the creation screen', () => {
  it('a declared symbol that reads as KAS is no unit of the amounts created (finding R20A-3)', async () => {
    const { genesisClaimOf } = await import('../wallet/create');
    const funding = [{ transactionId: '0c'.repeat(32), index: 0, amount: (500n * 100_000_000n).toString(), blockDaaScore: '1', pubkey: MAKER_PK }];
    const plan = planIssue(kob, { ...emptyIssueForm(), name: 'Not Kaspa', ticker: 'KAS', decimals: 8, supply: '1000', description: 'on chain' }, { funding, maker: MAKER_PK, network: 'testnet-10' });
    const c = setup();
    const r = c.send({ type: 'sign', id: 'c1', built: plan.built, prep: plan.prep, genesis: genesisClaimOf(plan.token), tokens: [] })!;
    const shown = Object.fromEntries(r.summary.lines.map((l) => [l.label, l.value]));
    expect(shown['Ticker (recorded on chain)']).toBe('KAS');
    expect(shown['Total supply']).toBe('1000 token');
    expect(shown['To you']).toBe('+1000 token');
    expect(r.summary.lines.map((l) => l.value).join('\n')).not.toContain('1000 KAS');
  });
});
