// Cancel, cancel-replace, cancel-all (position), sweep and refund builders, and the OrderSnapshot
// they consume (docs/spec/matcher.md sections 1.2 and 10).
//
// - Every builder returns a kob-wasm request and the built, unsigned tx, so protocol-level
//   rejections surface before the user signs.
// - Only the maker's spends move strays, which are tokens sent to an order from outside. These are
//   the maker's sweep in place (`planSweep`), where the order continues unchanged and only its
//   strays return, and the cancel, which sweeps the custody and every stray of the order in the
//   same tx. Each token returns to the maker in one token output. Foreign strays, which are other
//   tokens owned by the order id with the program the indexer proved them under, ride along with
//   one output per token. Foreign strays without a proven state are reported and never built.
// - Pair orders (`KobPair`, `KobCondPair`, `KobIfdPair`) own two tokens, A and B. Their custodies
//   follow kob-protocol `custodies`. A sell-first entry holds A and a B prefund (`custody` and
//   `prefund`). Their strays may be of either token, and every builder treats each of A and B as
//   one transfer with its own program, slots and extension commitment. A position cancel, an
//   if-done pair entry with its exits, covers one pair.
// - Fee: kob-wasm pays the fee out of the released carriers when they suffice, so there is no P2PK
//   funding input and nothing extra to sign. When they do not suffice (a tiny bid), maker funding
//   UTXOs are added automatically. A change too small to be worth its storage mass rides on the new
//   order instead of coming back as a dust output (kob-protocol's change rule of the amend
//   builders).
// - An amendment of a plain ask that keeps its scale and amount, or of a plain bid that keeps its
//   scale, is in place (`amendsInPlace`). The maker's cancel continues the covenant id. An ask's
//   custody never moves and the order's carrier pays the fee. A bid's escrow pays the fee or is
//   topped up.
// - TypeScript never re-implements a protocol rule. The builder (crates/kob-protocol/src/build.rs)
//   is the reference, and its rejections are reported as `PlanIssue`s.
import type { OrderView, TokenUtxoView } from '../data/indexer-types';
import { boughtOf } from './bought';
import type { ExpectedSigning } from './decode';
import {
  asOrderState, baseKind, big, custodiesOf, extensionOf, familyOfKind, isKind, pairExtFor, pairFactsOf, quoteCovIdOf, tokenCovIdOf,
  curveFactsOf, type CustodyFact,
} from './order-facts';
import { pairOfView } from './pair-view';
import type { PlanIssue } from './plan-types';
import type { ResolvedRecord } from './records';
import type {
  ActionRequest, AmendOrderRequest, BuiltTx, FeeMode, CancelItem, CancelOrderRequest, CancelPositionRequest, Family, ForeignStrays, Hex, KeyUtxo, OrderState, OrderUtxo,
  Replacement, SweepOrderRequest, TokenProgram, TokenState, TokenUtxo, U64, Utxo,
} from './types';
import { custodyState, extensionMatches, extensionOfState, familyOfProgram, familyOfState, isCovenantOwned, isKeyOwned, isPlainState, programOfHash } from './token-state';
import { atFloor, buildWithCap, recordFee, withUrgency, type FeeContext, type RatePick } from './fee-policy';
import { guardRequest } from './request-guard';
import { KobError, type KobWasm } from './wasm';

const ONE_KAS = 100_000_000n;
/**
 * Headroom added when picking funding UTXOs for the (still unknown) fee of the enlarged tx; the
 * surplus returns as change.
 */
const FUNDING_HEADROOM = 500_000n;
/**
 * Most KAS a builder may fold into the maker's new order instead of a change output.
 *
 * kob-protocol takes a change only while its storage mass (10^12 / value) exceeds the transaction's
 * fee mass, which is below 10^12 / feeMass sompi. Every KOB transaction has a fee mass above 2,000
 * grams.
 */
const TINY_CHANGE_MAX = 5n * ONE_KAS;

// ---------------------------------------------------------------------------------------- snapshot

/**
 * Everything needed to spend one live order. It holds the current covenant UTXO with its decoded
 * state, the custody token UTXOs (ask kinds and pair orders that hold tokens) and the strays owned
 * by the covenant id. It is built from the indexer's `OrderView` or from a `PlacementRecord`
 * resolved on a node.
 */
export interface OrderSnapshot {
  covenantId: Hex;
  order: OrderUtxo<OrderState>;
  /** The custody. A pair order gives the first of kob-protocol `custodies`, of A or of B. */
  custody: TokenUtxo | null;
  /** A sell-first `KobIfdPair`'s B prefund custody, the second of `custodies`. */
  prefund?: TokenUtxo | null;
  /**
   * A mode-1 order's bought-custody (`bought > 0`). It holds the maker's tokens and is never a sell
   * custody. Cancel, refund and claim move it.
   */
  boughtCustody?: TokenUtxo | null;
  /** Strays of the order's own token or tokens. A pair order has them of A and of B. */
  strays: TokenUtxo[];
  /**
   * DAA from which anyone may refund (indexer `refund_due_daa`). Informational, because kob-wasm
   * re-checks at build time.
   */
  refundDueDaa: bigint | null;
  /** Day-order deadline in UTC unix seconds, from the placement record. */
  deadline: bigint | null;
  source: 'indexer' | 'record' | 'chain';
  /**
   * True when the order's strays could not be fully read. A cancel may then leave strays behind,
   * and the plan warns.
   */
  straysUnknown?: boolean;
  /**
   * The stray list was read but cut at its page bound: the indexer can answer, so a sweep can be
   * made first. Unset, an unknown list could not be asked at all (indexer down, standalone mode).
   */
  straysCut?: boolean;
  /** With a cut list: how many strays the indexer counts beyond those listed (kobd counts up to 10,000). */
  straysBeyond?: number;
  /**
   * Foreign strays (docs/spec/matcher.md section 1.2). These are tokens of other covenant ids owned
   * by the order id, one group per token with the program the indexer proved their state under. The
   * maker's cancel and sweep return them to the maker, one output per token. After the order ends
   * nothing can move them.
   */
  foreign?: ForeignStrays[];
  /**
   * Foreign strays without a proven state or program. Nothing can build their spend, so they stay
   * with the order id and are reported.
   */
  foreignUnproven?: UnprovenStray[];
  /**
   * The hash of the retired template of the cancel-only table (kob-wasm `retiredTemplates`) the
   * order is under. Only its maker's plain cancel is built, by `planCancel` and `planCancelAll`.
   * Every other planner refuses it with `cancel.retired-cancel-only`.
   */
  retired?: Hex | null;
}

/** Raised when an order cannot be turned into a snapshot. `code` says why. */
export class SnapshotError extends Error {
  readonly code: 'state-unknown' | 'no-current-utxo' | 'no-extension-commitment' | 'bad-state' | 'not-live' | 'node-mismatch' | 'old-template';
  constructor(code: SnapshotError['code'], message: string) {
    super(message);
    this.name = 'SnapshotError';
    this.code = code;
  }
}

function tokenUtxoFromView(v: TokenUtxoView, owner: Hex, ext: Hex | null, family: Family): TokenUtxo {
  const state: TokenState | undefined = v.state ?? (family === 'kron' || ext ? custodyState(family, v.amount, owner, ext) : undefined);
  if (!state) throw new SnapshotError('no-extension-commitment', `token UTXO ${v.txid}:${v.index}: the extension commitment is unknown, cannot rebuild its state`);
  return { transactionId: v.txid, index: v.index, amount: v.value, blockDaaScore: String(v.created_daa), covenantId: v.token, state };
}

/**
 * One token an order's own transfers move: its program (template hash), family and the extension
 * commitment its state names for it, if any.
 */
export interface OwnToken { covenantId: Hex; tplHash: Hex; family: Family; ext: Hex | null; role: 'base' | 'quote' }

/**
 * The tokens an order's own transfers move. This is a KAS-quoted order's token, or a pair order's A
 * and B, each with the program, family and extension commitment its state names.
 */
export function ownTokenFacts(st: OrderState): OwnToken[] {
  const pf = pairFactsOf(st);
  if (pf) {
    const one = (t: typeof pf.a, role: 'base' | 'quote'): OwnToken => ({ covenantId: t.covId, tplHash: t.tplHash, family: t.family ?? 'kcc20', ext: t.family === 'kron' ? null : t.ext, role });
    return pf.a.covId === pf.b.covId ? [one(pf.a, 'base')] : [one(pf.a, 'base'), one(pf.b, 'quote')];
  }
  const s = st.state as unknown as Record<string, string | undefined>;
  return [{ covenantId: s.tokenCovId ?? '', tplHash: s.tokenTplHash ?? '', family: familyOfKind(st.kind), ext: extensionOf(st), role: 'base' }];
}

/** The covenant ids of the tokens an order's own transfers move (a pair order: A and B). */
export const ownTokensOf = (st: OrderState): Hex[] => ownTokenFacts(st).map((t) => t.covenantId);

/** The second own token of an order (a pair order's B), null for a KAS-quoted order. */
export function secondTokenOf(st: OrderState): { covenantId: Hex; tplHash: Hex; family: Family; ext: Hex | null } | null {
  const t = ownTokenFacts(st).find((x) => x.role === 'quote');
  return t ? { covenantId: t.covenantId, tplHash: t.tplHash, family: t.family, ext: t.ext } : null;
}

/**
 * Returns the token of an unbound curve's custody, or null. It is the custody's covenant id when
 * the custody is an output of the curve's own transaction. That is its token's genesis, which an
 * unbound curve never leaves.
 */
export function unboundCustodyToken(snap: Pick<OrderSnapshot, 'order' | 'custody'>): Hex | null {
  const c = snap.custody;
  return c?.covenantId && c.transactionId.toLowerCase() === snap.order.transactionId.toLowerCase() ? c.covenantId : null;
}

/**
 * Turns an indexer `OrderView` into a snapshot. It needs the decoded `state` of the current UTXO,
 * `current`, and the custody UTXOs the state holds. The token states of custodies and strays are
 * taken from the view (`state`) or rebuilt from owner, amount and extension commitment. A pair
 * order's custodies come from the view's `pair.custodies`, in record order (a sell-first entry's A,
 * then its B prefund), and its strays may be of A or of B.
 */
