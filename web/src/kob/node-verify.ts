// Node reconciliation of input facts.
//
// The maker's SIGHASH_ALL only commits to the KAS amount and script of the inputs the wallet signs.
// Every covenant or token input, such as a custody UTXO or a stray, is authorised by its script. So
// nothing but the chain itself ties its KAS value to the transaction, and the indexer is not an
// authority for those values. Every input, and every snapshot UTXO before a cancel or amend is
// built, is re-read from the node by address and outpoint. The app takes amount, script and
// covenant id from there. A UTXO the node does not know, or knows with another script or covenant
// id, blocks the action.
//
// The wallet's own plain KAS coins are the exception (`ownPlainInputs`). The wallet's signature
// commits each of their amounts and scripts, so a wrong value only makes the node refuse the
// transaction. They are not read before signing, so a node that cannot be reached never stops a
// spend of them.
import type { NodeApi } from '../data/node';
import { ignoresGuard } from './retired';
import { acceptsAsSellCustody } from './token-state';
import type { OrderSnapshot } from './cancel';
import { SnapshotError, ownTokenFacts, unboundCustodyToken } from './cancel';
import { curveFactsOf, custodiesOf } from './order-facts';
import { custodyState } from './token-state';
import type { BuiltTx, Hex, TokenProgram, TokenState, TokenUtxo, TxInputJson } from './types';
import type { KobWasm } from './wasm';

/** What the node holds on one outpoint. */
export interface NodeInputFact {
  amount: bigint;
  scriptPublicKey: string;
  covenantId: Hex | null;
}
/** The node-confirmed facts by outpoint, keyed as `txid:index`. */
export type NodeInputFacts = ReadonlyMap<string, NodeInputFact>;

/** Returns the `txid:index` key of an outpoint. */
export const outpointKey = (txid: string, index: number): string => `${txid}:${index}`;

const P2PK_RE = /^0000 ?20([0-9a-f]{64})ac$/;

/**
 * The inputs of `built` that are the wallet's own plain KAS coins: no covenant id, a P2PK plan, the
 * P2PK script of that key, and a SIGHASH_ALL signature of that key asked for on it. The signature
 * commits the coin's amount and script, so these need no node read before signing. Every other
 * input does.
 */
export function ownPlainInputs(built: Pick<BuiltTx, 'tx' | 'plans' | 'sign'>): Set<number> {
  const out = new Set<number>();
  built.tx.inputs.forEach((inp, i) => {
    const plan = built.plans[i];
    if (plan?.kind !== 'p2pk' || inp.utxo.covenantId) return;
    if (P2PK_RE.exec(inp.utxo.scriptPublicKey)?.[1] !== plan.pubkey) return;
    const req = built.sign.find((r) => r.inputIndex === i);
    if (req && req.pubkey === plan.pubkey && req.sighashType === 1 && !req.redeemScript) out.add(i);
  });
  return out;
}

/** An outpoint together with the script it should hold, enough to find it on the node. */
export interface OutpointRef {
  transactionId: Hex;
  index: number;
  scriptPublicKey: string;
}

/**
 * Reads the given outpoints from the node by the address of their script.
 * Outpoints the node does not return are absent from the result.
 */
export async function fetchNodeInputFacts(
  node: Pick<NodeApi, 'getUtxosByAddresses'>,
  refs: readonly OutpointRef[],
  spkToAddress: (spk: string) => string,
): Promise<Map<string, NodeInputFact>> {
  const facts = new Map<string, NodeInputFact>();
  if (!refs.length) return facts;
  const wanted = new Set(refs.map((r) => outpointKey(r.transactionId, r.index)));
  const addresses = [...new Set(refs.map((r) => spkToAddress(r.scriptPublicKey)))];
  for (const u of await node.getUtxosByAddresses(addresses)) {
    const key = outpointKey(u.transactionId, u.index);
    if (wanted.has(key)) facts.set(key, { amount: BigInt(u.amount), scriptPublicKey: u.scriptPublicKey, covenantId: u.covenantId ?? null });
  }
  return facts;
}

