// The page's previous transactions for the private-key signer (wallet/prev-txs.ts), and the
// adapter that gives them to the frame (wallet/local-key.ts).
import { describe, expect, it } from 'vitest';
import { loadKaspaSdkNode } from '../data/kaspa-sdk.node';
import type { TxsBatchView } from '../data/indexer';
import type { BuiltTx, Hex, ProofTx } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { createSignerCore, type PendingRequest } from '../signer/core';
import { parseAppMessage, type AppToSigner } from '../signer/protocol';
import { MAKER, goldenRequest } from '../testing/chain-fixtures';
import { buildWithPrevTxs, prevTxOf, unsignedInputs } from '../testing/prev-tx-fixtures';
import { createLocalKeyAdapter, SignerHost } from './local-key';
import { DEFERRED_ROUNDS, PrevTxError, createPrevTxSource, prevTxText, unsignedParents } from './prev-txs';
import type { LiveSigning } from './types';
import { MAX_PREV_TXS_JSON } from '../signer/protocol';

const kob = loadKobNode();
const sdk = loadKaspaSdkNode();
const SPK = `000020${MAKER.pk}ac`;

/** A previous transaction whose output 0 pays `amount` to the maker, and its id. */
function parent(n: number, amount = 1000 + n): { id: Hex; tx: ProofTx } {
  const tx = prevTxOf([{ index: 0, utxo: { amount: String(amount), scriptPublicKey: SPK } }], n.toString(16).padStart(64, '0'));
  return { id: kob.prevOutput(tx, 0).transactionId, tx };
}

/** A request spending output 0 of each of `parents`, unsigned, and one signed input of `own`. */
function spending(parents: { id: Hex }[], own: Hex = 'ee'.repeat(32)): Pick<BuiltTx, 'tx' | 'sign'> {
  const inputs = [{ transactionId: own, index: 0 }, ...parents.map((p) => ({ transactionId: p.id, index: 0 }))];
  return { tx: { inputs } as never, sign: [{ inputIndex: 0 }] as never };
}

/** An index over `kept`, which answers each id as `answer` says, and counts its requests. */
function fakeIndex(kept: { id: Hex; tx: ProofTx }[], answer: (id: Hex, round: number) => 'kept' | string = () => 'kept') {
  const calls: Hex[][] = [];
  const byId = new Map(kept.map((k) => [k.id, k.tx]));
  return {
    calls,
    api: {
      async txs(ids: readonly Hex[]): Promise<TxsBatchView> {
        const round = calls.length;
        calls.push([...ids]);
        const out: TxsBatchView = { txs: {}, missing: {} };
        for (const id of ids) {
          const a = answer(id, round);
          const tx = byId.get(id);
          if (a === 'kept' && tx) out.txs[id] = tx;
          else out.missing[id] = { code: a === 'kept' ? 'not_found' : a, message: '' };
        }
        return out;
      },
    },
  };
}

const failure = async (p: Promise<unknown>): Promise<PrevTxError> => {
  try {
    await p;
  } catch (e) {
    expect(e).toBeInstanceOf(PrevTxError);
    return e as PrevTxError;
  }
  throw new Error('no failure');
};