export function snapshotFromOrderView(view: OrderView): OrderSnapshot {
  const st = asOrderState(view.state);
  if (!view.state_known || !st) throw new SnapshotError('state-unknown', `order ${view.covenant_id}: the indexer has not proven its current state`);
  if (!view.current || view.current.value == null) throw new SnapshotError('no-current-utxo', `order ${view.covenant_id}: no current outpoint`);
  const toks = ownTokenFacts(st);
  const famOf = (token: Hex): Family => toks.find((t) => t.covenantId === token)?.family ?? familyOfKind(st.kind);
  const cs: CustodyFact[] = custodiesOf(st);
  const pv = pairOfView(view);
  // The custody UTXO views in record order. A pair view lists them all, otherwise it is the single
  // `custody`.
  const cuViews: (TokenUtxoView | null)[] = pv
    ? cs.map((c, k) => {
        const x = pv.custodies[k];
        return (x && x.token === c.token ? (x.utxo ?? null) : null) ?? (k === 0 ? (view.custody?.utxo ?? null) : null);
      })
    : cs.length ? [view.custody?.utxo ?? null] : [null];
  const extOf = (token: Hex, k: number | null): Hex | null => {
    const u = k !== null ? cuViews[k] : null;
    const fromUtxo = u?.state ? extensionOfState(u.state) : null;
    const named = pairExtFor(st, token);
    // The view's `extension_commitment` is the first custody's, or the token's for a KAS order.
    const first = k === 0 || (k === null && token === (cs[0]?.token ?? tokenCovIdOf(st))) ? (view.extension_commitment ?? null) : null;
    return fromUtxo ?? named ?? first ?? (token === tokenCovIdOf(st) ? extensionOf(st) : null) ?? null;
  };
  const live = (k: number): TokenUtxo | null => {
    const u = cuViews[k];
    const token = cs[k]?.token ?? tokenCovIdOf(st);
    return u && !u.spent ? tokenUtxoFromView(u, view.covenant_id, extOf(token, k), famOf(token)) : null;
  };
  const custody = live(0);
  const prefund = cs.length > 1 ? live(1) : null;
  // Strays of any other token are foreign. They are kept apart, with the program their state was
  // proven under.
  const split = splitStrayViews((view.strays ?? []).filter((s) => !s.spent), st, curveFactsOf(st)?.unbound ? (custody?.covenantId ?? view.token ?? null) : null);
  const custodyExt = (token: Hex): Hex | null => {
    const k = cs.findIndex((c) => c.token === token);
    const u = k === 0 ? custody : k === 1 ? prefund : null;
    return u ? extensionOfState(u.state) : extOf(token, k >= 0 ? k : null);
  };
  const strays = split.own.map((s) => tokenUtxoFromView(s, view.covenant_id, custodyExt(s.token), famOf(s.token)));
  // A bid's `custody` is its bought-custody too (kobd reads.rs).
  const bf = boughtOf(st);
  const bv = view.bought_custody?.utxo ?? (!pv && !cs.length ? (view.custody?.utxo ?? null) : null);
  // Its state is the one the order's state implies (bought units owned by the order under the
  // state's commitment), never the view's: the node then confirms that script (node-verify.ts).
  const boughtCustody = bf && bv && !bv.spent && bv.token === bf.token ? { ...tokenUtxoFromView(bv, view.covenant_id, bf.ext, 'kcc20'), state: custodyState('kcc20', bf.amount, view.covenant_id, bf.ext) } : null;
  return {
    ...(boughtCustody ? { boughtCustody } : {}),
    ...(split.foreign.length ? { foreign: split.foreign } : {}),
    ...(split.unproven.length ? { foreignUnproven: split.unproven } : {}),
    covenantId: view.covenant_id,
    order: {
      transactionId: view.current.txid, index: view.current.index, amount: view.current.value, blockDaaScore: String(view.last_daa),
      covenantId: view.covenant_id, state: st,
    },
    custody,
    ...(prefund ? { prefund } : {}),
    strays,
    // The view lists at most 100 strays and counts the rest: a list the indexer cut, so an
    // ending cancel offers the sweep first instead of losing the unlisted ones without a count.
    ...(typeof view.strays_total === 'number' && view.strays_total > (view.strays ?? []).filter((s) => !s.spent).length ? { straysUnknown: true, straysCut: true, straysBeyond: view.strays_total - (view.strays ?? []).filter((s) => !s.spent).length } : {}),
    ...(view.strays_unread === true ? { straysUnknown: true } : {}),
    refundDueDaa: view.refund_due_daa != null ? BigInt(view.refund_due_daa) : null,
    deadline: view.deadline != null ? BigInt(view.deadline) : null,
    source: 'indexer',
  };
}

/**
 * A foreign stray nothing can move, because it has no proven state or program. It is reported and
 * never built.
 */
export interface UnprovenStray { outpoint: string; token: Hex; amount: bigint }

/**
 * Splits an order's stray views into those of its own tokens (a pair order: A and B) and foreign
 * ones, which carry the indexer's `foreign` flag or are of any other token. A foreign stray joins a
 * group of its token only with a proven state, a token program name and a covenant-owned state of
 * the program's family owned by the order id. Anything else is `unproven`, because nothing could
 * build its spend.
 */
export function splitStrayViews(views: readonly TokenUtxoView[], st: OrderState, unboundToken: Hex | null = null): { own: TokenUtxoView[]; foreign: ForeignStrays[]; unproven: UnprovenStray[] } {
  // An unbound curve names no token in its state, so its own token is its custody's.
  const ownTokens = unboundToken ? [unboundToken] : ownTokensOf(st);
  const own: TokenUtxoView[] = [];
  const foreign: ForeignStrays[] = [];
  const unproven: UnprovenStray[] = [];
  for (const v of views) {
    // The order's own tokens are never foreign, whatever a flag says. The builders sweep them with
    // the order's own transfers.
    if (ownTokens.includes(v.token)) {
      own.push(v);
      continue;
    }
    const program = v.program as TokenProgram | undefined;
    const st0 = v.state;
    const usable = !!program && !!st0 && familyOfState(st0) === familyOfProgram(program) && isCovenantOwned(st0) && st0.owner === v.owner;
    if (!usable) {
      unproven.push({ outpoint: `${v.txid}:${v.index}`, token: v.token, amount: big(st0?.amount ?? v.amount) });
      continue;
    }
    const utxo: TokenUtxo = { transactionId: v.txid, index: v.index, amount: v.value, blockDaaScore: String(v.created_daa), covenantId: v.token, state: st0! };
    const g = foreign.find((x) => x.token.covenantId === v.token);
    if (g && g.token.program !== program) unproven.push({ outpoint: `${v.txid}:${v.index}`, token: v.token, amount: big(st0!.amount) });
    else if (g) g.utxos.push(utxo);
    else foreign.push({ token: { covenantId: v.token, program: program! }, utxos: [utxo] });
  }
  return { own, foreign, unproven };
}

/**
 * Turns a resolved placement record (records.ts `resolveRecord`, status 'live') into a snapshot.
 * `strays` come from the indexer when known.
 */
export function snapshotFromRecord(resolved: ResolvedRecord, strays: TokenUtxo[] = [], deadline: bigint | null = null): OrderSnapshot {
  if (resolved.status !== 'live' || !resolved.order) throw new SnapshotError('not-live', `order ${resolved.covenantId} is ${resolved.status}, nothing to spend`);
  return {
    covenantId: resolved.covenantId, order: resolved.order, custody: resolved.custody, ...(resolved.prefund ? { prefund: resolved.prefund } : {}), strays, refundDueDaa: null, deadline, source: 'record',
    ...(resolved.retired ? { retired: resolved.retired } : {}),
    // A Collected order's bought-custody, found on the node at the script its state implies.
    ...(resolved.boughtCustody ? { boughtCustody: resolved.boughtCustody } : {}),
  };
}

/**
 * Builds a snapshot straight from a kob-wasm `CancelItem` (order UTXO, custody and strays), for
 * tests and CLI-provided data.
 */
export function snapshotFromItem(item: CancelItem): OrderSnapshot {
  const covenantId = item.order.covenantId;
  if (!covenantId) throw new SnapshotError('bad-state', 'order UTXO has no covenant id');
  return {
    covenantId, order: item.order, custody: item.custody ?? null, ...(item.prefund ? { prefund: item.prefund } : {}), strays: item.strays ?? [], refundDueDaa: null, deadline: null,
    source: 'chain',
  };
}

// -------------------------------------------------------------------------------------- plan types

/** What the cancel, amend, sweep and refund planners need from the outside world. */
export interface CancelEnv {
  kob: KobWasm;
  /**
   * The wallet's x-only key. It is the maker of every cancelled order and owns funding and top-up
   * tokens.
   */
  maker: Hex;
  /** Where change returns. Defaults to the maker. */
  changeTo?: Hex;
  /** P2PK KAS UTXOs of the maker, used only when the released carriers cannot pay the fee. */
  funding?: KeyUtxo[];
  /**
   * P2PK-owned token UTXOs of the maker, of any token. Each top-up takes its own token's. It is the
   * automatic top-up source of a cancel-replace.
   */
  tokenUtxos?: TokenUtxo[];
  /** Current DAA and UTC clock. Refunds need the DAA as lockTime. */
  clock?: { daa: bigint; unixSeconds?: bigint };
  /**
   * Sompi per mass unit, 100 (the relay minimum) by default. An explicit rate means the fee policy
   * (`fees`) is not asked.
   */
  feeRate?: bigint;
  /**
   * `priority` means a storage-inclusive fee. The default is `relay`, exactly the node's relay
   * floor.
   */
  feeMode?: FeeMode;
  /**
   * Dynamic fee policy and the node's estimate (kob/fee-policy.ts). Every cancel, amend and refund
   * pays the NORMAL bucket. Absent means the floor.
   */
  fees?: FeeContext;
  /** Set by the planner: the pick behind `feeRate`, for the disclosure. */
  feePick?: RatePick;
}

/** Options of the cancel planners. */
export interface CancelOptions {
  /**
   * When strays do not fit the token program's input slots, cancel anyway and abandon (lose) the
   * smallest strays instead of refusing.
   */
  allowAbandonStrays?: boolean;
  /** `planCancelAll`: at most this many orders per transaction. Defaults to 8. */
  maxOrdersPerTx?: number;
  /** `planCancelReplace`: always cancel and re-place, even where an in-place amend would do. */
  noInPlace?: boolean;
  /**
   * Spend none of the order's strays (its own token's and foreign ones), for the private-key
   * signer: it cannot tie a stray to the order from bound data and refuses any
   * (signer/shapes.ts `unsignedNotAdmitted`). The maker's cancel needs only the maker's signature,
   * so the order still ends. The strays stay owned by its ended covenant id, where nothing can
   * move them again. The plan says how many with `cancel.strays-left`.
   */
  leaveStrays?: boolean;
}

/** The `refundOrder` request of kob-wasm. It is not in the shared `ActionRequest` union. */
export interface RefundOrderRequest {
  action: 'refundOrder';
  order: OrderUtxo<OrderState>;
  custody?: TokenUtxo | null;
  /** A sell-first `KobIfdPair`'s B prefund custody. */
  prefund?: TokenUtxo | null;
  /** A mode-1 order's bought-custody, released whole to the maker. */
  boughtCustody?: TokenUtxo | null;
  lockTime: U64;
  funding?: KeyUtxo[];
  change?: Hex | null;
  fee?: { feeRate?: U64 | null };
  ownKeys?: Hex[];
}

/** The `claimOrder` request of kob-wasm (bid-delivery-spec §7, CL1 to CL3). */
export interface ClaimOrderRequest {
  action: 'claimOrder';
  order: OrderUtxo<OrderState>;
  boughtCustody: TokenUtxo;
  tokens: TokenUtxo[];
  place: Replacement | null;
  end: boolean;
  funding: KeyUtxo[];
  change?: Hex | null;
  lockTime: U64;
  records: [];
  fee?: { feeRate?: U64 | null };
}

/** A kob-wasm request that spends orders: cancel, amend, position cancel, refund, sweep or claim. */
export type CancelRequest = CancelOrderRequest | AmendOrderRequest | CancelPositionRequest | RefundOrderRequest | SweepOrderRequest | ClaimOrderRequest;