/** An input whose claimed facts differ from the node's. */
export interface InputMismatch {
  index: number;
  reason: 'missing' | 'amount' | 'script' | 'covenant';
  /** A readable detail comparing the claim with the node. */
  detail: string;
}

/**
 * Compares the inputs of a transaction with node facts. Each must match in amount, script and
 * covenant id. The inputs in `skip` are not compared.
 */
export function inputMismatches(inputs: readonly TxInputJson[], facts: NodeInputFacts, skip: ReadonlySet<number> = new Set()): InputMismatch[] {
  const out: InputMismatch[] = [];
  inputs.forEach((inp, index) => {
    if (skip.has(index)) return;
    const f = facts.get(outpointKey(inp.transactionId, inp.index));
    if (!f) return void out.push({ index, reason: 'missing', detail: 'the node does not know this UTXO (spent, unconfirmed or invented)' });
    if (f.amount !== BigInt(inp.utxo.amount)) return void out.push({ index, reason: 'amount', detail: `claimed ${inp.utxo.amount} sompi, the node holds ${f.amount}` });
    if (f.scriptPublicKey !== inp.utxo.scriptPublicKey) return void out.push({ index, reason: 'script', detail: 'the node holds another script on this outpoint' });
    if ((f.covenantId ?? null) !== (inp.utxo.covenantId ?? null)) return void out.push({ index, reason: 'covenant', detail: 'the node holds another covenant id on this outpoint' });
  });
  return out;
}

/**
 * Fetches the facts of the inputs of a transaction and returns them with the mismatches. The inputs
 * in `skip` (`ownPlainInputs`) are neither read nor compared, and when every input is skipped the
 * node is not asked. It throws only when the node cannot be asked.
 */
export async function confirmInputsOnNode(
  node: Pick<NodeApi, 'getUtxosByAddresses'>,
  inputs: readonly TxInputJson[],
  spkToAddress: (spk: string) => string,
  skip: ReadonlySet<number> = new Set(),
): Promise<{ facts: Map<string, NodeInputFact>; mismatches: InputMismatch[] }> {
  const refs = inputs.flatMap((i, k) => (skip.has(k) ? [] : [{ transactionId: i.transactionId, index: i.index, scriptPublicKey: i.utxo.scriptPublicKey }]));
  const facts = await fetchNodeInputFacts(node, refs, spkToAddress);
  return { facts, mismatches: inputMismatches(inputs, facts, skip) };
}

// --- Snapshots ---

function tokenSpk(kob: KobWasm, tplHash: Hex, state: TokenState): string | null {
  const tpl = kob.templates().find((t) => t.hash === tplHash && t.tokenSlots);
  if (!tpl) return null;
  try {
    return kob.tokenScriptPublicKey(tpl.name as TokenProgram, state);
  } catch {
    return null;
  }
}

/**
 * Re-reads the order UTXO, its custody UTXOs and its strays from the node and returns a snapshot
 * with the node's amounts.
 *
 * It fails with SnapshotError `node-mismatch` when the order or a custody is not on the node with
 * the script derived from its state and the expected token covenant id. A custody (and a prefund)
 * is the one the ORDER's state implies: the amount it holds, owned by the order's covenant id,
 * under the class (extension commitment) the state pins. The custody UTXO a view or a record names
 * is used only if it is that one, so a decoy of another class owned by the order is never spent as
 * the custody (finding R8F4-1). A pair order has custodies
 * of A and B, and a sell-first entry also has a prefund. A stray the node does not hold in that
 * form is dropped, because it is spent or invented and spending it would invalidate the
 * transaction. A pair order's strays may be of either of its tokens.
 *
 * A snapshot whose amounts came from anywhere but the node must never reach a builder.
 */
export async function confirmSnapshotOnNode(
  kob: KobWasm,
  node: Pick<NodeApi, 'getUtxosByAddresses'>,
  snap: OrderSnapshot,
  spkToAddress: (spk: string) => string,
): Promise<OrderSnapshot> {
  const check = snapshotCheck(kob, snap);
  return check.finish(await fetchNodeInputFacts(node, check.refs, spkToAddress));
}