describe('the previous transactions of a request', () => {
  it('are only those of inputs with no signature, each parent once', () => {
    const a = parent(1);
    const b = spending([a, a, parent(2)]);
    expect([...unsignedParents(b).keys()]).toEqual([a.id, parent(2).id]);
  });

  it('a request with no unsigned input asks nothing', async () => {
    const idx = fakeIndex([]);
    const src = createPrevTxSource({ kob, index: () => idx.api });
    expect(await src.collect(spending([]))).toEqual({});
    expect(idx.calls).toEqual([]);
  });

  it('a held transaction of this page is given without asking the index', async () => {
    const idx = fakeIndex([]);
    const src = createPrevTxSource({ kob, index: () => idx.api });
    const { built } = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    src.remember(built.tx);
    // a request spending an output of the transaction this page built
    const next = { tx: { inputs: [{ transactionId: 'ee'.repeat(32), index: 0 }, { transactionId: built.tx.id, index: 0 }] }, sign: [{ inputIndex: 0 }] } as never;
    const got = await src.collect(next);
    expect(Object.keys(got)).toEqual([built.tx.id]);
    expect(kob.prevOutput(got[built.tx.id]!, 0).transactionId).toBe(built.tx.id);
    expect(idx.calls).toEqual([]);
  });

  it('an answer of the index is given and held, so the next request asks nothing', async () => {
    const a = parent(1);
    const idx = fakeIndex([a]);
    const src = createPrevTxSource({ kob, index: () => idx.api });
    expect(await src.collect(spending([a]))).toEqual({ [a.id]: a.tx });
    expect(await src.collect(spending([a]))).toEqual({ [a.id]: a.tx });
    expect(idx.calls).toEqual([[a.id]]);
    expect(src.held()).toBe(1);
  });

  it('mixed: the index is asked only for what is not held, in one request', async () => {
    const [a, b, c] = [parent(1), parent(2), parent(3)];
    const idx = fakeIndex([a, b, c]);
    const src = createPrevTxSource({ kob, index: () => idx.api });
    await src.collect(spending([a]));
    const got = await src.collect(spending([a, b, c]));
    expect(got).toEqual({ [a.id]: a.tx, [b.id]: b.tx, [c.id]: c.tx });
    expect(idx.calls).toEqual([[a.id], [b.id, c.id]]);
  });

  it('a transaction id spelled in upper case is asked and keyed in lower case, as the frame reads them', async () => {
    const a = parent(1);
    const idx = fakeIndex([a]);
    const src = createPrevTxSource({ kob, index: () => idx.api });
    const upper = { id: a.id.toUpperCase() };
    expect(await src.collect(spending([upper]))).toEqual({ [a.id]: a.tx });
    expect(idx.calls).toEqual([[a.id]]);
  });

  it('a deferred id is asked again alone, at most DEFERRED_ROUNDS times', async () => {
    const [a, b] = [parent(1), parent(2)];
    // b is deferred once, then kept
    const once = fakeIndex([a, b], (id, round) => (id === b.id && round === 0 ? 'deferred' : 'kept'));
    const src = createPrevTxSource({ kob, index: () => once.api });
    expect(await src.collect(spending([a, b]))).toEqual({ [a.id]: a.tx, [b.id]: b.tx });
    expect(once.calls).toEqual([[a.id, b.id], [b.id]]);
    // b is always deferred
    const always = fakeIndex([a, b], (id) => (id === b.id ? 'deferred' : 'kept'));
    const e = await failure(createPrevTxSource({ kob, index: () => always.api }).collect(spending([a, b])));
    expect(always.calls).toEqual([[a.id, b.id], ...Array.from({ length: DEFERRED_ROUNDS }, () => [b.id])]);
    expect(always.calls.length).toBe(1 + DEFERRED_ROUNDS);
    // The index has it: the words say so, not that it does not have it yet.
    expect(e.code).toBe('prev-tx-deferred');
    expect(e.missing).toEqual([{ txid: b.id, code: 'deferred' }]);
    expect(e.message).toContain('The index has one of those transactions, but its answers were too large to return it in time');
    expect(e.message).not.toContain('does not have');
    // the ones it gave are held, so a new try asks only for the deferred one
    const src2 = createPrevTxSource({ kob, index: () => always.api });
    await failure(src2.collect(spending([a, b])));
    always.calls.length = 0;
    await failure(src2.collect(spending([a, b])));
    expect(always.calls[0]).toEqual([b.id]);
  });

  it('each missing code of the index is a failure with its own words, and nothing is given', async () => {
    const a = parent(1);
    for (const [code, want] of [['not_found', 'prev-tx-pending'], ['not_kept', 'prev-tx-unkept'], ['spent', 'prev-tx-spent']] as const) {
      const idx = fakeIndex([a], () => code);
      const e = await failure(createPrevTxSource({ kob, index: () => idx.api }).collect(spending([a])));
      expect(e.code, code).toBe(want);
      expect(e.message, code).toBe(prevTxText(want));
      expect(e.missing, code).toEqual([{ txid: a.id, code }]);
    }
    // spent wins over not_kept, which wins over not_found: the first says to plan again
    const [b, c] = [parent(2), parent(3)];
    const codes: Record<Hex, string> = { [a.id]: 'not_found', [b.id]: 'not_kept', [c.id]: 'spent' };
    const idx = fakeIndex([], (id) => codes[id]!);
    expect((await failure(createPrevTxSource({ kob, index: () => idx.api }).collect(spending([a, b, c])))).code).toBe('prev-tx-spent');
  });

  it('an index that fails, has no route, is not there, or did not see the transaction is a failure that says to wait for the index', async () => {
    const a = parent(1);
    const down = { txs: async () => Promise.reject(new Error('offline')) };
    // standalone mode answers a transaction of a block it did not read as not_seen
    const unseen = fakeIndex([], () => 'not_seen');
    for (const index of [() => down, () => ({}), () => null, () => unseen.api]) {
      const e = await failure(createPrevTxSource({ kob, index }).collect(spending([a])));
      expect(e.code).toBe('prev-tx-unreachable');
      expect(e.message).toContain('The index cannot be reached or is not in use, and this page holds no copy of one of those transactions.');
      expect(e.message).toContain('Nothing was signed or sent. Try again once the app reads the index again.');
    }
  });

  it('every failure has its own words: what happened, that nothing was signed or sent, and what this device can do', () => {
    const codes = ['prev-tx-pending', 'prev-tx-deferred', 'prev-tx-unkept', 'prev-tx-spent', 'prev-tx-unreachable', 'prev-tx-mismatch', 'prev-tx-too-many'] as const;
    const texts = codes.map((c) => prevTxText(c));
    expect(new Set(texts).size).toBe(codes.length);
    for (const [i, text] of texts.entries()) {
      expect(text, codes[i]).toContain('Nothing was signed or sent.');
      expect(text, codes[i]).not.toMatch(/\{\w+\}/);
    }
    expect(prevTxText('prev-tx-pending')).toContain('does not have one of those transactions yet');
    expect(prevTxText('prev-tx-pending')).toContain('Try again in a minute');
    // no reason is claimed for a copy the index does not keep
    expect(prevTxText('prev-tx-unkept')).toContain('The index keeps no copy of one of those transactions, and this page holds none.');
    expect(prevTxText('prev-tx-unkept')).not.toContain('older');
    expect(prevTxText('prev-tx-spent')).toContain('Refresh and plan the action again.');
    // a spent coin needs a new plan, not another wallet
    expect(prevTxText('prev-tx-spent')).not.toContain('extension');
    // The other way is named as an option: what it is, that the key goes into it, and that an
    // extension does not check these coins. A phone, which has no extension, is not told to
    // install one.
    for (const phone of [false, true]) {
      const text = prevTxText('prev-tx-unkept', phone);
      expect(text).toContain('with the same key in an extension wallet (KasWare or Kaspire)');
      expect(text).toContain('or with the kob command line. Neither needs those transactions.');
      expect(text).toContain('Your secret key must then be in that program too, so put it only into software you trust.');
      expect(text).toContain('An extension wallet does not check these coins against the transactions that created them, as this signer does.');
      expect(text).not.toMatch(/install|holding this key|can do this action now/i);
    }
    expect(prevTxText('prev-tx-unkept')).toContain('You can also sign this with the same key in an extension wallet (KasWare or Kaspire) on a desktop');
    expect(prevTxText('prev-tx-unkept', true)).toContain('This phone has no extension wallets. On a desktop, you can also sign this');
  });

  it('the failure says what a phone can do when the page runs on one', async () => {
    const a = parent(1);
    const e = await failure(createPrevTxSource({ kob, index: () => fakeIndex([], () => 'not_kept').api, phone: true }).collect(spending([a])));
    expect(e.message).toBe(prevTxText('prev-tx-unkept', true));
    expect(e.params.other).toContain('This phone has no extension wallets.');
  });

  it('an answer whose id does not recompute is neither given nor held', async () => {
    const [a, b] = [parent(1), parent(2)];
    const lying = { async txs(ids: readonly Hex[]): Promise<TxsBatchView> {
      return { txs: Object.fromEntries(ids.map((id) => [id, b.tx])), missing: {} };
    } };
    const src = createPrevTxSource({ kob, index: () => lying });
    const e = await failure(src.collect(spending([a])));
    expect(e.code).toBe('prev-tx-mismatch');
    expect(e.message).toContain('The index answered with another transaction than the one asked for, so it was not used.');
    expect(e.missing).toEqual([{ txid: a.id, code: 'false' }]);
    expect(src.held()).toBe(0);
  });

  it('an answer that names an id nowhere counts as not found', async () => {
    const a = parent(1);
    const silent = { txs: async (): Promise<TxsBatchView> => ({ txs: {}, missing: {} }) };
    const e = await failure(createPrevTxSource({ kob, index: () => silent }).collect(spending([a])));
    expect(e.code).toBe('prev-tx-pending');
  });

  it('64 parents are one request; more than 64, or more than one message carries, are refused', async () => {
    const many = Array.from({ length: 65 }, (_, i) => parent(i + 1));
    const idx = fakeIndex(many);
    const src = createPrevTxSource({ kob, index: () => idx.api });
    expect(Object.keys(await src.collect(spending(many.slice(0, 64))))).toHaveLength(64);
    expect(idx.calls.map((c) => c.length)).toEqual([64]);
    const e = await failure(createPrevTxSource({ kob, index: () => idx.api }).collect(spending(many)));
    expect(e.code).toBe('prev-tx-too-many');
    expect(idx.calls).toHaveLength(1);
    // one message to the frame carries at most MAX_PREV_TXS_JSON characters of them
    const big = { ...parent(99).tx, payload: 'ab'.repeat(MAX_PREV_TXS_JSON / 2) };
    const bigId = kob.prevOutput(big, 0).transactionId;
    const src2 = createPrevTxSource({ kob, index: () => fakeIndex([{ id: bigId, tx: big }]).api });
    expect((await failure(src2.collect(spending([{ id: bigId }])))).code).toBe('prev-tx-too-many');
  });
});

