import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createSignerCore, SignerKeyError } from './core';
import { RETIME_MAX_COUNT } from './retime';
import { SIGNER_PROTOCOL, parseAppMessage, parseSignerMessage, type SignerToApp } from './protocol';
import { creationSummary, summarize, summaryLines } from './summary';
import { tableHash, type RegistryRow } from './table';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import { MAKER_PK, MAKER_SK, OTHER_SK, TOKEN_COV_ID, sendTokensRequest } from '../testing/token-fixtures';
import { assertConsensusValid, buildCancel, buildSend, kob } from '../testing/wallet-fixtures';
import { FEE_ABSOLUTE_MAX, decodeSigning } from '../kob/decode';
import type { BuiltTx } from '../kob/types';
import type { PrevTxs } from '../kob/prev-tx';
import { goldenRequest } from '../testing/golden';
import { buildWithPrevTxs, forgedPrevTxs, unsignedInputs } from '../testing/prev-tx-fixtures';
import { planOrder } from '../kob/plan';
import { MAKER_SK as FIXTURE_SK, level } from '../testing/fixtures';
import { buildIntent } from '../ui/ticket/form-state';
import { CTX, TOKEN, form, ticketEnv } from '../ui/ticket/ticket-fixtures';

const sdk = loadKaspaSdkNode();
const P = SIGNER_PROTOCOL;
// the registry table the bundle pins (table.ts) and the app sends: the listed token of these
// requests
// the golden orders of this token quote per 10^3 base units: the table says 3 decimals, as an honest one would
const TABLE: RegistryRow[] = [{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 3 }];
const PINNED = tableHash(TABLE);

function setup() {
  const sent: SignerToApp[] = [];
  const core = createSignerCore({ sdk, kob, post: (m) => sent.push(structuredClone(m)), registryHash: PINNED });
  // every message crosses a structured clone and the app's parser, as through postMessage
  const app = () => sent.map((m) => parseSignerMessage(m));
  const send = (m: Record<string, unknown>) => core.receive(parseAppMessage(structuredClone({ p: P, ...m }))!);
  return { core, sent, app, send };
}

const signReq = (built: BuiltTx, id = 'r1', prevTxs?: PrevTxs) => ({ type: 'sign' as const, id, built, tokens: [{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 3 }], registry: TABLE, ...(prevTxs && Object.keys(prevTxs).length > 0 ? { prevTxs } : {}) });

describe('signer core: the key', () => {
  it('derives the x-only public key and announces only that', () => {
    const { core, sent } = setup();
    expect(core.importKey(MAKER_SK)).toBe(MAKER_PK);
    expect(core.pubkey()).toBe(MAKER_PK);
    expect(sent).toEqual([{ p: P, type: 'connected', pubkey: MAKER_PK }]);
    // 0x prefix, upper case and surrounding blanks are accepted
    const b = setup();
    expect(b.core.importKey(`  0x${MAKER_SK.toUpperCase()}\n`)).toBe(MAKER_PK);
  });

  it('refuses a key that does not parse, without echoing it', () => {
    for (const bad of ['', 'zz'.repeat(32), MAKER_SK.slice(2), MAKER_SK + '00', '00'.repeat(32), 'ff'.repeat(32), `${MAKER_SK} ${MAKER_SK}`]) {
      const { core, sent } = setup();
      let err: unknown;
      try {
        core.importKey(bad);
      } catch (e) {
        err = e;
      }
      expect(err, bad).toBeInstanceOf(SignerKeyError);
      if (bad.length >= 8) expect((err as Error).message).not.toContain(bad.slice(2, 10));
      expect(core.hasKey()).toBe(false);
      expect(sent).toEqual([]);
    }
  });

  it('forget frees the key: no signature afterwards, the app is told', () => {
    const { core, sent, send } = setup();
    core.importKey(MAKER_SK);
    send({ type: 'forget' });
    expect(core.hasKey()).toBe(false);
    expect(core.pubkey()).toBeNull();
    expect(sent.at(-1)).toEqual({ p: P, type: 'forgotten' });
    expect(send(signReq(buildSend()))).toBeNull();
    expect(sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'r1', reason: 'no-key' });
  });
});