/** The result of planning a cancel, amend, sweep or refund. */
export interface CancelPlan {
  ok: boolean;
  issues: PlanIssue[];
  request: CancelRequest | null;
  built: BuiltTx | null;
  /** Covenant ids spent by maker cancels and refunds of this tx. */
  cancelIds: Hex[];
  /** Feed for `decodeSigning({expected})`. */
  expected: ExpectedSigning;
  /**
   * Base units of the order's token (a pair order: A) returning to the maker as one P2PK token
   * output (custody, strays and unused top-up).
   */
  tokensReturned: bigint;
  /**
   * A pair order: base units of its quote token B returning to the maker (custody or prefund,
   * strays and unused top-up).
   */
  quoteReturned?: bigint;
  /** KAS released from covenants (order, custody and stray inputs), in sompi. */
  kasReleased: bigint;
  /** Maker funding UTXOs that had to be added to pay the fee. */
  fundingUsed: KeyUtxo[];
  /** Foreign strays returned to the maker, one token output each: token, base units and UTXOs. */
  foreignReturned?: { covenantId: Hex; amount: bigint; utxos: number }[];
  /** A sweep in place (`planSweep`): what returns and what stays for a later sweep. */
  sweep?: SweepSummary;
  /** What a claim (`planClaim`) moves. */
  claim?: ClaimSummary;
}

/**
 * What a sweep moves, per token, and what it leaves. The pre-sign decoder derives the same from the
 * transaction itself.
 */
export interface SweepSummary {
  covenantId: Hex;
  /** Stray UTXOs moved. */
  utxos: number;
  /** KAS carried by the swept strays, which returns with them. */
  kas: bigint;
  tokens: { covenantId: Hex; amount: bigint; utxos: number; foreign: boolean }[];
  /**
   * Strays left with the order for a later sweep, because of another extension commitment or the
   * program's input limit.
   */
  later: number;
  /** Foreign strays without a proven state. Nothing can move them. */
  unproven: number;
}

const issue = (code: string, severity: PlanIssue['severity'], message: string, params?: PlanIssue['params']): PlanIssue => ({ code, severity, message, ...(params ? { params } : {}) });

const failed = (issues: PlanIssue[], cancelIds: Hex[] = []): CancelPlan => ({
  ok: false, issues, request: null, built: null, cancelIds, expected: { cancelIds }, tokensReturned: 0n, kasReleased: 0n, fundingUsed: [],
});

const feeOpts = (env: CancelEnv) => ({ feeRate: env.feeRate != null ? env.feeRate.toString() : null, ...(env.feeMode ? { feeMode: env.feeMode } : {}) });

/**
 * Announces a change key other than the maker. Such a key is an explicit user choice. The plan
 * announces that payment, with the recipient key and the amount read from the built change output,
 * so the pre-sign decoder does not flag it. Any other redirection of funds stays blocking.
 */
function withChange(env: CancelEnv, built: BuiltTx, expected: ExpectedSigning): ExpectedSigning {
  const ci = built.fee.changeOutput;
  if (!env.changeTo || env.changeTo === env.maker || ci == null) return expected;
  return { ...expected, payments: [...(expected.payments ?? []), { pubkey: env.changeTo, amount: big(built.tx.outputs[ci].value) }] };
}

const kobBuild = (env: CancelEnv, r: CancelRequest): BuiltTx => {
  const g = guardRequest(r, { maker: env.maker, changeTo: env.changeTo });
  return env.kob.build(g as unknown as ActionRequest);
};

/**
 * Slot limits of the token program that an order's token template hash names, from the pinned
 * templates of the wasm build.
 */
export function tokenSlotsFor(kob: KobWasm, tokenTplHash: Hex): { inputs: number; outputs: number } | null {
  const t = kob.templates().find((x) => x.hash === tokenTplHash && x.tokenSlots);
  return t?.tokenSlots ? { inputs: t.tokenSlots[0], outputs: t.tokenSlots[1] } : null;
}

/**
 * Token input slots of a token program by name, since foreign strays carry their program's name.
 * Null for anything that is not a pinned token program.
 */
export function programSlots(kob: KobWasm, program: string): number | null {
  const t = kob.templates().find((x) => x.name === program && x.tokenSlots);
  return t?.tokenSlots ? t.tokenSlots[0] : null;
}

/**
 * One token's strays as one transfer can take them. These share `ext` (default: the first one's),
 * largest first, at most `room`. The rest is returned apart, because of another extension
 * commitment or the program's input limit.
 */
function pickStrays(utxos: readonly TokenUtxo[], ext: Hex | null | undefined, room: number): { take: TokenUtxo[]; otherExt: TokenUtxo[]; over: TokenUtxo[] } {
  if (!utxos.length) return { take: [], otherExt: [], over: [] };
  const e = ext !== undefined && ext !== null && utxos.some((u) => extensionMatches(u.state, ext)) ? ext : extensionOfState(utxos[0]!.state);
  const same = utxos.filter((u) => extensionMatches(u.state, e));
  const otherExt = utxos.filter((u) => !extensionMatches(u.state, e));
  const sorted = [...same].sort((a, b) => (big(b.state.amount) > big(a.state.amount) ? 1 : big(b.state.amount) < big(a.state.amount) ? -1 : 0));
  const n = Math.max(room, 0);
  return { take: sorted.slice(0, n), otherExt, over: sorted.slice(n) };
}

const outpointOf = (u: { transactionId: Hex; index: number }): string => `${u.transactionId}:${u.index}`;

// ------------------------------------------------------------------------------------ funding loop

/**
 * Builds with no P2PK funding first. When kob-wasm reports insufficient funds, because the carriers
 * are smaller than the fee, it adds maker UTXOs and retries. It picks the smallest single UTXO that
 * covers the shortfall, else the largest first. Any other build error is returned as an issue.
 */
function buildWithFunding(
  env: CancelEnv,
  make: (funding: KeyUtxo[]) => CancelRequest,
  initial: KeyUtxo[] = [],
): { built: BuiltTx; request: CancelRequest; fundingUsed: KeyUtxo[]; issues: PlanIssue[] } | { error: PlanIssue } {
  const r = buildWithFundingAt(env, make, initial);
  if (!('error' in r)) return r;
  // The wallet cannot pay the fee at the picked rate. Try the floor before giving up, so the
  // estimate cannot make a payable cancel impossible.
  const low = atFloor(env);
  if (!low) return r;
  const floorRequest = (funding: KeyUtxo[]): CancelRequest => {
    const q = make(funding) as CancelRequest & { fee?: Record<string, unknown> };
    return { ...q, fee: { ...(q.fee ?? {}), feeRate: low.feeRate!.toString() } } as CancelRequest;
  };
  const again = buildWithFundingAt(low, floorRequest, initial);
  return 'error' in again ? r : again;
}

function buildWithFundingAt(
  env: CancelEnv,
  make: (funding: KeyUtxo[]) => CancelRequest,
  initial: KeyUtxo[] = [],
): { built: BuiltTx; request: CancelRequest; fundingUsed: KeyUtxo[]; issues: PlanIssue[] } | { error: PlanIssue } {
  const pool = (env.funding ?? []).filter((f) => f.pubkey === env.maker).sort((a, b) => (big(b.amount) > big(a.amount) ? 1 : big(b.amount) < big(a.amount) ? -1 : 0));
  let used: KeyUtxo[] = [...initial];
  for (let attempt = 0; attempt < 8; attempt++) {
    const first = make(used);
    try {
      // The total fee cap. A fee above it is rebuilt once at a lower rate (fee-policy.ts).
      const { built, request, rate } = buildWithCap(env.fees?.policy, first, (r) => kobBuild(env, r));
      recordFee(env, built, rate);
      const issues = used.length > initial.length ? [issue('cancel.funding-added', 'info', 'the released carriers do not cover the network fee: a maker funding UTXO pays it', { inputs: used.length })] : [];
      return { built, request, fundingUsed: used, issues };
    } catch (e) {
      const msg = e instanceof KobError ? e.message : String(e);
      const m = /insufficient funds: need (\d+) sompi, have (\d+) sompi/.exec(msg);
      if (!m) return { error: issue('cancel.build-failed', 'error', msg) };
      const deficit = BigInt(m[1]) - BigInt(m[2]) + FUNDING_HEADROOM;
      const rest = pool.filter((p) => !used.includes(p));
      if (!rest.length) {
        return { error: issue('cancel.insufficient-funds', 'error', `not enough KAS: ${deficit - FUNDING_HEADROOM} sompi short and no funding UTXO left`, { shortfall: deficit - FUNDING_HEADROOM }) };
      }
      const single = [...rest].reverse().find((p) => big(p.amount) >= deficit);
      if (single) used = [...used, single];
      else used = [...used, rest[0]];
    }
  }
  return { error: issue('cancel.insufficient-funds', 'error', 'could not fund the network fee within 8 attempts') };
}

// -------------------------------------------------------------------------- helpers over snapshots

const totalAmount = (xs: TokenUtxo[]): bigint => xs.reduce((s, x) => s + big(x.state.amount), 0n);
/**
 * The token a list of token UTXOs is of, as a finding param. None when they are of several or none.
 */
const tokenOfAll = (xs: readonly { covenantId?: Hex | null }[]): { token?: Hex } => (xs.length && xs[0]!.covenantId && xs.every((x) => x.covenantId === xs[0]!.covenantId) ? { token: xs[0]!.covenantId } : {});
const custodyUtxos = (s: { custody?: TokenUtxo | null; prefund?: TokenUtxo | null }): TokenUtxo[] => [s.custody ?? null, s.prefund ?? null].filter((x): x is TokenUtxo => !!x);
const kasOf = (s: OrderSnapshot): bigint =>
  big(s.order.amount) + custodyUtxos(s).reduce((a, x) => a + big(x.amount), 0n) + s.strays.reduce((a, x) => a + big(x.amount), 0n) +
  (s.foreign ?? []).reduce((a, g) => a + g.utxos.reduce((b, x) => b + big(x.amount), 0n), 0n);
const foreignReturnedOf = (gs: readonly ForeignStrays[]): CancelPlan['foreignReturned'] =>
  gs.length ? gs.map((g) => ({ covenantId: g.token.covenantId, amount: totalAmount(g.utxos), utxos: g.utxos.length })) : undefined;

/**
 * One own token of a prepared order: its program's input slots, the extension commitment of its
 * transfer (null for no input) and its inputs.
 */
interface TokenGroup { token: Hex; role: 'base' | 'quote'; slots: number; ext: Hex | null; inputs: number; program: TokenProgram | null }
interface Prepared {
  item: CancelItem; snap: OrderSnapshot; issues: PlanIssue[];
  /** The order token's (A's) slots and extension commitment. */
  slots: number; ext: Hex | null;
  /** Every own token. A pair order has A and B. */
  groups: TokenGroup[];
  foreign: ForeignStrays[];
}

/**
 * The custody UTXOs of a snapshot that hold `token`. By the state's custodies, the first is
 * `custody` and the second `prefund`.
 */
function custodiesOfToken(snap: OrderSnapshot, cs: readonly CustodyFact[], token: Hex): TokenUtxo[] {
  return [cs[0]?.token === token ? snap.custody : null, cs[1]?.token === token ? (snap.prefund ?? null) : null].filter((x): x is TokenUtxo => !!x);
}

/**
 * What returns to the maker per role when the custodies and strays of a prepared order are
 * released: base (A) and quote (B).
 */
