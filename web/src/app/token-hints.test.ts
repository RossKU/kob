// Tests that the signer frame's token labels name the token of a buy too.
//
// A KobBid holds none of its token, so the transaction's token inputs and outputs do not name it.
// The frame must not show "Token 55aac2b5…773e07bf" or "Minimum fill ... base units (unknown
// token)".
import { describe, expect, it } from 'vitest';
import type { TokenInfo, TokenRegistry } from '../kob/registry';
import { goldenRequest } from '../testing/golden';
import { CARRIER, MAKER_PK, MAKER_SK, TOKEN_COV_ID, sendTokensRequest, tokenState } from '../testing/token-fixtures';
import { kob } from '../testing/wallet-fixtures';
import { summarize } from '../signer/summary';
import { adoptDeclaration, noteTokenProgram, resetDeclarationsForTests } from '../data/token-declarations';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import { emptyIssueForm, planIssue } from '../kob/issue';
import { createSignerCore } from '../signer/core';
import { SIGNER_PROTOCOL, parseAppMessage } from '../signer/protocol';
import { signerLaunchProofs, signerRegistryTable, signerTokenHints } from './token-hints';

const registry: TokenRegistry = {
  network: '', templates: [], templateChecks: [], tokens: [],
  byCovenantId: new Map([[TOKEN_COV_ID, { covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 3 } as unknown as TokenInfo]]),
};

describe('signerTokenHints', () => {
  it("names a buy's token (no token moves) and a sell's; without the maker only the moved tokens", () => {
    const bid = kob.build(goldenRequest('create.bid', MAKER_PK));
    expect(bid.tx.outputs.some((o) => o.covenant?.covenantId === TOKEN_COV_ID)).toBe(false);
    const hints = signerTokenHints(kob, bid, MAKER_PK, registry);
    expect(hints).toEqual([{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 3 }]);
    // the frame then names the token and its minimum fill in tokens
    const s = summarize(kob, bid, MAKER_PK, hints);
    expect(s.orders[0]!.token).toContain('EXKCC');
    expect(s.orders[0]!.rows.map((r) => r.value).join(' ')).not.toContain('unknown token');
    expect(signerTokenHints(kob, bid, null, registry)).toEqual([]);
    const ask = kob.build(goldenRequest('create.ask', MAKER_PK));
    expect(signerTokenHints(kob, ask, null, registry).map((h) => h.ticker)).toEqual(['EXKCC']);
  });
});

/** What the frame says of the prices of a token in smallest units. */
const PER_SCALE = 'Its prices are per the number of smallest units that the price scale of the order names';

describe('signerTokenHints: a token the registry does not list (never "base units")', () => {
  const empty: TokenRegistry = { network: '', templates: [], templateChecks: [], tokens: [], byCovenantId: new Map() };
  // the page's localStorage (the test runs in node): what the issuing browser remembered
  const m = new Map<string, string>();
  const g = globalThis as unknown as { localStorage?: unknown };
  g.localStorage = { getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v), removeItem: (k: string) => void m.delete(k), clear: () => m.clear() };
  const store = (entries: Record<string, unknown>) => m.set('kob.issuedDecimals.v1', JSON.stringify({ 'testnet-10': entries }));

  it('hints the issuing browser\'s ticker and decimals (unverified), else the assumed 8 decimals without a ticker; never an order covenant', () => {
    const ask = kob.build(goldenRequest('create.ask', MAKER_PK));
    m.clear();
    const assumed = signerTokenHints(kob, ask, MAKER_PK, empty, 'testnet-10');
    expect(assumed).toEqual([{ covenantId: TOKEN_COV_ID, ticker: '', decimals: 0, source: 'assumed' }]);
    // The frame names it by its covenant id and says its amounts in smallest units, its prices per
    // the scale the order names.
    const a = summarize(kob, ask, MAKER_PK, assumed);
    expect(a.orders[0]!.token).toBe(`${TOKEN_COV_ID} (raw amounts: nothing this signer verified states its decimals). ${PER_SCALE}`);
    expect(a.orders[0]!.rows.map((r) => r.value).join(' ')).not.toMatch(/base units/);
    store({ [TOKEN_COV_ID]: { decimals: 3, ticker: 'XYZ', name: 'Xyz' } });
    const issued = signerTokenHints(kob, ask, MAKER_PK, empty, 'testnet-10');
    expect(issued).toEqual([{ covenantId: TOKEN_COV_ID, ticker: 'XYZ', decimals: 3, source: 'issued' }]);
    expect(summarize(kob, ask, MAKER_PK, issued).orders[0]!.token).toBe(`${TOKEN_COV_ID} (raw amounts: nothing this signer verified states its decimals) the app calls it XYZ, 3 decimals by the app's word (not verified by this signer). ${PER_SCALE}`);
    // a registry entry wins over the issuing browser's record
    expect(signerTokenHints(kob, ask, MAKER_PK, registry, 'testnet-10')).toEqual([{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 3 }]);
    m.clear();
  });

  it('a token of a program with default decimals: no ticker, its decimals and their source (KaspaRocket convention); the frame does not take them and reads the order in smallest units', () => {
    const ask = kob.build(goldenRequest('create.ask', MAKER_PK));
    m.clear();
    resetDeclarationsForTests();
    noteTokenProgram('mainnet', TOKEN_COV_ID, 'KaspaRocketToken11458');
    const hints = signerTokenHints(kob, ask, MAKER_PK, empty, 'mainnet');
    expect(hints).toEqual([{ covenantId: TOKEN_COV_ID, ticker: '', decimals: 3, source: 'program', convention: 'KaspaRocket convention' }]);
    expect(summarize(kob, ask, MAKER_PK, hints).orders[0]!.token).toBe(`${TOKEN_COV_ID} (raw amounts: nothing this signer verified states its decimals) 3 decimals by the app's word (not verified by this signer). ${PER_SCALE}`);
    resetDeclarationsForTests();
  });
});