/**
 * Confirms several snapshots with one node read, using one `getUtxosByAddresses` for all outpoints.
 * Each result is the node-confirmed snapshot, or the `SnapshotError` of the one the node does not
 * confirm, so one bad order does not hide the others. It rejects only when the node cannot be
 * asked.
 */
export async function confirmSnapshotsOnNode(
  kob: KobWasm,
  node: Pick<NodeApi, 'getUtxosByAddresses'>,
  snaps: readonly OrderSnapshot[],
  spkToAddress: (spk: string) => string,
): Promise<(OrderSnapshot | SnapshotError)[]> {
  // A state the wasm cannot derive a script from fails only its own snapshot with `bad-state`.
  const checks = snaps.map((s): SnapshotCheck | SnapshotError => {
    try {
      return snapshotCheck(kob, s);
    } catch (e) {
      return new SnapshotError('bad-state', `order ${s.covenantId}: its script cannot be derived from the state (${e instanceof Error ? e.message : String(e)})`);
    }
  });
  const facts = await fetchNodeInputFacts(node, checks.flatMap((c) => (c instanceof SnapshotError ? [] : c.refs)), spkToAddress);
  return checks.map((c) => {
    if (c instanceof SnapshotError) return c;
    try {
      return c.finish(facts);
    } catch (e) {
      if (e instanceof SnapshotError) return e;
      throw e;
    }
  });
}

/** What `confirmSnapshotOnNode` reads for one snapshot and how it judges the answer. */
export interface SnapshotCheck {
  /** The outpoints to read from the node. */
  refs: OutpointRef[];
  /**
   * Judges the node's facts. It throws SnapshotError `node-mismatch` or returns the confirmed
   * snapshot.
   */
  finish(facts: ReadonlyMap<string, NodeInputFact>): OrderSnapshot;
}

/**
 * The custody is the exact unit (borrow guard zero) whenever one is listed, whatever unit the indexer
 * names: a guarded unit the contracts would also accept then leaves with the cancel as a twin, as the
 * kob-protocol builders take them (the exact one as the custody, the other as a stray, both to the
 * maker). Only when no exact unit is listed is a guarded one the custody.
 */
function exactCustodyFirst(snap: OrderSnapshot): OrderSnapshot {
  const c = snap.custody;
  if (!c) return snap;
  const guardZero = (u: TokenUtxo) => !/[1-9a-f]/i.test(String((u.state as { borrow_guard?: string }).borrow_guard ?? ''));
  if (guardZero(c)) return snap;
  const st = c.state as unknown as Record<string, unknown>;
  const same = (u: TokenUtxo) => {
    const x = u.state as unknown as Record<string, unknown>;
    return (u.covenantId ?? null) === (c.covenantId ?? null) && x.owner === st.owner && x.owner_scheme === st.owner_scheme && Number(x.borrow_scheme ?? 0) === 0 && x.extension_commitment === st.extension_commitment && String(x.amount) === String(st.amount);
  };
  const exact = snap.strays.find((u) => guardZero(u) && same(u));
  if (!exact) return snap;
  return { ...snap, custody: exact, strays: [...snap.strays.filter((u) => u !== exact), c] };
}