function returnedOf(item: CancelItem, snap: OrderSnapshot): { base: bigint; quote: bigint } {
  const toks = ownTokenFacts(snap.order.state);
  const roleOf = (u: TokenUtxo, k: number | null): 'base' | 'quote' => {
    const cs = custodiesOf(snap.order.state);
    const token = k !== null ? cs[k]?.token : u.covenantId;
    return toks.find((t) => t.covenantId === token)?.role ?? 'base';
  };
  let base = 0n;
  let quote = 0n;
  const add = (u: TokenUtxo | null | undefined, k: number | null) => {
    if (!u) return;
    if (roleOf(u, k) === 'quote') quote += big(u.state.amount);
    else base += big(u.state.amount);
  };
  add(item.custody, 0);
  add(item.prefund, 1);
  for (const s of item.strays ?? []) add(s, null);
  return { base, quote };
}

/**
 * Foreign strays a cancel takes. A cancel is the last spend of the order, and after it nothing can
 * move them. Per token it takes those sharing one extension commitment within the program's inputs.
 * The rest, and every foreign stray without a proven state or program, is reported as left behind.
 */
function prepareForeign(env: CancelEnv, snap: OrderSnapshot, opts: CancelOptions, issues: PlanIssue[]): ForeignStrays[] | { error: PlanIssue[] } {
  const left = (u: { outpoint: string; amount: bigint; token?: Hex | null }) =>
    issues.push(issue('cancel.stray-other-token', 'warning', 'a stray of another token cannot be swept by this cancel and is left behind', { outpoint: u.outpoint, amount: u.amount, ...(u.token ? { token: u.token } : {}) }));
  for (const u of snap.foreignUnproven ?? []) left(u);
  const own = ownTokensOf(snap.order.state);
  const out: ForeignStrays[] = [];
  for (const g of snap.foreign ?? []) {
    const room = programSlots(env.kob, g.token.program);
    if (room === null || own.includes(g.token.covenantId)) {
      // Not a pinned token program, so nothing here can build its spend.
      for (const u of g.utxos) left({ outpoint: outpointOf(u), amount: big(u.state.amount) });
      continue;
    }
    const p = pickStrays(g.utxos, null, room);
    for (const u of p.otherExt) {
      issues.push(issue('cancel.stray-other-extension', 'warning', 'a stray token with another extension commitment cannot be swept together with the rest and is left behind', { outpoint: outpointOf(u), amount: big(u.state.amount), order: snap.covenantId, ...(u.covenantId ? { token: u.covenantId } : {}) }));
    }
    if (p.over.length) {
      if (!opts.allowAbandonStrays) {
        const n = p.take.length + p.over.length;
        return { error: [issue('cancel.strays-exceed-slots', 'error', `the order has ${n} stray token UTXOs but one transaction can move only ${room} of them: sweeping them is impossible, cancelling would abandon the rest`, { strays: n, room })] };
      }
      issues.push(issue('cancel.strays-abandoned', 'warning', `${p.over.length} stray token UTXO(s) do not fit the transaction and are abandoned (lost when the order closes)`, { count: p.over.length, amount: totalAmount(p.over), order: snap.covenantId, ...tokenOfAll(p.over) }));
    }
    if (p.take.length) out.push({ token: g.token, utxos: p.take });
  }
  return out;
}

/**
 * Checks maker, custodies and strays of one snapshot and trims strays to what one transaction can
 * carry. The trimming is per own token. A pair order has A and B, each its own transfer with its
 * own program slots and extension commitment. `extra` is the top-up inputs per token, for a
 * cancel-replace.
 */
function prepare(env: CancelEnv, snap0: OrderSnapshot, opts: CancelOptions, extra: ReadonlyMap<Hex, number> = new Map()): Prepared | { error: PlanIssue[] } {
  const issues: PlanIssue[] = [];
  let snap = snap0;
  if (opts.leaveStrays) {
    // the bought-custody is the order's holding, not a stray: it goes back with the cancel
    const bought = snap0.boughtCustody ? outpointOf(snap0.boughtCustody) : null;
    const strays = snap0.strays.filter((x) => outpointOf(x) === bought);
    const left = snap0.strays.length - strays.length + (snap0.foreign ?? []).reduce((a, g) => a + g.utxos.length, 0);
    if (left > 0) issues.push(issue('cancel.strays-left', 'warning', `${left} stray token UTXO(s) stay with the order when it closes: this signer moves none; a wallet extension can sweep them first`, { count: left, order: snap0.covenantId }));
    snap = { ...snap0, strays, foreign: [] };
  }
  const st = snap.order.state;
  if (st.state.maker !== env.maker) {
    return { error: [issue('cancel.not-maker', 'error', 'this order belongs to another key: only its maker can cancel it', { covenantId: snap.covenantId })] };
  }
  // An unbound curve, created in its token's genesis, names no token in its state. Its token is its
  // custody's, which is the output of the curve's own transaction. The builder refuses any other.
  const isUnbound = curveFactsOf(st)?.unbound ?? false;
  const unbound = isUnbound ? unboundCustodyToken(snap) : null;
  const cs = custodiesOf(st).map((c) => (unbound ? { ...c, token: unbound } : c));
  if (((cs[0]?.amount ?? 0n) > 0n && !snap.custody) || (isUnbound && !unbound)) {
    return { error: [issue('cancel.custody-missing', 'error', 'the order\'s custody token UTXO is unknown: refresh the order from the indexer or node', { covenantId: snap.covenantId })] };
  }
  if ((cs[1]?.amount ?? 0n) > 0n && !snap.prefund) {
    return { error: [issue('cancel.prefund-missing', 'error', 'the order\'s prefund custody (its second token UTXO) is unknown: refresh the order from the indexer or node', { covenantId: snap.covenantId })] };
  }
  // A mode-1 order's bought-custody goes back with the cancel (CL4). The builder takes it among the
  // strays.
  const bf = boughtOf(st);
  const bc = bf ? (snap.boughtCustody ?? null) : null;
  if (bf && !bc) {
    return { error: [issue('cancel.bought-missing', 'error', 'the token UTXO holding what this order bought is unknown: refresh the order from the indexer', { covenantId: snap.covenantId })] };
  }
  const toks = ownTokenFacts(st).map((t) => (unbound ? { ...t, covenantId: unbound } : t));
  const ownIds = toks.map((t) => t.covenantId);
  // A stray of another token, none of the order's own, cannot join the order's own transfers. The
  // builder would refuse the whole cancel, so the stray is left behind and reported instead of
  // making the order uncancellable.
  const own = snap.strays.filter((s) => {
    if (bc && outpointOf(s) === outpointOf(bc)) return false;
    if (ownIds.includes(s.covenantId ?? '')) return true;
    issues.push(issue('cancel.stray-other-token', 'warning', 'a stray of another token cannot be swept by this cancel and is left behind', { outpoint: outpointOf(s), amount: big(s.state.amount), ...(s.covenantId ? { token: s.covenantId } : {}) }));
    return false;
  });
  if (snap.straysUnknown) {
    issues.push(issue('cancel.strays-unknown', 'warning', 'the stray tokens of this order could not be read: any that exist are not swept by this cancel and are lost when it closes', { cut: snap.straysCut === true ? 1 : 0, ...(snap.straysBeyond ? { beyond: snap.straysBeyond } : {}) }));
  }
  const kept: TokenUtxo[] = [];
  const groups: TokenGroup[] = [];
  for (const t of toks) {
    const held = custodiesOfToken(snap, cs, t.covenantId);
    const forced = bc && bf!.token === t.covenantId ? [{ ...bc, covenantId: t.covenantId }] : [];
    const mine = own.filter((s) => s.covenantId === t.covenantId);
    // The transfer's extension commitment is the custody's, else the one the state names when a
    // stray carries it, else the first stray's.
    const named = t.ext !== null && mine.some((s) => extensionMatches(s.state, t.ext)) ? t.ext : null;
    const ext = (held[0] ? extensionOfState(held[0].state) : null) ?? (forced[0] ? extensionOfState(forced[0].state) : null) ?? named ?? (mine[0] ? extensionOfState(mine[0].state) : null) ?? (t.role === 'base' ? extensionOf(st) : null);
    // Strays with another extension commitment cannot share one transfer with the rest (a kob-wasm
    // rule). They are reported and not silently moved.
    let strays = mine.filter((s) => {
      if (!extensionMatches(s.state, ext)) {
        issues.push(issue('cancel.stray-other-extension', 'warning', 'a stray token with another extension commitment cannot be swept together with the rest and is left behind', { outpoint: outpointOf(s), amount: big(s.state.amount), order: snap.covenantId, ...(s.covenantId ? { token: s.covenantId } : {}) }));
        return false;
      }
      return true;
    });
    const slots = tokenSlotsFor(env.kob, t.tplHash)?.inputs ?? 3;
    const room = slots - held.length - forced.length - (extra.get(t.covenantId) ?? 0);
    if (strays.length > room) {
      if (!opts.allowAbandonStrays) {
        return {
          error: [issue('cancel.strays-exceed-slots', 'error', `the order has ${strays.length} stray token UTXOs but one transaction can move only ${Math.max(room, 0)} of them: sweeping them is impossible, cancelling would abandon the rest`, { strays: strays.length, room: Math.max(room, 0) })],
        };
      }
      strays = [...strays].sort((a, b) => (big(b.state.amount) > big(a.state.amount) ? 1 : -1));
      const dropped = strays.slice(Math.max(room, 0));
      strays = strays.slice(0, Math.max(room, 0));
      // A twin (exactly a held custody's state) is never swept, so only the others are worth a sweep
      // first; the twins that do not fit are counted apart (finding R9B-L1).
      const heldStates = new Set(held.map((h) => `${h.covenantId ?? ''}|${JSON.stringify(h.state)}`));
      const twinsLeft = dropped.filter((s) => heldStates.has(`${s.covenantId ?? ''}|${JSON.stringify(s.state)}`));
      const movable = dropped.filter((s) => !twinsLeft.includes(s));
      if (movable.length) issues.push(issue('cancel.strays-abandoned', 'warning', `${movable.length} stray token UTXO(s) do not fit the transaction and are abandoned (lost when the order closes)`, { count: movable.length, amount: totalAmount(movable), order: snap.covenantId, ...tokenOfAll(movable) }));
      if (twinsLeft.length) issues.push(issue('cancel.twins-abandoned', 'warning', `${twinsLeft.length} stray token UTXO(s) identical to the custody do not fit the transaction and are left behind (lost when the order closes; no sweep can move them)`, { count: twinsLeft.length, amount: totalAmount(twinsLeft), order: snap.covenantId, ...tokenOfAll(twinsLeft) }));
    }
    kept.push(...forced, ...strays);
    const inputs = held.length + forced.length + strays.length;
    groups.push({ token: t.covenantId, role: t.role, slots, ext: inputs ? ext : null, inputs, program: programOfHash(t.tplHash) });
  }
  const foreign = prepareForeign(env, snap, opts, issues);
  if (!Array.isArray(foreign)) return foreign;
  const item: CancelItem = { order: snap.order, custody: snap.custody, ...(snap.prefund ? { prefund: snap.prefund } : {}), strays: kept, ...(snap.retired ? { retired: snap.retired } : {}) };
  const first = groups[0]!;
  const baseExt = (snap.custody && cs[0]?.token === first.token ? extensionOfState(snap.custody.state) : null) ?? first.ext ?? extensionOf(st) ?? null;
  return { item, snap: { ...snap, strays: kept, boughtCustody: bc, foreign }, issues, slots: first.slots, ext: baseExt, groups, foreign };
}

