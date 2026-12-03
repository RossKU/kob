// Previous transactions for test requests (kob/prev-tx.ts, signer/input-facts.ts).
//
// A previous transaction is made for the UTXO entries a request claims: output `index` of it
// creates exactly the claimed entry. Its id is a hash, so the outpoints must name it. Every input
// whose outpoint names the same transaction is moved to the new id together, so an order and its
// custody stay outputs of one transaction. A built transaction moved this way keeps its stale
// sighashes, which the decoder does not read. `buildWithPrevTxs` moves the request and builds it
// again, so its sighashes are right and the frame can sign it.
import type { OrderSnapshot } from '../kob/cancel';
import type { PrevTxs } from '../kob/prev-tx';
import type { BuiltTx, Hex, ProofTx, TxUtxoJson } from '../kob/types';
import type { KobWasm } from '../kob/wasm';
import { MAKER, keyUtxo, signAndValidate } from './chain-fixtures';
import { holding, type ClaimOpts } from './claim-fixtures';

const KAS = 100_000_000n;

/** The inputs of `b` that no sign request covers. */
export const unsignedInputs = (b: BuiltTx): number[] => b.tx.inputs.map((_, i) => i).filter((i) => !b.sign.some((s) => s.inputIndex === i));

/**
 * A version 1 transaction whose output at each entry's index creates exactly that entry. The other
 * outputs are filler. An entry with no covenant id creates an output with no covenant. `seed` is
 * the outpoint its one input spends, so different seeds give different ids.
 */
export function prevTxOf(entries: readonly { index: number; utxo: Pick<TxUtxoJson, 'amount' | 'scriptPublicKey'> & { covenantId?: Hex | null } }[], seed: Hex): ProofTx {
  const last = Math.max(...entries.map((e) => e.index));
  const outputs: ProofTx['outputs'] = Array.from({ length: last + 1 }, () => ({ value: '1000', scriptPublicKey: { version: 0, script: '51' }, covenant: null }));
  for (const e of entries) {
    const spk = e.utxo.scriptPublicKey;
    outputs[e.index] = {
      value: String(e.utxo.amount),
      scriptPublicKey: { version: parseInt(spk.slice(0, 4), 16), script: spk.slice(4) },
      covenant: e.utxo.covenantId ? { authorizingInput: 0, covenantId: e.utxo.covenantId } : null,
    };
  }
  return { version: 1, inputs: [{ transactionId: seed, index: 0, sequence: '0' }], outputs, lockTime: '0', subnetworkId: '00'.repeat(20), gas: '0', payload: '' };
}

/**
 * Makes the previous transactions of the inputs `at` of `facts` (by default its unsigned inputs)
 * from the entries `facts` holds, and moves every input of `facts` and of `also` that names one of
 * their old transaction ids to the new id. Returns the previous transactions and the moves.
 */
export function bindPrevTxs(kob: KobWasm, facts: BuiltTx, at: readonly number[] = unsignedInputs(facts), also: readonly BuiltTx[] = []): { prevTxs: PrevTxs; moved: Map<Hex, Hex> } {
  const groups = new Map<Hex, number[]>();
  for (const i of at) groups.set(facts.tx.inputs[i]!.transactionId, []);
  facts.tx.inputs.forEach((inp, i) => groups.get(inp.transactionId)?.push(i));
  const prevTxs: PrevTxs = {};
  const moved = new Map<Hex, Hex>();
  for (const [old, inputs] of groups) {
    const prev = prevTxOf(inputs.map((i) => ({ index: facts.tx.inputs[i]!.index, utxo: facts.tx.inputs[i]!.utxo })), old);
    const id = kob.prevOutput(prev, facts.tx.inputs[inputs[0]!]!.index).transactionId;
    prevTxs[id] = prev;
    moved.set(old, id);
  }
  for (const b of [facts, ...also]) for (const inp of b.tx.inputs) inp.transactionId = moved.get(inp.transactionId) ?? inp.transactionId;
  return { prevTxs, moved };
}

/** `v` with every `transactionId` that `moved` names replaced by its new id. */
function moveOutpoints<T>(v: T, moved: Map<Hex, Hex>): T {
  const walk = (x: unknown): unknown => {
    if (Array.isArray(x)) return x.map(walk);
    if (x && typeof x === 'object') {
      return Object.fromEntries(Object.entries(x).map(([k, y]) => [k, k === 'transactionId' && typeof y === 'string' && moved.has(y) ? moved.get(y)! : walk(y)]));
    }
    return x;
  };
  return walk(v) as T;
}

/**
 * Builds `request` with its unsigned inputs' outpoints moved to previous transactions made for
 * their claimed entries. The request is moved before it is built, so the sighashes are those of
 * the moved transaction. Throws when the rebuilt transaction spends anything else.
 */