describe('signer core: signing', () => {
  it('a request alone signs nothing; the approval signs exactly the requested inputs and the result is consensus-valid', () => {
    // the cancel's custody input is unsigned: it comes with its previous transaction
    for (const request of [sendTokensRequest(), goldenRequest('cancel.ask', MAKER_PK)]) {
      const { core, sent, app, send } = setup();
      core.importKey(MAKER_SK);
      const { built, prevTxs } = buildWithPrevTxs(kob, request);
      const req = send(signReq(built, 'r1', prevTxs));
      expect(req!.summary.problemCodes).toEqual([]);
      expect(req?.id).toBe('r1');
      expect(req!.summary.lines.length).toBeGreaterThan(0);
      expect(sent.filter((m) => m.type === 'signed')).toEqual([]); // nothing without the user's click
      expect(core.approve('other-id')).toBe(false);
      expect(core.approve('r1')).toBe(true);
      const signed = app().at(-1)!;
      expect(signed.type).toBe('signed');
      const sigs = (signed as Extract<SignerToApp, { type: 'signed' }>).signatures;
      expect(sigs.map((s) => s.inputIndex)).toEqual(built.sign.map((s) => s.inputIndex));
      assertConsensusValid(built, sigs); // finalize verifies each against kob-wasm's digest, the script engine runs the result
      expect(core.approve('r1')).toBe(false); // one approval, one answer
    }
  });

  it('refuses a request for another key, a second request while one is open, and a forged digest', () => {
    const { core, sent, send } = setup();
    core.importKey(OTHER_SK);
    expect(send(signReq(buildSend()))).toBeNull();
    expect(sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'r1', reason: 'invalid' });

    const b = setup();
    b.core.importKey(MAKER_SK);
    expect(b.send(signReq(buildSend(), 'a'))).not.toBeNull();
    expect(b.send(signReq(buildSend(), 'b'))).toBeNull();
    expect(b.sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'b', reason: 'busy' });

    // the app claims another digest than the transaction has: the signature over the real one does
    // not verify against it, nothing is returned
    const c = setup();
    c.core.importKey(MAKER_SK);
    const forged = buildSend();
    forged.sign[0]!.sighash = '11'.repeat(32);
    c.send(signReq(forged));
    expect(c.core.approve('r1')).toBe(false);
    expect(c.sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'r1', reason: 'invalid' });
  });

  it('reject and cancel drop the request with a neutral answer', () => {
    const { core, sent, send } = setup();
    core.importKey(MAKER_SK);
    send(signReq(buildSend()));
    core.reject('r1');
    expect(sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'r1', reason: 'user' });
    expect(core.approve('r1')).toBe(false);
    send(signReq(buildSend(), 'r2'));
    send({ type: 'cancel', id: 'r2' });
    expect(sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'r2', reason: 'cancelled' });
    expect(core.pending()).toBeNull();
  });
});

describe('signer core: no storage, no key in any message', () => {
  const touched: string[] = [];
  const fakeStorage = (name: string) =>
    new Proxy({}, { get: (_t, p) => (touched.push(`${name}.${String(p)}`), () => null), set: (_t, p) => (touched.push(`${name}.${String(p)}=`), true) });
  const saved: Record<string, PropertyDescriptor | undefined> = {};
  const names = ['localStorage', 'sessionStorage', 'indexedDB', 'caches', 'document'] as const;
  beforeEach(() => {
    touched.length = 0;
    for (const n of names) saved[n] = Object.getOwnPropertyDescriptor(globalThis, n);
    for (const n of ['localStorage', 'sessionStorage', 'indexedDB', 'caches'] as const) Object.defineProperty(globalThis, n, { configurable: true, get: () => fakeStorage(n) });
    Object.defineProperty(globalThis, 'document', {
      configurable: true,
      value: { get cookie() { touched.push('document.cookie'); return ''; }, set cookie(_v: string) { touched.push('document.cookie='); } },
    });
  });
  afterEach(() => {
    for (const n of names) {
      if (saved[n]) Object.defineProperty(globalThis, n, saved[n]!);
      else Reflect.deleteProperty(globalThis, n);
    }
  });

  it('a whole session (key, request, approval, forget) touches no storage and never puts the key in a message', () => {
    const spy = vi.spyOn(console, 'log');
    const { core, sent, send } = setup();
    core.importKey(MAKER_SK);
    send(signReq(buildSend()));
    core.approve('r1');
    try {
      core.importKey('not a key ' + MAKER_SK.slice(0, 20));
    } catch {
      /* refused */
    }
    send({ type: 'forget' });
    expect(touched).toEqual([]);
    const wire = JSON.stringify(sent);
    expect(wire).not.toContain(MAKER_SK);
    expect(wire).not.toContain(MAKER_SK.slice(0, 16));
    expect(spy).not.toHaveBeenCalled();
    spy.mockRestore();
  });
});