const isErr = (p: Prepared | { error: PlanIssue[] }): p is { error: PlanIssue[] } => 'error' in p;

/**
 * An order under a retired template is only cancelled by its maker. Every other planner refuses it
 * with this plan.
 */
const retiredOnly = (snap: OrderSnapshot): CancelPlan | null =>
  snap.retired
    ? failed([issue('cancel.retired-cancel-only', 'error', 'this order is under an older contract version: this app only cancels it', { covenantId: snap.covenantId })], [snap.covenantId])
    : null;

/** `quoteReturned` of a plan when the order owns a quote token (a pair order), else nothing. */
const quoteField = (snap: OrderSnapshot, quote: bigint): { quoteReturned?: bigint } => (ownTokenFacts(snap.order.state).some((t) => t.role === 'quote') ? { quoteReturned: quote } : {});

// -------------------------------------------------------------------------------------- planCancel

/**
 * Cancels one order with the maker's signature (SIGHASH_ALL). Custodies and strays, of A and of B
 * for a pair order, are swept to the maker in the same tx.
 */
export function planCancel(env0: CancelEnv, order: OrderSnapshot, opts: CancelOptions = {}): CancelPlan {
  const env = withUrgency(env0, 'normal');
  const p = prepare(env, order, opts);
  if (isErr(p)) return failed(p.error);
  const make = (funding: KeyUtxo[]): CancelRequest => ({
    action: 'cancelOrder', order: p.item.order, ...(order.retired ? { retired: order.retired } : {}), custody: p.item.custody ?? null, ...(p.item.prefund ? { prefund: p.item.prefund } : {}), strays: p.item.strays ?? [],
    tokens: [], funding, change: env.changeTo ?? null, replace: null, ...(p.foreign.length ? { foreign: p.foreign } : {}), lockTime: '0', records: [], fee: feeOpts(env),
  });
  const r = buildWithFunding(env, make);
  if ('error' in r) return failed([...p.issues, r.error], [order.covenantId]);
  const foreignReturned = foreignReturnedOf(p.foreign);
  const back = returnedOf(p.item, p.snap);
  return {
    ok: true, issues: [...p.issues, ...r.issues], request: r.request, built: r.built, cancelIds: [order.covenantId], expected: withChange(env, r.built, { cancelIds: [order.covenantId] }),
    tokensReturned: back.base, ...quoteField(order, back.quote), kasReleased: kasOf(p.snap), fundingUsed: r.fundingUsed,
    ...(foreignReturned ? { foreignReturned } : {}),
  };
}

// ------------------------------------------------------------------------------- planCancelReplace

/** What a cancel-replace places in place of the old order. */
export interface ReplacementSpec {
  order: OrderState;
  /** KAS on the new order UTXO (carrier or escrow). */
  value: bigint;
  /**
   * KAS on the new custody and token change outputs. Defaults to the carrier of the old custody.
   */
  tokenCarrier?: bigint | null;
  /** Day orders: the deadline in UTC unix seconds, for the placement record. */
  deadline?: bigint | null;
}

/**
 * Picks the cheapest set of maker P2PK token UTXOs of `token` that covers `amount`. It uses the
 * fewest inputs and prefers the smallest sufficient single UTXO.
 *
 * Unlike a placement (funding.ts `selectTokens`), a top-up does not fill the spare slots with the
 * wallet's smallest UTXOs. Its slots (`maxInputs`) are what the old custody and the swept strays
 * leave of the program's input slots, and the stray trimming re-runs with the top-up counted
 * (`prepare(..., topUps)`). An extra wallet UTXO would push a stray out of the sweep, and the stray
 * would stay behind on the cancelled order's id.
 *
 * A top-up joins the plain custody in one output, so only plain UTXOs qualify. One with a borrow
 * setting would mix settings, which the builder refuses.
 */
function pickTokens(pool: TokenUtxo[], token: Hex, amount: bigint, ext: Hex | null, maker: Hex, maxInputs: number, program: TokenProgram | null = null): TokenUtxo[] | null {
  const usable = pool.filter((t) => (!t.covenantId || t.covenantId === token) && isKeyOwned(t.state, program) && isPlainState(t.state) && t.state.owner === maker && extensionMatches(t.state, ext));
  const sorted = [...usable].sort((a, b) => (big(b.state.amount) > big(a.state.amount) ? 1 : big(b.state.amount) < big(a.state.amount) ? -1 : 0));
  const single = [...sorted].reverse().find((t) => big(t.state.amount) >= amount);
  if (single) return [single];
  const picked: TokenUtxo[] = [];
  let sum = 0n;
  for (const t of sorted) {
    if (picked.length >= maxInputs) break;
    picked.push(t);
    sum += big(t.state.amount);
    if (sum >= amount) return picked;
  }
  return null;
}

/**
 * Order-state fields an in-place amend keeps (kob-protocol `payload::check_amend_terms`). An ask's
 * custody, owned by the order's id, stays exact and of the extension commitment the state pins.
 */
const AMEND_KEEPS = ['maker', 'tokenCovId', 'tokenTplHash', 'tplPrefixLen', 'tplSuffixLen', 'extensionCommitment', 'scale', 'amountLeft'] as const;
/**
 * A plain bid owns no custody, because its quantity is its escrow. It keeps its maker, its token
 * (with the pinned delivery extension) and its scale.
 */
const AMEND_KEEPS_BID = ['maker', 'tokenCovId', 'tokenTplHash', 'tplPrefixLen', 'tplSuffixLen', 'extensionCommitment', 'scale', 'mode', 'recvThreshold', 'topupTip', 'bought'] as const;

/**
 * Whether an amendment can be in place (kob-protocol `AmendOrder`).
 *
 * That holds for a plain ask amended to the same kind that keeps the maker, the token, the scale
 * and `amountLeft`. Price, tip, minimum fill, time in force, timing and decay may change. The
 * custody must be known, there must be no strays and no top-up tokens. Only a cancel sweeps strays,
 * and an in-place amend leaves them where they are. The maker's cancel then continues the order's
 * covenant id and the custody never moves, so no token program is revealed. Pair orders are never
 * amended in place, they use cancel-replace.
 */
export function amendsInPlace(order: OrderSnapshot, rep: OrderState, extraTokens?: TokenUtxo[]): boolean {
  const old = order.order.state;
  if (old.kind !== rep.kind) return false;
  const a = old.state as unknown as Record<string, string>;
  const b = rep.state as unknown as Record<string, string>;
  // A bid follows the same safety rules as an ask without the custody, because there is nothing to
  // keep exact. Strays stay where they are, so only a cancel-replace sweeps them. A bid that holds
  // bought tokens is replaced: the builder amends in place only an order with nothing bought, and
  // the cancel-replace returns the bought tokens to the maker.
  const foreign = (order.foreign ?? []).length > 0;
  if (isKind(old, 'KobBid') && BigInt(a.bought ?? '0') !== 0n) return false;
  if (isKind(old, 'KobBid')) return !order.strays.length && !foreign && !order.straysUnknown && (extraTokens?.length ?? 0) === 0 && AMEND_KEEPS_BID.every((k) => a[k] === b[k]);
  // A curve is amended in place whatever its strays, because its custody never moves. An unbound
  // one is bound to its custody's token.
  if (old.kind === 'KobCurveAsk') {
    if (!order.custody || (extraTokens?.length ?? 0) > 0) return false;
    const token = /^0{64}$/.test(a.tokenCovId!) ? order.custody.covenantId : a.tokenCovId;
    return b.tokenCovId === token && AMEND_KEEPS.every((k) => k === 'tokenCovId' || a[k] === b[k]) && a.total === b.total;
  }
  if (!isKind(old, 'KobAsk')) return false;
  if (order.strays.length || foreign || (extraTokens?.length ?? 0) > 0 || !order.custody) return false;
  return AMEND_KEEPS.every((k) => a[k] === b[k]);
}

/**
 * The in-place amend. The maker's cancel continues the order's covenant id with the new state, and
 * the order's carrier pays the fee, so there is no change.
 */
function planAmendInPlace(env: CancelEnv, order: OrderSnapshot, replacement: ReplacementSpec): CancelPlan {
  if (order.order.state.state.maker !== env.maker) {
    return failed([issue('cancel.not-maker', 'error', 'this order belongs to another key: only its maker can amend it', { covenantId: order.covenantId })]);
  }
  // A bid topped up (more escrow than the order holds) states its value even before funding is
  // added. The builder then reports the shortfall and the funding loop adds maker UTXOs. Otherwise
  // the order's own value pays the fee and the continuation keeps the rest.
  const topUp = replacement.value > big(order.order.amount);
  const make = (funding: KeyUtxo[]): CancelRequest => ({
    action: 'amendOrder', order: order.order, amended: replacement.order, value: funding.length || topUp ? replacement.value.toString() : null, funding,
    ...(curveFactsOf(order.order.state)?.unbound && order.custody ? { custody: order.custody } : {}),
    change: env.changeTo ?? null, lockTime: '0', deadline: replacement.deadline != null ? replacement.deadline.toString() : null, records: [], fee: feeOpts(env),
  });
  const r = buildWithFunding(env, make);
  if ('error' in r) return failed([r.error], [order.covenantId]);
  // The continuation is output 0. Its value is the order's value less the fee it paid (no funding),
  // or the planned value plus at most a tiny change it took.
  const kasLocked = big(r.built.tx.outputs[0].value);
  const base = r.fundingUsed.length ? replacement.value : big(order.order.amount);
  if (kasLocked < base - big(r.built.fee.fee) || kasLocked > base + TINY_CHANGE_MAX) {
    return failed([issue('cancel.build-failed', 'error', `the built amend leaves ${kasLocked} sompi on the order, not about ${base}`)], [order.covenantId]);
  }
  const inPlaceIssue = isKind(order.order.state, 'KobBid')
    ? issue('cancel.amend-in-place-bid', 'info', 'amended in place: the buy order keeps its id and its KAS stays on the order (no new order, a much smaller fee)')
    : issue('cancel.amend-in-place', 'info', 'amended in place: the order keeps its id and its tokens stay in custody (no token transfer)');
  return {
    ok: true, issues: [inPlaceIssue, ...r.issues],
    request: r.request, built: r.built, cancelIds: [order.covenantId],
    expected: withChange(env, r.built, {
      cancelIds: [order.covenantId], orders: [replacement.order], kasLocked,
      ...(curveFactsOf(order.order.state)?.unbound && order.custody?.covenantId ? { binds: { [order.covenantId]: order.custody.covenantId } } : {}),
    }),
    tokensReturned: 0n, kasReleased: big(order.order.amount), fundingUsed: r.fundingUsed,
  };
}

/**
 * Cancel and new placement in one atomic transaction, which is an amendment.
 *
 * The replacement takes its tokens from the old custodies, the swept strays and, when those are not
 * enough, maker tokens (`extraTokens`, or picked from `env.tokenUtxos`), per token. A pair order
 * has A and B, and the replacement must trade the same pair. An armed stop is replaced unarmed
 * (docs/spec/matcher.md section 10, rule 9). A plain ask whose new terms keep its custody exact is
 * amended in place instead (`amendsInPlace`), and `opts.noInPlace` forces the cancel-replace.
 */