describe('signerRegistryTable: the registry table sent to the signer frame', () => {
  it('is the registry file\'s tokens (covenant id, ticker, decimals), not the open-list tokens the app adds at run time', () => {
    const file = { covenantId: 'a'.repeat(64), ticker: 'FILE', decimals: 4 } as unknown as TokenInfo;
    const open = { covenantId: 'b'.repeat(64), ticker: 'OPEN', decimals: 8, openList: true } as unknown as TokenInfo;
    const reg: TokenRegistry = { network: '', templates: [], templateChecks: [], tokens: [file, open], byCovenantId: new Map() };
    expect(signerRegistryTable(reg)).toEqual([{ covenantId: 'a'.repeat(64), ticker: 'FILE', decimals: 4 }]);
  });
});

describe('signerLaunchProofs: the proofs this page verified go to the frame, which verifies them again', () => {
  const NET = 'testnet-10';
  const empty: TokenRegistry = { network: '', templates: [], templateChecks: [], tokens: [], byCovenantId: new Map() };
  const plan = planIssue(kob, { ...emptyIssueForm(), name: 'Nacho Coin', ticker: 'NACHO', decimals: 8, supply: '1000', description: 'on chain' }, {
    funding: [{ transactionId: '0c'.repeat(32), index: 0, amount: (500n * 100_000_000n).toString(), blockDaaScore: '1', pubkey: MAKER_PK }],
    maker: MAKER_PK,
    network: NET,
  });
  const cov = plan.token.covenantId;
  const utxo = (n: number, amount: bigint, index = 1) => ({ transactionId: n.toString(16).padStart(2, '0').repeat(32), index, amount: CARRIER, blockDaaScore: '500', covenantId: cov, state: tokenState(amount, MAKER_PK, plan.token.extensionCommitment) });
  const send = () => kob.build({ ...sendTokensRequest({ tokens: [utxo(1, 10n ** 12n), utxo(2, 5000n, 2)], amount: 10n ** 12n }), token: { covenantId: cov, program: plan.token.program } });

  it('none before the page verified a declaration, the proof after; never one of another token', () => {
    resetDeclarationsForTests();
    expect(signerLaunchProofs(kob, send(), MAKER_PK, NET)).toBeUndefined();
    expect(adoptDeclaration(kob, NET, cov, plan.docs.launchProof, null, false)).not.toBeNull();
    expect(signerLaunchProofs(kob, send(), MAKER_PK, NET)).toEqual({ [cov]: plan.docs.launchProof });
    expect(signerLaunchProofs(kob, send(), MAKER_PK, 'mainnet')).toBeUndefined();
    expect(signerLaunchProofs(kob, kob.build(goldenRequest('create.ask', MAKER_PK)), MAKER_PK, NET)).toBeUndefined();
    resetDeclarationsForTests();
  });

  it('the frame shows the declared ticker and decimals from them, and raw amounts without them', () => {
    resetDeclarationsForTests();
    adoptDeclaration(kob, NET, cov, plan.docs.launchProof, null, false);
    const core = createSignerCore({ sdk: loadKaspaSdkNode(), kob, post: () => undefined });
    core.importKey(MAKER_SK);
    const b = send();
    const declarations = signerLaunchProofs(kob, b, MAKER_PK, NET);
    const req = core.receive(parseAppMessage(structuredClone({ p: SIGNER_PROTOCOL, type: 'sign', id: 'p1', built: b, tokens: signerTokenHints(kob, b, MAKER_PK, empty, NET), declarations }))!)!;
    expect(req.summary.lines.find((l) => l.label.startsWith(cov))).toMatchObject({ label: `${cov} (NACHO, 8 decimals, from its declaration, verified by this signer)`, value: '−10000 NACHO' });
    core.reject('p1');
    const bare = core.receive(parseAppMessage(structuredClone({ p: SIGNER_PROTOCOL, type: 'sign', id: 'p2', built: b, tokens: signerTokenHints(kob, b, MAKER_PK, empty, NET) }))!)!;
    expect(bare.summary.lines.find((l) => l.label.startsWith(cov))).toMatchObject({
      label: `${cov} (raw amounts: nothing this signer verified states its decimals) the app calls it NACHO, 8 decimals by the app's word (not verified by this signer)`,
      value: '−1000000000000 smallest units',
    });
    resetDeclarationsForTests();
  });
});