export function buildWithPrevTxs(kob: KobWasm, request: unknown): { built: BuiltTx; prevTxs: PrevTxs; request: unknown } {
  const probe = kob.build(request as never);
  const { prevTxs, moved } = bindPrevTxs(kob, probe);
  const next = moveOutpoints(request, moved);
  const built = kob.build(next as never);
  const want = JSON.stringify(probe.tx.inputs.map((i) => [i.transactionId, i.index, i.utxo.amount, i.utxo.scriptPublicKey, i.utxo.covenantId ?? null]));
  const got = JSON.stringify(built.tx.inputs.map((i) => [i.transactionId, i.index, i.utxo.amount, i.utxo.scriptPublicKey, i.utxo.covenantId ?? null]));
  if (want !== got) throw new Error('the moved request spends other inputs');
  return { built, prevTxs, request: next };
}

/** The inputs whose claimed UTXO entry in `claimed` is not the one in `real`. */
export const swappedInputs = (claimed: BuiltTx, real: BuiltTx): number[] =>
  claimed.tx.inputs.map((_, i) => i).filter((i) => JSON.stringify(claimed.tx.inputs[i]!.utxo) !== JSON.stringify(real.tx.inputs[i]!.utxo));

/**
 * An attack's claimed transaction with the REAL previous transactions of its swapped inputs: each
 * made from the entry the chain holds (`real`), and both transactions moved to their ids. Returns
 * copies, the previous transactions and the swapped inputs.
 */
export function withRealPrevTxs(kob: KobWasm, claimed0: BuiltTx, real0: BuiltTx): { claimed: BuiltTx; real: BuiltTx; prevTxs: PrevTxs; swapped: number[] } {
  const claimed = JSON.parse(JSON.stringify(claimed0)) as BuiltTx;
  const real = JSON.parse(JSON.stringify(real0)) as BuiltTx;
  const swapped = swappedInputs(claimed, real);
  if (swapped.length === 0) throw new Error('nothing is swapped');
  const { prevTxs } = bindPrevTxs(kob, real, swapped, [claimed]);
  return { claimed, real, prevTxs, swapped };
}

/**
 * A copy of `b` with the outpoints of its inputs `at` (by default its unsigned inputs) moved to
 * previous transactions made for their claimed entries, and those transactions. The copy keeps the
 * stale sighashes of `b`, so it is for the decoder and the screen, not for signing
 * (`buildWithPrevTxs` is).
 */
export function withPrevTxs(kob: KobWasm, b: BuiltTx, at?: readonly number[]): { built: BuiltTx; prevTxs: PrevTxs } {
  const built = JSON.parse(JSON.stringify(b)) as BuiltTx;
  const { prevTxs } = bindPrevTxs(kob, built, at ?? unsignedInputs(built));
  return { built, prevTxs };
}

/**
 * Previous transactions that show exactly the entries `b` claims at its inputs `at` (by default its
 * unsigned inputs), given under the outpoints' transaction ids without moving them. Their ids do
 * not recompute to those ids, so the frame refuses each at the id check.
 */
export function forgedPrevTxs(b: BuiltTx, at: readonly number[] = unsignedInputs(b)): PrevTxs {
  const groups = new Map<Hex, number[]>();
  for (const i of at) groups.set(b.tx.inputs[i]!.transactionId, []);
  b.tx.inputs.forEach((inp, i) => groups.get(inp.transactionId)?.push(i));
  const out: PrevTxs = {};
  for (const [id, inputs] of groups) out[id] = prevTxOf(inputs.map((i) => ({ index: b.tx.inputs[i]!.index, utxo: b.tx.inputs[i]!.utxo })), id);
  return out;
}

/**
 * The claim of claim-fixtures.ts `claim`, built by `buildWithPrevTxs`, so that its sighashes are
 * those of the moved transaction. A claim that places an order needs this, as the new order's
 * covenant id derives from the outpoints. The result is run in the script engine.
 */
export function claimWithPrevTxs(kob: KobWasm, name: string, o: ClaimOpts = {}): { built: BuiltTx; prevTxs: PrevTxs; snap: OrderSnapshot } {
  const { snap, custody } = holding(name);
  const request = {
    action: 'claimOrder', order: snap.order, boughtCustody: custody, tokens: o.tokens ?? [], end: !!o.end,
    ...(o.place ? { place: { order: o.place, value: (10n * KAS).toString() } } : {}),
    funding: [keyUtxo(MAKER.pk, 50n * KAS, 201)],
  };
  const { built, prevTxs } = buildWithPrevTxs(kob, request);
  signAndValidate(kob, built, [MAKER.sk]);
  return { built, prevTxs, snap };
}