export function planCancelReplace(env0: CancelEnv, order: OrderSnapshot, replacement: ReplacementSpec, extraTokens?: TokenUtxo[], opts: CancelOptions = {}): CancelPlan {
  const env = withUrgency(env0, 'normal');
  const rep = replacement.order;
  const old = order.order.state;
  const issues: PlanIssue[] = [];
  const only = retiredOnly(order);
  if (only) return only;
  if (rep.state.maker !== env.maker) return failed([issue('cancel.replacement-wrong-maker', 'error', 'the replacement must belong to the wallet key')], [order.covenantId]);
  // An unbound curve's token is its custody's, and its amend binds it.
  const oldToken = curveFactsOf(old)?.unbound ? (order.custody?.covenantId ?? tokenCovIdOf(old)) : tokenCovIdOf(old);
  if (tokenCovIdOf(rep) !== oldToken || quoteCovIdOf(rep) !== quoteCovIdOf(old)) {
    return failed([issue('cancel.replacement-wrong-token', 'error', 'the replacement must trade the same token (a pair order: the same pair) as the cancelled order')], [order.covenantId]);
  }
  if (!opts.noInPlace && amendsInPlace(order, rep, extraTokens)) return planAmendInPlace(env, order, replacement);
  // The new order starts with nothing bought. The cancel returns the old bought-custody.
  let newState = 'bought' in rep.state && big(String((rep.state as { bought?: string }).bought ?? '0')) !== 0n ? ({ ...rep, state: { ...rep.state, bought: '0' } } as OrderState) : rep;
  const armedNow = 'armed' in rep.state ? big((rep.state as { armed: string }).armed) : 0n;
  if (armedNow !== 0n) {
    newState = { ...newState, state: { ...newState.state, armed: '0' } } as OrderState;
    issues.push(issue('cancel.replacement-restarts-unarmed', 'info', 'an amended stop starts unarmed and must trigger again'));
  } else if ('armed' in old.state && big((old.state as { armed: string }).armed) !== 0n && ('armed' in rep.state)) {
    issues.push(issue('cancel.replacement-restarts-unarmed', 'info', 'an amended stop starts unarmed and must trigger again'));
  }
  // What the replacement must hold, per token. A pair order has custodies of A, B or both.
  const needs = new Map<Hex, bigint>();
  for (const c of custodiesOf(newState)) if (c.amount > 0n) needs.set(c.token, (needs.get(c.token) ?? 0n) + c.amount);
  const p0 = prepare(env, order, opts);
  if (isErr(p0)) return failed(p0.error, [order.covenantId]);
  const haveOf = (p: Prepared, token: Hex): bigint => totalAmount([...custodyUtxos(p.item), ...(p.item.strays ?? [])].filter((u) => (u.covenantId ?? tokenCovIdOf(old)) === token));
  let tokens = extraTokens ?? [];
  const topUps = new Map<Hex, number>();
  for (const [token, need] of needs) {
    const supplied = totalAmount(tokens.filter((t) => (t.covenantId ?? token) === token));
    const have = haveOf(p0, token);
    if (need <= have + supplied) {
      topUps.set(token, tokens.filter((t) => (t.covenantId ?? token) === token).length);
      continue;
    }
    if (extraTokens) return failed([...p0.issues, issue('cancel.insufficient-tokens', 'error', 'the supplied top-up tokens do not cover the replacement\'s amount', { need, have: have + supplied })], [order.covenantId]);
    const g = p0.groups.find((x) => x.token === token);
    const ext = g?.ext ?? (token === tokenCovIdOf(newState) ? extensionOf(newState) : pairExtFor(newState, token));
    const picked = pickTokens(env.tokenUtxos ?? [], token, need - have, ext ?? null, env.maker, Math.max((g?.slots ?? 3) - (g?.inputs ?? 0), 0), g?.program ?? null);
    if (!picked) return failed([...p0.issues, issue('cancel.insufficient-tokens', 'error', 'not enough free tokens to top the replacement up', { need: need - have })], [order.covenantId]);
    tokens = [...tokens, ...picked];
    topUps.set(token, picked.length);
    issues.push(issue('cancel.top-up', 'info', 'the replacement needs more tokens than the order holds: free tokens are added', { amount: totalAmount(picked) }));
  }
  // Top-up inputs share the token transfer, so the stray trimming re-runs with the extra token
  // inputs counted.
  const p = prepare(env, order, opts, topUps);
  if (isErr(p)) return failed(p.error, [order.covenantId]);
  const firstCustody = p.item.custody ?? p.item.prefund ?? null;
  const carrier = replacement.tokenCarrier ?? (firstCustody ? big(firstCustody.amount) : tokens[0] ? big(tokens[0].amount) : 0n);
  const rp: Replacement = {
    order: newState, value: replacement.value.toString(), tokenCarrier: needs.size ? carrier.toString() : null, deadline: replacement.deadline != null ? replacement.deadline.toString() : null,
  };
  const make = (funding: KeyUtxo[]): CancelRequest => ({
    action: 'cancelOrder', order: p.item.order, custody: p.item.custody ?? null, ...(p.item.prefund ? { prefund: p.item.prefund } : {}), strays: p.item.strays ?? [], tokens, funding,
    change: env.changeTo ?? null, replace: rp, ...(p.foreign.length ? { foreign: p.foreign } : {}), lockTime: '0', records: [], fee: feeOpts(env),
  });
  const r = buildWithFunding(env, make);
  if ('error' in r) return failed([...issues, ...p.issues, r.error], [order.covenantId]);
  // The replacement is output 0. It holds `replacement.value`, or more when a tiny change rode on
  // it (kob-protocol's change rule).
  const extra = big(r.built.tx.outputs[0].value) - replacement.value;
  if (extra < 0n || extra > TINY_CHANGE_MAX) {
    return failed([issue('cancel.build-failed', 'error', `the built replacement holds ${extra} sompi more than planned`)], [order.covenantId]);
  }
  const roleOfToken = (token: Hex): 'base' | 'quote' => ownTokenFacts(newState).find((t) => t.covenantId === token)?.role ?? 'base';
  const needBase = [...needs].filter(([t]) => roleOfToken(t) === 'base').reduce((a, [, v]) => a + v, 0n);
  const needQuote = [...needs].filter(([t]) => roleOfToken(t) === 'quote').reduce((a, [, v]) => a + v, 0n);
  const pairOrder = !!pairFactsOf(newState);
  const kasLocked = replacement.value + extra + carrier * BigInt(needs.size);
  const back = returnedOf(p.item, p.snap);
  const topBase = totalAmount(tokens.filter((t) => roleOfToken(t.covenantId ?? tokenCovIdOf(newState)) === 'base'));
  const topQuote = totalAmount(tokens.filter((t) => roleOfToken(t.covenantId ?? tokenCovIdOf(newState)) === 'quote'));
  return {
    ok: true, issues: [...issues, ...p.issues, ...r.issues], request: r.request, built: r.built, cancelIds: [order.covenantId],
    expected: withChange(env, r.built, {
      cancelIds: [order.covenantId], orders: [newState],
      ...(needs.size || custodiesOf(newState).length ? { tokensEscrowed: needBase } : {}), ...(pairOrder ? { quoteEscrowed: needQuote } : {}), kasLocked,
    }),
    tokensReturned: back.base + topBase - needBase, ...quoteField(order, back.quote + topQuote - needQuote), kasReleased: kasOf(p.snap), fundingUsed: r.fundingUsed,
  };
}

// ----------------------------------------------------------------------------------- planCancelAll

/**
 * Cancels several orders with the fewest transactions. The orders are a position (an if-done entry
 * with all its exits, or a repeat with its booked exits) or any set.
 *
 * kob-wasm `cancelPosition` covers one maker and one token per tx, and one pair (A and B) for a
 * pair position. Orders are therefore grouped by their own tokens and the extension commitments of
 * their transfers. A group is split when any token's inputs exceed its program's input slots or
 * `maxOrdersPerTx`. A group of one order is a plain cancel. The result is one plan per transaction.
 * They are submitted in order and spend disjoint UTXOs, maker funding included, so a funding UTXO
 * used by one plan is not offered to the later ones.
 */
export function planCancelAll(env0: CancelEnv, orders: OrderSnapshot[], opts: CancelOptions = {}): CancelPlan[] {
  const env = withUrgency(env0, 'normal');
  if (!orders.length) return [failed([issue('cancel.nothing', 'error', 'nothing to cancel')])];
  const maxOrders = Math.max(opts.maxOrdersPerTx ?? 8, 1);
  const plans: CancelPlan[] = [];
  // Groups of orders that one cancelPosition can take. They have the same own tokens and, per
  // token, one extension commitment (null for no input of that token).
  const groups: { key: string; exts: Map<Hex, Hex | null>; members: Prepared[] }[] = [];
  for (const o of orders) {
    const p = prepare(env, o, opts);
    if (isErr(p)) {
      plans.push(failed(p.error, [o.covenantId]));
      continue;
    }
    // An order with foreign strays is cancelled in a transaction of its own, because a plain
    // cancelOrder returns them and cancelPosition moves no other token.
    if (p.foreign.length) {
      groups.push({ key: `own:${o.covenantId}`, exts: new Map(), members: [p] });
      continue;
    }
    const key = p.groups.map((g) => g.token).join('|');
    const fits = groups.find((g) => g.key === key && p.groups.every((t) => t.ext === null || (g.exts.get(t.token) ?? null) === null || g.exts.get(t.token) === t.ext));
    if (fits) {
      fits.members.push(p);
      for (const t of p.groups) if (t.ext !== null) fits.exts.set(t.token, t.ext);
    } else groups.push({ key, exts: new Map(p.groups.map((t) => [t.token, t.ext])), members: [p] });
  }
  // The transactions of one cancel-all are submitted one after the other. A maker funding UTXO
  // spent by one plan must not be offered to the next, because it would be already spent and stop
  // the sequence at step 2.
  const spent = new Set<string>();
  const key = (u: KeyUtxo): string => `${u.transactionId}:${u.index}`;
  for (const group of groups) {
    let chunk: Prepared[] = [];
    let used = new Map<Hex, number>();
    const flush = () => {
      if (chunk.length) {
        const plan = buildPosition({ ...env, funding: (env.funding ?? []).filter((f) => !spent.has(key(f))) }, chunk);
        for (const f of plan.fundingUsed) spent.add(key(f));
        plans.push(plan);
      }
      chunk = [];
      used = new Map();
    };
    for (const p of group.members) {
      const over = p.groups.some((g) => (used.get(g.token) ?? 0) + g.inputs > g.slots);
      if (chunk.length && (over || chunk.length >= maxOrders)) flush();
      chunk.push(p);
      for (const g of p.groups) used.set(g.token, (used.get(g.token) ?? 0) + g.inputs);
    }
    flush();
  }
  return plans;
}