describe('signer summary: decoded in the frame, net effect, order terms and fee', () => {
  it('a token send: the tokens leave this key, KAS pays the fee', () => {
    const s = summarize(kob, buildSend(), MAKER_PK, [{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 2 }]);
    expect(s.title).toBe('Send');
    // the token is named by its whole id with where its ticker comes from
    const token = s.lines.find((l) => l.label.startsWith('7070707070707070707070707070707070707070707070707070707070707070 (EXKCC, 2 decimals, from the pinned token table)'))!;
    expect(token.value).toBe('−90 EXKCC'); // 9000 base units at 2 decimals
    expect(token.dir).toBe('out');
    expect(s.lines.find((l) => l.label === '7070707070707070707070707070707070707070707070707070707070707070 (EXKCC, 2 decimals, from the pinned token table) to other keys')?.value).toMatch(/^90 EXKCC to the public key [0-9a-f]{64}$/); // the recipient is named, its whole public key
    expect(s.fee).toMatch(/ KAS$/);
  });

  it('without a hint a token movement with no order names no decimals: its covenant id and its raw amount, said so', () => {
    const d = decodeSigning({ kob, built: buildSend(), maker: MAKER_PK, registry: null });
    const s = summaryLines(d, []);
    expect(s.lines.some((l) => l.label === '7070707070707070707070707070707070707070707070707070707070707070 (raw amount: nothing states its decimals)' && l.value === '−9000')).toBe(true);
  });

  it('a cancel', () => {
    const s = summarize(kob, buildCancel(), MAKER_PK, []);
    expect(s.title).toBe('Cancel order');
    expect(s.lines[0]!.label).toBe('KAS');
  });
});