/** The app's host and the frame's core, wired as postMessage would, with a source of the page. */
function pair(index: ReturnType<typeof fakeIndex>['api'] | null) {
  const log: string[] = [];
  const toFrame: AppToSigner[] = [];
  let pending: PendingRequest | null = null;
  let host!: SignerHost;
  const core = createSignerCore({ sdk, kob, post: (m) => queueMicrotask(() => host.receive(structuredClone(m))) });
  host = new SignerHost(
    (m) =>
      queueMicrotask(() => {
        toFrame.push(m);
        const parsed = parseAppMessage(structuredClone(m));
        if (!parsed) return;
        const req = core.receive(parsed);
        if (req) pending = req;
      }),
    { onRequest: (a) => log.push(`request ${a}`) },
  );
  const source = createPrevTxSource({ kob, index: () => index });
  const adapter = createLocalKeyAdapter({ host: () => host, sdk, prevTxs: source });
  core.importKey(MAKER.sk);
  return { core, adapter, log, toFrame, source, shown: () => pending };
}
const tick = () => new Promise((r) => setTimeout(r, 0));

describe('the private-key adapter gives the frame the previous transactions', () => {
  it('a request goes with those of its unsigned inputs, and the frame signs it as verified', async () => {
    const { built, prevTxs } = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const kept = Object.entries(prevTxs).map(([id, tx]) => ({ id, tx }));
    const idx = fakeIndex(kept);
    const p = pair(idx.api);
    await tick();
    const signing = p.adapter.signTx(built);
    for (let i = 0; i < 5 && !p.shown(); i++) await tick();
    const sign = p.toFrame.find((m) => m.type === 'sign')!;
    expect(sign).toMatchObject({ type: 'sign', prevTxs });
    expect(p.shown()!.summary.problemCodes).toEqual([]);
    expect(p.core.approve(p.shown()!.id)).toBe(true);
    expect(await signing).toHaveLength(built.sign.length);
    expect(idx.calls).toEqual([Object.keys(prevTxs)]);
    // the transaction signed is held for a request that spends its outputs
    expect(p.source.held()).toBe(kept.length + 1);
  });

  it('a transaction that cannot be had stops the request before the frame is shown or asked', async () => {
    const { built } = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const p = pair(fakeIndex([], () => 'not_kept').api);
    await tick();
    const e = await failure(p.adapter.signTx(built));
    expect(e.code).toBe('prev-tx-unkept');
    expect(p.log).toEqual([]);
    expect(p.toFrame.filter((m) => m.type === 'sign')).toEqual([]);
  });

  it('a live replacement that spends other unsigned inputs goes with its own previous transactions', async () => {
    const a = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const b = buildWithPrevTxs(kob, goldenRequest('cancel.curve', MAKER.pk));
    const idsA = Object.keys(a.prevTxs);
    const idsB = Object.keys(b.prevTxs);
    expect(idsB.some((id) => idsA.includes(id))).toBe(false);
    expect(unsignedInputs(b.built).length).toBeGreaterThan(0);
    const kept = [...Object.entries(a.prevTxs), ...Object.entries(b.prevTxs)].map(([id, tx]) => ({ id, tx }));
    const idx = fakeIndex(kept);
    const p = pair(idx.api);
    await tick();
    let replace!: (built: BuiltTx) => void;
    const live: LiveSigning = { attach: (to) => (replace = to.replace) };
    const signing = p.adapter.signTx(a.built, { live });
    for (let i = 0; i < 5 && !p.shown(); i++) await tick();
    expect(p.shown()!.built.tx.id).toBe(a.built.tx.id);
    replace(b.built);
    for (let i = 0; i < 5 && p.shown()!.built.tx.id !== b.built.tx.id; i++) await tick();
    const update = p.toFrame.find((m) => m.type === 'update')!;
    expect(update).toMatchObject({ type: 'update', prevTxs: b.prevTxs });
    expect(p.shown()!.built.tx.id).toBe(b.built.tx.id);
    expect(p.shown()!.summary.problemCodes).toEqual([]);
    // the index was asked for the replacement's own parents only
    expect(idx.calls).toEqual([idsA, idsB]);
    expect(p.core.approve(p.shown()!.id)).toBe(true);
    await signing;
    expect(live.signed!.tx.id).toBe(b.built.tx.id);
  });

  it('a replacement whose previous transactions cannot be had is not sent: the frame keeps the request it shows', async () => {
    const a = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const b = buildWithPrevTxs(kob, goldenRequest('cancel.curve', MAKER.pk));
    const idx = fakeIndex(Object.entries(a.prevTxs).map(([id, tx]) => ({ id, tx })), (id) => (id in a.prevTxs ? 'kept' : 'not_found'));
    const p = pair(idx.api);
    await tick();
    let replace!: (built: BuiltTx) => void;
    const live: LiveSigning = { attach: (to) => (replace = to.replace) };
    const signing = p.adapter.signTx(a.built, { live });
    for (let i = 0; i < 5 && !p.shown(); i++) await tick();
    replace(b.built);
    for (let i = 0; i < 5; i++) await tick();
    expect(p.toFrame.filter((m) => m.type === 'update')).toEqual([]);
    expect(p.shown()!.built.tx.id).toBe(a.built.tx.id);
    expect(p.core.approve(p.shown()!.id)).toBe(true);
    await signing;
    expect(live.signed!.tx.id).toBe(a.built.tx.id);
  });

  it('of two replacements, only the newest reaches the frame', async () => {
    const a = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const b = buildWithPrevTxs(kob, goldenRequest('cancel.curve', MAKER.pk));
    let release!: () => void;
    const gate = new Promise<void>((r) => (release = r));
    const kept = [...Object.entries(a.prevTxs), ...Object.entries(b.prevTxs)].map(([id, tx]) => ({ id, tx }));
    const idx = fakeIndex(kept);
    // the index answers b's parents only once released
    const slow = { txs: async (ids: readonly Hex[]) => (ids.some((id) => id in b.prevTxs) ? gate.then(() => idx.api.txs(ids)) : idx.api.txs(ids)) };
    const p = pair(slow);
    await tick();
    let replace!: (built: BuiltTx) => void;
    const live: LiveSigning = { attach: (to) => (replace = to.replace) };
    const signing = p.adapter.signTx(a.built, { live });
    for (let i = 0; i < 5 && !p.shown(); i++) await tick();
    replace(b.built); // waits on the index
    replace(a.built); // held: goes at once
    for (let i = 0; i < 5; i++) await tick();
    release();
    for (let i = 0; i < 5; i++) await tick();
    const updates = p.toFrame.filter((m) => m.type === 'update');
    expect(updates.map((m) => (m as { built: BuiltTx }).built.tx.id)).toEqual([a.built.tx.id]);
    p.core.approve(p.shown()!.id);
    await signing;
  });

  it('when the newest replacement cannot be checked, the one before it is shown once its transactions are had', async () => {
    const a = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const b = buildWithPrevTxs(kob, goldenRequest('cancel.curve', MAKER.pk));
    // c spends unsigned outputs of transactions no source has
    const c: BuiltTx = structuredClone(b.built);
    for (const i of unsignedInputs(c)) c.tx.inputs[i]!.transactionId = (i + 1).toString(16).padStart(64, 'f');
    let release!: () => void;
    const gate = new Promise<void>((r) => (release = r));
    const kept = [...Object.entries(a.prevTxs), ...Object.entries(b.prevTxs)].map(([id, tx]) => ({ id, tx }));
    const idx = fakeIndex(kept);
    const slow = { txs: async (ids: readonly Hex[]) => (ids.some((id) => id in b.prevTxs) ? gate.then(() => idx.api.txs(ids)) : idx.api.txs(ids)) };
    const p = pair(slow);
    await tick();
    let replace!: (built: BuiltTx) => void;
    const live: LiveSigning = { attach: (to) => (replace = to.replace) };
    const signing = p.adapter.signTx(a.built, { live });
    for (let i = 0; i < 5 && !p.shown(); i++) await tick();
    replace(b.built); // waits on the index
    replace(c); // cannot be had: skipped
    for (let i = 0; i < 5; i++) await tick();
    expect(p.toFrame.filter((m) => m.type === 'update')).toEqual([]);
    release();
    for (let i = 0; i < 10 && p.shown()!.built.tx.id !== b.built.tx.id; i++) await tick();
    const updates = p.toFrame.filter((m) => m.type === 'update');
    expect(updates.map((m) => (m as { built: BuiltTx }).built.tx.id)).toEqual([b.built.tx.id]);
    expect(p.shown()!.built.tx.id).toBe(b.built.tx.id);
    expect(p.core.approve(p.shown()!.id)).toBe(true);
    await signing;
    expect(live.signed!.tx.id).toBe(b.built.tx.id);
  });

  it('a request refused as busy sends no replacement to the request that waits', async () => {
    const a = buildWithPrevTxs(kob, goldenRequest('cancel.ask', MAKER.pk));
    const b = buildWithPrevTxs(kob, goldenRequest('cancel.curve', MAKER.pk));
    const kept = [...Object.entries(a.prevTxs), ...Object.entries(b.prevTxs)].map(([id, tx]) => ({ id, tx }));
    const p = pair(fakeIndex(kept).api);
    await tick();
    const first = p.adapter.signTx(a.built);
    for (let i = 0; i < 5 && !p.shown(); i++) await tick();
    let replace!: (built: BuiltTx) => void;
    const live: LiveSigning = { attach: (to) => (replace = to.replace) };
    await expect(p.adapter.signTx(a.built, { live })).rejects.toMatchObject({ message: 'The private key signer is busy with another request.' });
    replace(b.built);
    for (let i = 0; i < 5; i++) await tick();
    expect(p.toFrame.filter((m) => m.type === 'update')).toEqual([]);
    expect(p.shown()!.built.tx.id).toBe(a.built.tx.id);
    p.core.approve(p.shown()!.id);
    await first;
  });
});