function buildPosition(env: CancelEnv, chunk: Prepared[]): CancelPlan {
  const carried = chunk.flatMap((c) => c.issues);
  if (chunk.length === 1) {
    const only = chunk[0];
    const plan = planCancel(env, only.snap, { allowAbandonStrays: true });
    return { ...plan, issues: [...carried, ...plan.issues.filter((i) => !carried.some((c) => c.code === i.code))] };
  }
  const ids = chunk.map((c) => c.snap.covenantId);
  const make = (funding: KeyUtxo[]): CancelRequest => ({
    action: 'cancelPosition', orders: chunk.map((c) => c.item), funding, change: env.changeTo ?? null, lockTime: '0', tokenCarrier: null, records: [], fee: feeOpts(env),
  });
  const r = buildWithFunding(env, make);
  if ('error' in r) return failed([...carried, r.error], ids);
  const back = chunk.reduce((s, c) => {
    const x = returnedOf(c.item, c.snap);
    return { base: s.base + x.base, quote: s.quote + x.quote };
  }, { base: 0n, quote: 0n });
  return {
    ok: true, issues: [...carried, ...r.issues], request: r.request, built: r.built, cancelIds: ids, expected: withChange(env, r.built, { cancelIds: ids }),
    tokensReturned: back.base, ...quoteField(chunk[0]!.snap, back.quote), kasReleased: chunk.reduce((s, c) => s + kasOf(c.snap), 0n), fundingUsed: r.fundingUsed,
  };
}

// --------------------------------------------------------------------------------------- planSweep

/**
 * The maker's sweep of an order's strays in place (kob-protocol `SweepOrder`, docs/spec/matcher.md
 * section 1.2).
 *
 * The maker's cancel continues the order under the same script, with the same state, price, amount
 * and custodies. Only its UTXO changes, so its 90-day idle window restarts. The cancel returns the
 * strays to the maker, one token output per token. These are strays of its own tokens (a pair order
 * has A and B, each one extension commitment within its program's inputs) and foreign strays (other
 * tokens owned by its id, with the program their state was proven under).
 *
 * What one sweep cannot take stays with the order for a later sweep, because the order is still
 * there. That is another extension commitment or more than the program's inputs. Foreign strays
 * without a proven state are reported.
 *
 * Fee: a plain ask's carrier pays it without funding. Every other kind's value is an escrow, a
 * prefund, carriers or keeper tips, so one maker funding UTXO is added from the start, and more
 * when the fee needs it.
 */
export function planSweep(env0: CancelEnv, snap: OrderSnapshot, opts: Pick<CancelOptions, 'leaveStrays'> = {}): CancelPlan {
  const env = withUrgency(env0, 'normal');
  const only = retiredOnly(snap);
  if (only) return only;
  const st = snap.order.state;
  const cov = snap.covenantId;
  // a sweep moves strays only, and the private-key signer signs none (CancelOptions.leaveStrays)
  if (opts.leaveStrays) return failed([issue('sweep.signer-no-strays', 'error', 'this signer does not move stray tokens: sweep them with a wallet extension (KasWare or Kaspire)', { covenantId: cov })], [cov]);
  if (st.state.maker !== env.maker) {
    return failed([issue('cancel.not-maker', 'error', 'this order belongs to another key: only its maker can sweep its strays', { covenantId: cov })]);
  }
  const issues: PlanIssue[] = [];
  let later = 0;
  const leaveLater = (xs: TokenUtxo[], why: 'extension' | 'slots') => {
    if (!xs.length) return;
    later += xs.length;
    const params = { count: xs.length, amount: totalAmount(xs), ...tokenOfAll(xs) };
    issues.push(why === 'extension'
      ? issue('sweep.later-extension', 'info', `${xs.length} stray token UTXO(s) with another extension commitment stay with the order for another sweep`, params)
      : issue('sweep.later-slots', 'info', `${xs.length} stray token UTXO(s) do not fit this transaction and stay with the order for another sweep`, params));
  };
  const cs = custodiesOf(st);
  // The order lives on, so every custody its state holds must be in the snapshot, which the node
  // confirmed at the script the state implies (node-verify.ts). A view that leaves one out, and
  // perhaps lists it as a stray, must never have it swept: the order would keep its amount with no
  // custody, and nothing could fill, refund or cancel it again (finding R8FX-1).
  if (((cs[0]?.amount ?? 0n) > 0n && !snap.custody) || (curveFactsOf(st)?.unbound && !unboundCustodyToken(snap))) {
    return failed([issue('cancel.custody-missing', 'error', 'the order\'s custody token UTXO is unknown: refresh the order from the indexer or node', { covenantId: cov })], [cov]);
  }
  if ((cs[1]?.amount ?? 0n) > 0n && !snap.prefund) {
    return failed([issue('cancel.prefund-missing', 'error', 'the order\'s prefund custody (its second token UTXO) is unknown: refresh the order from the indexer or node', { covenantId: cov })], [cov]);
  }
  // A held custody is never a stray, whatever list it came from. A twin of the same state at another
  // outpoint is one, and the custody stays.
  const heldAt = new Set([snap.custody, snap.prefund, snap.boughtCustody].flatMap((u) => (u ? [outpointOf(u)] : [])));
  // A twin (exactly a held custody's state at another outpoint) is not told apart from the custody
  // by the transaction's bytes, so the decoder refuses to sweep it: it stays, and a cancel takes it.
  const heldState = new Set([snap.custody, snap.prefund].flatMap((u) => (u ? [`${u.covenantId ?? ''}|${JSON.stringify(u.state)}`] : [])));
  const twins = snap.strays.filter((s) => !heldAt.has(outpointOf(s)) && heldState.has(`${s.covenantId ?? ''}|${JSON.stringify(s.state)}`));
  const strayList = snap.strays.filter((s) => !heldAt.has(outpointOf(s)) && !twins.includes(s));
  if (twins.length) issues.push(issue('sweep.twin-stays', 'info', `${twins.length} stray token UTXO(s) identical to the order's custody stay with the order: a cancel takes them back`, { count: twins.length, amount: totalAmount(twins), ...tokenOfAll(twins) }));
  const toks = ownTokenFacts(st);
  const ownIds = toks.map((t) => t.covenantId);
  const picks = toks.map((t) => {
    const held = custodiesOfToken(snap, cs, t.covenantId);
    const ext = (held[0] ? extensionOfState(held[0].state) : null) ?? t.ext ?? (t.role === 'base' ? extensionOf(st) : null);
    return { t, pick: pickStrays(strayList.filter((s) => s.covenantId === t.covenantId), ext, tokenSlotsFor(env.kob, t.tplHash)?.inputs ?? 3) };
  });
  leaveLater(picks.flatMap((x) => x.pick.otherExt), 'extension');
  leaveLater(picks.flatMap((x) => x.pick.over), 'slots');
  let unproven = 0;
  const unprovenIssue = (u: { outpoint: string; amount: bigint; token?: Hex | null }) => {
    unproven++;
    issues.push(issue('sweep.stray-unproven', 'warning', 'a stray of another token has no proven state: nothing can move it, it stays with the order', { outpoint: u.outpoint, amount: u.amount, ...(u.token ? { token: u.token } : {}) }));
  };
  // A stray of another token passed among the order's own, from a caller's snapshot, is never built
  // as one and is reported.
  for (const s of strayList.filter((x) => !ownIds.includes(x.covenantId ?? ''))) unprovenIssue({ outpoint: outpointOf(s), amount: big(s.state.amount), token: s.covenantId ?? null });
  for (const u of snap.foreignUnproven ?? []) unprovenIssue(u);
  const foreign: ForeignStrays[] = [];
  for (const g of snap.foreign ?? []) {
    const room = programSlots(env.kob, g.token.program);
    if (room === null || ownIds.includes(g.token.covenantId)) {
      for (const u of g.utxos) unprovenIssue({ outpoint: outpointOf(u), amount: big(u.state.amount), token: u.covenantId ?? null });
      continue;
    }
    const p = pickStrays(g.utxos, null, room);
    leaveLater(p.otherExt, 'extension');
    leaveLater(p.over, 'slots');
    if (p.take.length) foreign.push({ token: g.token, utxos: p.take });
  }
  if (snap.straysUnknown) issues.push(issue('sweep.strays-unknown', 'warning', 'the stray tokens of this order could not be fully read: a later sweep may find more'));
  const strays = picks.flatMap((x) => x.pick.take);
  if (!strays.length && !foreign.length) return failed([...issues, issue('sweep.nothing', 'error', 'this order has no stray tokens this app can sweep')], [cov]);

  // A plain ask's carrier pays the fee. Every other kind needs a maker funding UTXO from the start,
  // the smallest of at least 1 KAS, else the largest.
  const carrierPays = baseKind(st.kind) === 'KobAsk';
  const pool = (env.funding ?? []).filter((f) => f.pubkey === env.maker).sort((x, y) => (big(x.amount) < big(y.amount) ? -1 : big(x.amount) > big(y.amount) ? 1 : 0));
  const seed = carrierPays ? null : (pool.find((f) => big(f.amount) >= ONE_KAS) ?? pool[pool.length - 1] ?? null);
  if (!carrierPays && !seed) {
    return failed([...issues, issue('sweep.needs-funding', 'error', 'sweeping the strays of this order needs a KAS UTXO of the wallet to pay the network fee (its own value is not a carrier)')], [cov]);
  }
  const initial = seed ? [seed] : [];
  const make = (funding: KeyUtxo[]): CancelRequest => ({
    action: 'sweepOrder', order: snap.order, strays, ...(foreign.length ? { foreign } : {}), funding, change: env.changeTo ?? null, tokenCarrier: null, lockTime: '0',
    records: [], fee: feeOpts(env),
  });
  const r = buildWithFunding(env, make, initial);
  if ('error' in r) return failed([...issues, r.error], [cov]);
  // The continuation is output 0 under the same script. With funding it keeps the order's whole
  // value, and without it the fee comes off the carrier.
  const cont = r.built.tx.outputs[0];
  const kept = cont ? big(cont.value) : -1n;
  const value = big(snap.order.amount);
  if (!cont || kept > value || (r.fundingUsed.length > 0 && kept !== value) || kept < value - big(r.built.fee.fee)) {
    return failed([...issues, issue('cancel.build-failed', 'error', `the built sweep leaves ${kept} sompi on the order, not about ${value}`)], [cov]);
  }
  const tokens = [
    ...picks.filter((x) => x.pick.take.length).map((x) => ({ covenantId: x.t.covenantId, amount: totalAmount(x.pick.take), utxos: x.pick.take.length, foreign: false })),
    ...foreign.map((g) => ({ covenantId: g.token.covenantId, amount: totalAmount(g.utxos), utxos: g.utxos.length, foreign: true })),
  ];
  const all = [...strays, ...foreign.flatMap((g) => g.utxos)];
  const kas = all.reduce((a, x) => a + big(x.amount), 0n);
  const foreignReturned = foreignReturnedOf(foreign);
  const base = totalAmount(picks.filter((x) => x.t.role === 'base').flatMap((x) => x.pick.take));
  const quote = totalAmount(picks.filter((x) => x.t.role === 'quote').flatMap((x) => x.pick.take));
  const untouched = custodyUtxos(snap).map(outpointOf);
  return {
    ok: true,
    issues: [issue('sweep.in-place', 'info', 'swept in place: the order keeps its id, terms and custody; only the strays move'), ...issues, ...r.issues],
    request: r.request, built: r.built, cancelIds: [cov],
    expected: withChange(env, r.built, { sweepIds: [cov], orders: [st], ...(untouched.length ? { untouched } : {}) }),
    tokensReturned: base, ...quoteField(snap, quote), kasReleased: kas, fundingUsed: r.fundingUsed,
    ...(foreignReturned ? { foreignReturned } : {}),
    sweep: { covenantId: cov, utxos: all.length, kas, tokens, later, unproven },
  };
}