describe('signer core: a request re-timed after the user confirmed it', () => {
  // A market buy (an auction starting now), planned on one environment as the ticket does
  // (OrderTicket.tsx `retimer`): only the clock moves, so the wallet inputs stay the same.
  const base = ticketEnv();
  const at = (daa: bigint, env = base) => ({ ...env, clock: { ...env.clock, daa: env.clock.daa + daa, unixSeconds: env.clock.unixSeconds + daa / 10n } });
  const market = buildIntent(form('market', 'buy', { amount: '2' }), CTX).intent!;
  const plan = (daa: bigint, env = base) => planOrder(at(daa, env), market).built!;
  const retimeSetup = (now: { t: number }) => {
    const sent: SignerToApp[] = [];
    const core = createSignerCore({ sdk, kob, post: (m) => sent.push(structuredClone(m)), now: () => now.t });
    const send = (m: Record<string, unknown>) => core.receive(parseAppMessage(structuredClone({ p: P, ...m }))!);
    core.importKey(FIXTURE_SK);
    return { core, sent, send };
  };
  const req = (built: BuiltTx, id: string) => ({ type: 'sign' as const, id, built, tokens: [] });

  it('is signed at once when it re-times the confirmed one with nothing worse; anything else is shown', () => {
    const now = { t: 1_000 };
    const { core, sent, send } = retimeSetup(now);
    expect(send(req(plan(0n), 'r1'))).not.toBeNull();
    expect(core.approve('r1')).toBe(true);
    // the same order planned 15 s later on the same inputs, naming the confirmed request: no prompt
    expect(send({ ...req(plan(150n), 'r2'), retimeOf: 'r1' })).toBeNull();
    expect(sent.at(-1)).toMatchObject({ type: 'signed', id: 'r2' });
    expect(core.pending()).toBeNull();
    // naming a request that was not the confirmed one, or too late: shown
    expect(send({ ...req(plan(160n), 'r4'), retimeOf: 'r9' })).not.toBeNull();
    core.reject('r4');
    now.t += 121_000;
    expect(send({ ...req(plan(170n), 'r5'), retimeOf: 'r2' })).not.toBeNull();
  });

  it('a copy on other wallet inputs is shown, not signed (finding B3-M1)', () => {
    const { core, sent, send } = retimeSetup({ t: 1_000 });
    send(req(plan(0n), 'r1'));
    core.approve('r1');
    const signed = sent.filter((m) => m.type === 'signed').length;
    // the same terms on another coin: both could confirm, so it needs the user
    const other = plan(150n, ticketEnv());
    expect(send({ ...req(other, 'r2'), retimeOf: 'r1' })).not.toBeNull();
    expect(core.pending()?.id).toBe('r2');
    expect(sent.filter((m) => m.type === 'signed').length).toBe(signed);
  });

  it('an approval of anything but an auction covers no re-time (finding B3-M1)', () => {
    const sent: SignerToApp[] = [];
    const core = createSignerCore({ sdk, kob, post: (m) => sent.push(structuredClone(m)), now: () => 1_000 });
    const send = (m: Record<string, unknown>) => core.receive(parseAppMessage(structuredClone({ p: P, ...m }))!);
    core.importKey(MAKER_SK);
    const send1 = buildSend();
    expect(send(signReq(send1, 'r1'))).not.toBeNull();
    expect(core.approve('r1')).toBe(true);
    // the very same transaction again, naming the approval: shown
    expect(send({ ...signReq(send1, 'r2'), retimeOf: 'r1' })).not.toBeNull();
    expect(core.pending()?.id).toBe('r2');
  });

  it('a different transaction on the same inputs is shown', () => {
    const { core, send } = retimeSetup({ t: 1_000 });
    send(req(plan(0n), 'r1'));
    core.approve('r1');
    const sell = planOrder(at(150n), buildIntent(form('market', 'sell', { amount: '2' }), CTX).intent!).built!;
    expect(send({ ...req(sell, 'r2'), retimeOf: 'r1' })).not.toBeNull();
  });

  it('one approval covers at most RETIME_MAX_COUNT re-timed transactions; the next one is shown (AUDIT-2026-10, section 13)', () => {
    const { core, send } = retimeSetup({ t: 1_000 });
    expect(send(req(plan(0n), 'r0'))).not.toBeNull();
    expect(core.approve('r0')).toBe(true);
    for (let i = 1; i <= RETIME_MAX_COUNT; i++) {
      expect(send({ ...req(plan(BigInt(i) * 10n), 'r' + i), retimeOf: 'r' + (i - 1) }), 'silent re-time ' + i).toBeNull();
    }
    expect(send({ ...req(plan(200n), 'rx'), retimeOf: 'r' + RETIME_MAX_COUNT })).not.toBeNull();
    expect(core.pending()?.id).toBe('rx');
  });
});