/** Derives the outpoints a snapshot must have on the node and the check of the node's answer. */
export function snapshotCheck(kob: KobWasm, snap0: OrderSnapshot): SnapshotCheck {
  const snap = exactCustodyFirst(snap0);
  const st = snap.order.state;
  // An unbound curve, created in its token's genesis, names no token in its state. Its token is its
  // custody's, an output of the curve's own transaction, and the node must hold that custody under
  // that token. A custody from another transaction stays under the zero id, which no node confirms.
  const bind = curveFactsOf(st)?.unbound ? unboundCustodyToken(snap) : null;
  const own = ownTokenFacts(st).map((t) => (bind ? { ...t, covenantId: bind } : t));
  const tplOf = (token: Hex | null | undefined): Hex => own.find((t) => t.covenantId === token)?.tplHash ?? own[0]!.tplHash;
  const cs = custodiesOf(st).map((c) => (bind ? { ...c, token: bind } : c));
  // An order under a retired template, which can only be cancelled, sits at that template's script.
  const orderSpk = snap.retired ? kob.retiredScriptPublicKey(snap.retired, st) : kob.scriptPublicKey(st);
  // Each custody is on its own token's program. The first is custodies[0] and the prefund is
  // custodies[1].
  const custodyToken = cs[0]?.token ?? own[0]!.covenantId;
  const prefundToken = cs[1]?.token ?? null;
  // The state each custody must have: what the order's state holds of that token, owned by the order,
  // under the class the state pins. Never the state a view or a record claims for it (finding R8F4-1).
  const expectedCustody = (k: number): TokenState => {
    const c = cs[k];
    const t = own.find((x) => x.covenantId === c?.token) ?? (k === 0 ? own[0] : undefined);
    if (!c || !t) throw new SnapshotError('node-mismatch', `order ${snap.covenantId}: its state holds no custody ${k === 0 ? '' : 'prefund '}that a UTXO could be`);
    if (t.family !== 'kron' && !t.ext) throw new SnapshotError('no-extension-commitment', `order ${snap.covenantId}: its state names no class for its custody, so the custody cannot be checked`);
    return custodyState(t.family, c.amount, snap.covenantId, t.family === 'kron' ? null : t.ext);
  };
  const custodyState0 = snap.custody ? expectedCustody(0) : null;
  const prefundState = snap.prefund && prefundToken ? expectedCustody(1) : null;
  // The custody the contracts accept (token-state.ts acceptsAsSellCustody): the exact state, or the
  // claimed one when it differs from it only in what the contracts ignore (the borrow guard, under an
  // older retired template only). Its script is then that state's, and the node confirms it.
  const claimedCustody = snap.custody && custodyState0 && acceptsAsSellCustody(snap.custody.state, { owner: snap.covenantId, amount: BigInt((custodyState0 as { amount: string }).amount), ext: (custodyState0 as { extension_commitment?: Hex }).extension_commitment ?? null, anyGuard: ignoresGuard(kob, snap.retired) }) ? (snap.custody.state as TokenState) : null;
  const custodyHeld = claimedCustody ?? custodyState0;
  const custodySpk = custodyHeld ? tokenSpk(kob, tplOf(custodyToken), custodyHeld) : null;
  const prefundSpk = prefundState ? tokenSpk(kob, tplOf(prefundToken), prefundState) : null;
  // The order's covenant id may own strays of any of its own tokens, A and B for a pair order.
  // Each is checked against its token's program.
  const strayToken = (s: TokenUtxo): { tpl: Hex; cov: Hex } => {
    const t = own.find((x) => x.covenantId === s.covenantId) ?? own[0]!;
    return { tpl: t.tplHash, cov: t.covenantId };
  };
  const straySpks = snap.strays.map((s) => tokenSpk(kob, strayToken(s).tpl, s.state));
  // A mode-1 order's bought-custody, on its bought token's program.
  const bc = snap.boughtCustody ?? null;
  const bcTok = bc ? strayToken(bc) : null;
  const bcSpk = bc && bcTok ? tokenSpk(kob, bcTok.tpl, bc.state) : null;
  const refs: OutpointRef[] = [{ transactionId: snap.order.transactionId, index: snap.order.index, scriptPublicKey: orderSpk }];
  if (snap.custody && custodySpk) refs.push({ transactionId: snap.custody.transactionId, index: snap.custody.index, scriptPublicKey: custodySpk });
  if (snap.prefund && prefundSpk) refs.push({ transactionId: snap.prefund.transactionId, index: snap.prefund.index, scriptPublicKey: prefundSpk });
  if (bc && bcSpk) refs.push({ transactionId: bc.transactionId, index: bc.index, scriptPublicKey: bcSpk });
  snap.strays.forEach((s, i) => {
    const spk = straySpks[i];
    if (spk) refs.push({ transactionId: s.transactionId, index: s.index, scriptPublicKey: spk });
  });
  // Foreign strays are other tokens owned by the order id. Each is checked against its own program,
  // the one the indexer proved, and its token covenant id.
  const programSpk = (program: TokenProgram, state: TokenState): string | null => {
    try {
      return kob.tokenScriptPublicKey(program, state);
    } catch {
      return null;
    }
  };
  const foreignSpks = (snap.foreign ?? []).map((g) => g.utxos.map((u) => programSpk(g.token.program, u.state)));
  (snap.foreign ?? []).forEach((g, k) => g.utxos.forEach((u, i) => {
    const spk = foreignSpks[k]![i];
    if (spk) refs.push({ transactionId: u.transactionId, index: u.index, scriptPublicKey: spk });
  }));
  const finish = (facts: ReadonlyMap<string, NodeInputFact>): OrderSnapshot => {
    const confirmed = (u: { transactionId: Hex; index: number }, spk: string | null, covenantId: Hex): NodeInputFact | null => {
      const f = facts.get(outpointKey(u.transactionId, u.index));
      return f && spk !== null && f.scriptPublicKey === spk && f.covenantId === covenantId ? f : null;
    };
    const orderFact = confirmed(snap.order, orderSpk, snap.covenantId);
    if (!orderFact) throw new SnapshotError('node-mismatch', `order ${snap.covenantId}: its current UTXO is not on the node with the claimed script and covenant id`);
    let custody: TokenUtxo | null = null;
    if (snap.custody) {
      const cf = confirmed(snap.custody, custodySpk, custodyToken);
      if (!cf) throw new SnapshotError('node-mismatch', `order ${snap.covenantId}: its custody token UTXO is not on the node with the claimed script and token covenant id`);
      custody = { ...snap.custody, amount: cf.amount.toString(), covenantId: custodyToken, state: custodyHeld! };
    }
    let prefund: TokenUtxo | null = null;
    if (snap.prefund) {
      const pf = prefundToken ? confirmed(snap.prefund, prefundSpk, prefundToken) : null;
      if (!pf || !prefundToken) throw new SnapshotError('node-mismatch', `order ${snap.covenantId}: its prefund custody UTXO is not on the node with the claimed script and token covenant id`);
      prefund = { ...snap.prefund, amount: pf.amount.toString(), covenantId: prefundToken, state: prefundState! };
    }
    let boughtCustody: TokenUtxo | null = null;
    if (bc && bcTok) {
      const bf = confirmed(bc, bcSpk, bcTok.cov);
      if (!bf) throw new SnapshotError('node-mismatch', `order ${snap.covenantId}: its bought-custody token UTXO is not on the node with the claimed script and token covenant id`);
      boughtCustody = { ...bc, amount: bf.amount.toString(), covenantId: bcTok.cov };
    }
    const strays: TokenUtxo[] = [];
    snap.strays.forEach((s, i) => {
      const cov = strayToken(s).cov;
      const f = confirmed(s, straySpks[i], cov);
      if (f) strays.push({ ...s, amount: f.amount.toString(), covenantId: cov });
    });
    const foreign = (snap.foreign ?? [])
      .map((g, k) => ({
        token: g.token,
        utxos: g.utxos.flatMap((u, i) => {
          const f = confirmed(u, foreignSpks[k]![i] ?? null, g.token.covenantId);
          return f ? [{ ...u, amount: f.amount.toString(), covenantId: g.token.covenantId }] : [];
        }),
      }))
      .filter((g) => g.utxos.length > 0);
    return { ...snap, order: { ...snap.order, amount: orderFact.amount.toString() }, custody, ...(snap.prefund ? { prefund } : {}), ...(bc ? { boughtCustody } : {}), strays, ...(snap.foreign ? { foreign } : {}) };
  };
  return { refs, finish };
}