// --------------------------------------------------------------------------------------- planClaim

/** What a claim does besides sending the bought tokens to the wallet. */
export interface ClaimSpec {
  /** Claim and merge (CL2), the wallet's plain UTXOs of the bought token that join the claim. */
  merge?: TokenUtxo[];
  /** Claim and place (CL3), an order that takes its custody from the claimed tokens and `merge`. */
  place?: ReplacementSpec;
  /** With `place`, the order ends and its KAS returns instead of continuing with nothing bought. */
  end?: boolean;
}

/** What a claim moves, for its confirmation. */
export interface ClaimSummary {
  token: Hex;
  /** Base units the bought-custody held. */
  claimed: bigint;
  merged: bigint;
  mergedUtxos: number;
  /** Base units the placed order takes into its custody. */
  placed: bigint;
  /** Base units in the one plain UTXO the wallet gets, 0 when the placed order takes everything. */
  toWallet: bigint;
  /** KAS the continuing order gains, the carrier of its next bought-custody (0 when it ends). */
  carrier: bigint;
  fee: bigint;
  ends: boolean;
}

/**
 * Returns the most wallet UTXOs a claim and merge can add, the token program's inputs less the
 * bought-custody.
 */
export function claimMergeRoom(kob: KobWasm, st: OrderState): number {
  const bf = boughtOf(st);
  const t = bf ? ownTokenFacts(st).find((x) => x.covenantId === bf.token) : undefined;
  const slots = t ? (tokenSlotsFor(kob, t.tplHash)?.inputs ?? 3) : 3;
  return Math.max(slots - 1, 0);
}

/**
 * Plans the maker's claim of a mode-1 order's bought-custody through its `cancel` (kob-protocol
 * `ClaimOrder`, bid-delivery-spec §7). The order continues with nothing bought, or ends with a
 * placement. In one approval the tokens reach the wallet as one plain UTXO, join `merge` (CL2) or
 * go into `place` (CL3). A wallet KAS UTXO pays the next custody's carrier and the fee.
 */
export function planClaim(env0: CancelEnv, snap: OrderSnapshot, spec: ClaimSpec = {}): CancelPlan {
  const env = withUrgency(env0, 'normal');
  const only = retiredOnly(snap);
  if (only) return only;
  const st = snap.order.state;
  const cov = snap.covenantId;
  if (st.state.maker !== env.maker) return failed([issue('cancel.not-maker', 'error', 'this order belongs to another key: only its maker can claim', { covenantId: cov })]);
  const bf = boughtOf(st);
  if (!bf) return failed([issue('claim.nothing', 'error', 'this order holds no bought tokens')], [cov]);
  const bc = snap.boughtCustody ?? null;
  if (!bc) return failed([issue('cancel.bought-missing', 'error', 'the token UTXO holding what this order bought is unknown: refresh the order from the indexer', { covenantId: cov })], [cov]);
  if (spec.end && !spec.place) return failed([issue('claim.end-without-place', 'error', 'a claim ends the order only with a placement: cancel it instead')], [cov]);
  const merge = spec.merge ?? [];
  if (merge.some((u) => (u.covenantId ?? bf.token) !== bf.token || u.state.owner !== env.maker || !isPlainState(u.state) || !extensionMatches(u.state, bf.ext))) {
    return failed([issue('claim.merge-not-plain', 'error', 'only plain wallet UTXOs of the bought token can join a claim')], [cov]);
  }
  const room = claimMergeRoom(env.kob, st);
  if (merge.length > room) return failed([issue('claim.merge-too-many', 'error', `this token takes ${room} wallet UTXOs with a claim`, { max: room })], [cov]);
  const pool = (env.funding ?? []).filter((f) => f.pubkey === env.maker).sort((x, y) => (big(x.amount) < big(y.amount) ? -1 : big(x.amount) > big(y.amount) ? 1 : 0));
  const seed = pool.find((f) => big(f.amount) >= ONE_KAS) ?? pool[pool.length - 1] ?? null;
  if (!seed) return failed([issue('claim.needs-funding', 'error', "a claim needs a KAS UTXO of the wallet: the next custody's carrier and the fee")], [cov]);
  const place = spec.place ?? null;
  const placed = place ? custodiesOf(place.order).reduce((a, c) => a + (c.token === bf.token ? c.amount : 0n), 0n) : 0n;
  const rp: Replacement | null = place
    ? { order: place.order, value: place.value.toString(), tokenCarrier: place.tokenCarrier != null ? place.tokenCarrier.toString() : null, deadline: place.deadline != null ? place.deadline.toString() : null }
    : null;
  const make = (funding: KeyUtxo[]): CancelRequest => ({
    action: 'claimOrder', order: snap.order, boughtCustody: { ...bc, covenantId: bf.token }, tokens: merge, place: rp, end: !!spec.end, funding, change: env.changeTo ?? null, lockTime: '0',
    records: [], fee: feeOpts(env),
  });
  const r = buildWithFunding(env, make, [seed]);
  if ('error' in r) return failed([r.error], [cov]);
  const merged = totalAmount(merge);
  const ends = !!spec.end;
  const cont = ends ? null : (r.built.tx.outputs.find((o) => o.covenant?.covenantId === cov) ?? null);
  const custodyCarrier = place ? (place.tokenCarrier ?? big(bc.amount)) * BigInt(custodiesOf(place.order).length) : 0n;
  const kasLocked = (cont ? big(cont.value) : 0n) + (place ? place.value + custodyCarrier : 0n);
  const toWallet = bf.amount + merged - placed;
  const quote = ownTokenFacts(st).find((x) => x.covenantId === bf.token)?.role === 'quote';
  const claim: ClaimSummary = { token: bf.token, claimed: bf.amount, merged, mergedUtxos: merge.length, placed, toWallet, carrier: ends ? 0n : bf.carrier, fee: big(r.built.fee.fee), ends };
  return {
    ok: true, issues: r.issues, request: r.request, built: r.built, cancelIds: [cov],
    // A continuing claim is no cancel. Its continuation counts in the KAS locked and is not one of
    // `orders`. The decoder checks that it is the order with `bought` 0.
    expected: withChange(env, r.built, {
      ...(ends ? { cancelIds: [cov] } : { cancelIds: [], claimIds: [cov] }), orders: place ? [place.order] : [], kasLocked, ...(place ? { tokensEscrowed: placed } : {}),
    }),
    tokensReturned: quote ? 0n : toWallet, ...(quote ? { quoteReturned: toWallet } : quoteField(snap, 0n)),
    kasReleased: big(bc.amount) + merge.reduce((a, u) => a + big(u.amount), 0n) + (ends ? big(snap.order.amount) : 0n), fundingUsed: r.fundingUsed,
    claim,
  };
}

// -------------------------------------------------------------------------------------- planRefund

/**
 * The maker refunds their own order once it is refundable, after expiry, 90 days idle or the IOC or
 * FOK kill. Refunds are permissionless and their fee is paid from the order's `refundTip`.
 *
 * - Default: no signature at all, because the contracts authorise it. The whole tip is spent as the
 *   network fee, since a change output of a few 0.01 KAS costs more storage mass than it returns.
 * - `reclaimTip`: one maker funding UTXO (at least 1 KAS, the smallest) is added, so the tip minus
 *   the minimum fee returns to the maker as change. This costs one wallet signature and saves about
 *   0.02 KAS.
 *
 * A refund never moves strays. They stay with the order id, so cancel instead if there are any. A
 * sell-first pair entry's refund returns both its custodies (A and the B prefund).
 *
 * Whether the order is due yet is decided by kob-wasm (`lockTime` is the current DAA). A refusal
 * comes back as `refund.not-yet`.
 */
export function planRefund(env0: CancelEnv, order: OrderSnapshot, opts: { reclaimTip?: boolean } = {}): CancelPlan {
  const env = withUrgency(env0, 'normal');
  const only = retiredOnly(order);
  if (only) return only;
  if (order.order.state.state.maker !== env.maker) {
    return failed([issue('cancel.not-maker', 'error', 'this order belongs to another key', { covenantId: order.covenantId })]);
  }
  if (!env.clock) return failed([issue('refund.no-clock', 'error', 'the current DAA score is needed to refund')], [order.covenantId]);
  const issues: PlanIssue[] = [];
  const strayCount = order.strays.length + (order.foreign ?? []).reduce((a, g) => a + g.utxos.length, 0) + (order.foreignUnproven?.length ?? 0);
  if (strayCount) {
    issues.push(issue('refund.strays-stay', 'warning', 'a refund does not move stray tokens sent to this order; cancel it instead to recover them', { count: strayCount }));
  }
  const cs = custodiesOf(order.order.state);
  if ((cs[0]?.amount ?? 0n) > 0n && !order.custody) return failed([issue('cancel.custody-missing', 'error', "the order's custody token UTXO is unknown")], [order.covenantId]);
  if ((cs[1]?.amount ?? 0n) > 0n && !order.prefund) return failed([issue('cancel.prefund-missing', 'error', "the order's prefund custody (its second token UTXO) is unknown")], [order.covenantId]);
  const holding = cs.length > 0;
  const bf = boughtOf(order.order.state);
  const bc = bf ? (order.boughtCustody ?? null) : null;
  if (bf && !bc) return failed([issue('cancel.bought-missing', 'error', 'the token UTXO holding what this order bought is unknown: refresh the order from the indexer', { covenantId: order.covenantId })], [order.covenantId]);
  const make = (funding: KeyUtxo[]): CancelRequest => ({
    action: 'refundOrder', order: order.order, custody: holding ? order.custody : null, ...(cs.length > 1 && order.prefund ? { prefund: order.prefund } : {}), ...(bc ? { boughtCustody: bc } : {}),
    lockTime: env.clock!.daa.toString(), funding, change: env.changeTo ?? env.maker, fee: feeOpts(env),
  });
  const seed = opts.reclaimTip
    ? [...(env.funding ?? [])].filter((f) => f.pubkey === env.maker && big(f.amount) >= ONE_KAS).sort((a, b) => (big(a.amount) < big(b.amount) ? -1 : 1)).slice(0, 1)
    : [];
  const r = buildWithFunding(env, make, seed);
  if ('error' in r) {
    const m = /not refundable before DAA (\d+)/.exec(r.error.message);
    const e = m ? issue('refund.not-yet', 'error', `not refundable before DAA ${m[1]} (now ${env.clock.daa})`, { dueDaa: BigInt(m[1]), nowDaa: env.clock.daa }) : r.error;
    return failed([...issues, e], [order.covenantId]);
  }
  const back = returnedOf({ order: order.order, custody: holding ? order.custody : null, prefund: order.prefund ?? null, strays: bc ? [{ ...bc, covenantId: bf!.token }] : [] }, order);
  return {
    ok: true, issues: [...issues, ...r.issues], request: r.request, built: r.built, cancelIds: [order.covenantId], expected: withChange(env, r.built, { cancelIds: [order.covenantId] }),
    tokensReturned: back.base, ...quoteField(order, back.quote),
    kasReleased: big(order.order.amount) + custodyUtxos({ custody: holding ? order.custody : null, prefund: order.prefund }).reduce((a, x) => a + big(x.amount), 0n) + (bc ? big(bc.amount) : 0n), fundingUsed: r.fundingUsed,
  };
}