describe('signer core: the request on screen follows the market and the clock (updates of the app)', () => {
  // a market buy planned at the click, again 15 s later (only its times move), and on a dearer book
  // (a worse start and worst price)
  const at = (daa: bigint, o: Parameters<typeof ticketEnv>[0] = {}) => {
    const env = ticketEnv(o);
    return { ...env, clock: { ...env.clock, daa: env.clock.daa + daa, unixSeconds: env.clock.unixSeconds + daa / 10n } };
  };
  const market = buildIntent(form('market', 'buy', { amount: '2' }), CTX).intent!;
  const first = planOrder(at(0n), market).built!;
  const later = planOrder(at(150n), market).built!;
  const dearer = planOrder(at(300n, { book: { asks: [level(260_000_000n, 100n * TOKEN, 1)], bids: [level(245_000_000n, 10n * TOKEN, 1)] } }), market).built!;
  const live = () => {
    const sent: SignerToApp[] = [];
    const core = createSignerCore({ sdk, kob, post: (m) => sent.push(structuredClone(m)) });
    const send = (m: Record<string, unknown>) => core.receive(parseAppMessage(structuredClone({ p: P, ...m }))!);
    core.importKey(FIXTURE_SK);
    return { core, sent, send };
  };
  const update = (built: BuiltTx, id = 'r1') => ({ type: 'update' as const, id, built, tokens: [] });

  it('takes an update no worse for the user silently, one worse as shown (it becomes what the next is compared with), and Approve signs what is shown', () => {
    const { core, sent, send } = live();
    expect(send({ type: 'sign', id: 'r1', built: first, tokens: [] })).toMatchObject({ change: 'new' });
    expect(send(update(later))).toMatchObject({ change: 'silent', built: later });
    expect(send(update(dearer))).toMatchObject({ change: 'shown', built: dearer });
    // compared with the dearer one now: the same again is silent
    expect(send(update(dearer))).toMatchObject({ change: 'silent' });
    expect(core.approve('r1')).toBe(true);
    expect(sent.at(-1)).toMatchObject({ type: 'signed', id: 'r1', txid: dearer.tx.id });
    // after Approve nothing more is taken
    expect(send(update(later))).toBeNull();
    expect(core.pending()).toBeNull();
  });

  it('drops an update of another request, of another key, or of nothing; the clock is the page\'s', () => {
    const { core, send } = live();
    expect(send(update(later))).toBeNull();
    send({ type: 'sign', id: 'r1', built: first, tokens: [] });
    expect(send(update(later, 'r9'))).toBeNull();
    expect(send(update(buildSend()))).toBeNull(); // another key's inputs
    expect(core.pending()!.built.tx.id).toBe(first.tx.id);
    expect(send({ type: 'clock', daa: '123' })).toBeNull();
  });
});

describe('a listed token is shown as listed only when the app sent the pinned table (AUDIT-2026-10, section 16)', () => {
  const token = (r: { pending(): { summary: { lines: { label: string }[] } } | null }) => r.pending()?.summary.lines.map((l) => l.label).join(' | ') ?? '';

  function shown(over: { registry?: RegistryRow[] | null; hash?: string | undefined; tokens?: unknown[] }): string {
    const sent: SignerToApp[] = [];
    const core = createSignerCore({ sdk, kob, post: (m) => sent.push(structuredClone(m)), registryHash: 'hash' in over ? over.hash : PINNED });
    core.importKey(MAKER_SK);
    const msg: Record<string, unknown> = { p: P, ...signReq(buildSend()), ...(over.tokens ? { tokens: over.tokens } : {}) };
    if (over.registry === null) delete msg.registry;
    else if (over.registry) msg.registry = over.registry;
    core.receive(parseAppMessage(structuredClone(msg))!);
    return token(core);
  }

  it('the pinned table: the ticker and its decimals are shown as the app lists them', () => {
    expect(shown({})).toContain('7070707070707070707070707070707070707070707070707070707070707070 (EXKCC, 3 decimals, from the pinned token table)');
  });

  it('a tampered table, no table, no pin, another pin: a token movement with no order is its raw amount, without the ticker', () => {
    const tampered: RegistryRow[] = [{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 2 }];
    for (const over of [{ registry: tampered, tokens: [{ covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 2 }] }, { registry: null }, { hash: undefined }, { hash: tableHash(tampered) }]) {
      const t = shown(over);
      expect(t, JSON.stringify(over)).toContain('7070707070707070707070707070707070707070707070707070707070707070 (raw amounts: nothing states its decimals)');
      expect(t, JSON.stringify(over)).not.toContain('from the pinned token table');
      expect(t, JSON.stringify(over)).not.toContain('EXKCC');
    }
  });

  it('a hint that contradicts the pinned table is shown as the table says (the app\'s ticker and decimals are not used)', () => {
    for (const hint of [{ covenantId: TOKEN_COV_ID, ticker: 'RUG', decimals: 8 }, { covenantId: TOKEN_COV_ID, ticker: 'EXKCC', decimals: 6 }]) {
      const t = shown({ tokens: [hint] });
      expect(t).toContain('7070707070707070707070707070707070707070707070707070707070707070 (EXKCC, 3 decimals, from the pinned token table)');
      expect(t).not.toContain('RUG');
    }
  });
});

describe('signer core: the ids it answers with', () => {
  it('the signed message carries the id of the transaction signed, not the request\'s echo', () => {
    const { core, app, send } = setup();
    core.importKey(MAKER_SK);
    const built = buildSend();
    const lying = { ...built, tx: { ...built.tx, id: 'ab'.repeat(32) } };
    send(signReq(lying as BuiltTx));
    expect(core.approve('r1')).toBe(true);
    {
      const signed = app().at(-1) as Extract<SignerToApp, { type: 'signed' }>;
      expect(signed.txid).not.toBe('ab'.repeat(32));
      expect(signed.txid).toBe(built.tx.id);
    }
  });

  it('a creation whose genesis names another preparation id than the preparation signed is refused at Approve', async () => {
    const { defaultSaleForm } = await import('../kob/curve');
    const { emptyIssueForm, planIssue } = await import('../kob/issue');
    const { genesisClaimOf } = await import('../wallet/create');
    const utxo = { transactionId: '07'.repeat(32), index: 1, amount: (500n * 100_000_000n).toString(), blockDaaScore: '5000', pubkey: MAKER_PK };
    const plan = planIssue(kob, { ...emptyIssueForm(), name: 'Curve Coin', ticker: 'CURV', decimals: 8, supply: '1000000', sale: { ...defaultSaleForm(), mode: 'keep' } } as never, { funding: [utxo], maker: MAKER_PK, network: 'testnet-10' });
    const mk = (prep: BuiltTx, built: BuiltTx) => ({ type: 'sign' as const, id: 'c1', built, prep, genesis: genesisClaimOf(plan.token), tokens: [], registry: TABLE });
    // honest: signed
    const a = setup();
    a.core.importKey(MAKER_SK);
    expect(a.send(mk(plan.prep, plan.built))).not.toBeNull();
    expect(a.core.approve('c1')).toBe(true);
    // Another preparation (another declaration of the same size, so the same output 0) sent under
    // the id of the first, with the first's genesis, whose digests are honest: summary and finalize
    // both accept it, and only the id of the preparation actually signed tells it apart.
    const other = planIssue(kob, { ...emptyIssueForm(), name: 'Curve Cain', ticker: 'CURV', decimals: 8, supply: '1000000', sale: { ...defaultSaleForm(), mode: 'keep' } } as never, { funding: [utxo], maker: MAKER_PK, network: 'testnet-10' });
    expect(other.prep.tx.id).not.toBe(plan.prep.tx.id);
    expect(other.prep.tx.outputs[0]).toEqual(plan.prep.tx.outputs[0]);
    const swapped = { ...other.prep, tx: { ...other.prep.tx, id: plan.prep.tx.id } } as BuiltTx;
    const b = setup();
    b.core.importKey(MAKER_SK);
    expect(b.send(mk(swapped, plan.built))).not.toBeNull();
    expect(b.core.approve('c1')).toBe(false);
  });
});

describe('signer core: the previous transactions of a token creation', () => {
  it('the genesis input is checked against the preparation given for it, and one that does not match refuses the creation', async () => {
    const { defaultSaleForm } = await import('../kob/curve');
    const { emptyIssueForm, planIssue } = await import('../kob/issue');
    const { genesisClaimOf } = await import('../wallet/create');
    const { proofTxOf } = await import('../kob/prev-tx');
    const utxo = { transactionId: '07'.repeat(32), index: 1, amount: (500n * 100_000_000n).toString(), blockDaaScore: '5000', pubkey: MAKER_PK };
    const issue = (name: string) => planIssue(kob, { ...emptyIssueForm(), name, ticker: 'CURV', decimals: 8, supply: '1000000', sale: { ...defaultSaleForm(), mode: 'keep' } } as never, { funding: [utxo], maker: MAKER_PK, network: 'testnet-10' });
    const plan = issue('Curve Coin');
    const prepId = plan.prep.tx.id;
    // The genesis spends only the preparation's output 0, and this key signs it. It has no unsigned
    // input, so it needs no previous transaction, and one given is checked all the same.
    expect(plan.built.tx.inputs.map((i) => [i.transactionId, i.index])).toEqual([[prepId, 0]]);
    expect(unsignedInputs(plan.built)).toEqual([]);
    const claim = genesisClaimOf(plan.token);
    const mk = (prevTxs: PrevTxs | undefined, built = plan.built) => ({ type: 'sign' as const, id: 'c1', built, prep: plan.prep, genesis: claim, tokens: [], registry: TABLE, ...(prevTxs ? { prevTxs } : {}) });

    // the preparation itself, as the app holds it once built: shown and signed
    const real: PrevTxs = { [prepId]: proofTxOf(plan.prep.tx) };
    expect(creationSummary(kob, plan.prep, plan.built, MAKER_PK, [], claim, { txs: real }).problems).toBe(0);
    for (const prevTxs of [real, undefined]) {
      const a = setup();
      a.core.importKey(MAKER_SK);
      expect(a.send(mk(prevTxs))?.summary.problems).toBe(0);
      expect(a.core.approve('c1')).toBe(true);
      expect(a.app().at(-1)).toMatchObject({ type: 'signed', id: 'c1' });
    }

    // Another preparation under the id, a made-up one that shows the claimed output 0, and the real
    // preparation for a genesis that claims another KAS amount for its input.
    const lie = JSON.parse(JSON.stringify(plan.built)) as BuiltTx;
    lie.tx.inputs[0]!.utxo.amount = String(BigInt(lie.tx.inputs[0]!.utxo.amount) + 1n);
    const cases: [PrevTxs, BuiltTx][] = [
      [{ [prepId]: proofTxOf(issue('Curve Cain').prep.tx) }, plan.built],
      [forgedPrevTxs(plan.built, [0]), plan.built],
      [real, lie],
    ];
    for (const [prevTxs, built] of cases) {
      expect(() => creationSummary(kob, plan.prep, built, MAKER_PK, [], claim, { txs: prevTxs })).toThrow('input facts');
      const b = setup();
      b.core.importKey(MAKER_SK);
      expect(b.send(mk(prevTxs, built))).toBeNull();
      expect(b.sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'c1', reason: 'invalid' });
      expect(b.core.pending()).toBeNull();
      expect(b.sent.some((m) => m.type === 'signed')).toBe(false);
    }
  });
});

describe('signer core: the preparation fee of a token creation', () => {
  it('a preparation paying FEE_ABSOLUTE_MAX is shown; one sompi more refuses the creation', async () => {
    const { defaultSaleForm } = await import('../kob/curve');
    const { emptyIssueForm, planIssue } = await import('../kob/issue');
    const { genesisClaimOf } = await import('../wallet/create');
    const utxo = { transactionId: '07'.repeat(32), index: 1, amount: (500n * 100_000_000n).toString(), blockDaaScore: '5000', pubkey: MAKER_PK };
    const plan = planIssue(kob, { ...emptyIssueForm(), name: 'Fee Coin', ticker: 'FEEC', decimals: 8, supply: '1000000', sale: { ...defaultSaleForm(), mode: 'keep' } } as never, { funding: [utxo], maker: MAKER_PK, network: 'testnet-10' });
    const claim = genesisClaimOf(plan.token);
    const change = plan.prep.fee.changeOutput;
    expect(change).not.toBeNull();
    // The same preparation with its change lowered so that its fee is `fee`.
    const paying = (fee: bigint): BuiltTx => {
      const p = JSON.parse(JSON.stringify(plan.prep)) as BuiltTx;
      const out = p.tx.outputs[change as number]!;
      out.value = String(BigInt(out.value) + BigInt(p.fee.fee) - fee);
      p.fee.fee = fee.toString();
      return p;
    };
    expect(creationSummary(kob, paying(FEE_ABSOLUTE_MAX), plan.built, MAKER_PK, [], claim).problems).toBe(0);
    expect(() => creationSummary(kob, paying(FEE_ABSOLUTE_MAX + 1n), plan.built, MAKER_PK, [], claim)).toThrow('fee');
    const b = setup();
    b.core.importKey(MAKER_SK);
    expect(b.send({ type: 'sign' as const, id: 'c1', built: plan.built, prep: paying(FEE_ABSOLUTE_MAX + 1n), genesis: claim, tokens: [], registry: TABLE })).toBeNull();
    expect(b.sent.at(-1)).toEqual({ p: P, type: 'rejected', id: 'c1', reason: 'invalid' });
  });
});
