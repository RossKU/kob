// Pre-sign confirmation model. Safety-critical.
//
// Wallet popups are blind to token semantics (KasWare "Sign Transaction: Spend", Kaspire "covenant,
// cannot verify", Kastle misleading balance changes). This module is therefore the user's only real
// check of what a signature authorises.
//
// `decodeSigning` re-derives everything from the built transaction (`built.tx`, `built.plans` and
// `built.sign`) and kob-wasm (`recoverOrders`, `decodePayload`, `decodeState`, `scriptPublicKey`,
// `tokenScriptPublicKey`), never from planner or form state. Planner claims can be passed as
// `expected` and are only compared against the derived facts. Any disagreement is a blocking
// finding.
//
// The output is plain data with stable `code`s and English `message`s (and `params`), so the UI can
// translate. A blocking finding means the UI must refuse to sign. The checks are these.
//
// - Every input's script equals the script derived from its plan (order state, token state or P2PK
//   key). A tx cannot claim to spend one thing and carry another.
// - Every output is classified by re-deriving its script public key. The classes are new order
//   covenant, token custody, token change, KAS change, payment out and unknown. Anything leaving
//   the maker beyond planned orders and the fee is blocking, as a payment or token transfer to
//   another key, unless the planner listed it in `expected.transfers` or `expected.payments`.
// - Placement records are re-verified (`recoverOrders` and script re-derivation). Order makers must
//   be the wallet key, KAS and tokens must balance, and the fee is recomputed from inputs minus
//   outputs and bounded.
// - An in-place amend (AMEND record, `recoverAmends`) or a sweep (SWEEP record, re-checked by
//   sweep.ts `verify_sweep`, where the same script continues the order input's covenant id) is the
//   only way an order's covenant id may continue, besides a claim (bid-delivery-spec §7). A claim
//   is the maker's cancel of a mode-1 order that continues it with only `bought` set to 0. Its
//   tokens go to the maker or into the order placed with it. Any other continuation, or a record
//   that does not verify, is blocking. A sweep's token outputs are its strays returned to the
//   maker, and anything to another key is blocking, as everywhere.
// - A conditional order or stop entry that the tx arms or trails shows its trigger evidence
//   (touch). The tx arms it by a fill of its unarmed stop leg or stop entry, or by `update`. The
//   evidence is the input that its `ev` argument names and, for an ask, its custody `tk`. It is
//   re-derived from that input's plan and checked against the order's rule: a plain KobAsk or
//   KobBid of the same token and scale, filled here, with the right side, a quote against the stop,
//   base units filled against `minTouch` and exposure against `minRestDaa`. Evidence that is not a
//   plain order of the token, or that fails the rule, is blocking.
// - Pair orders (`KobPair`, `KobCondPair`, `KobIfdPair`) check both tokens against the registry, a
//   new order's terms against kob-wasm `checkNewOrder`, and its custodies against kob-wasm
//   `custodies`. There is one custody per token, and a sell-first entry has A and its B prefund. A
//   spend reports what returns of A and of B, custodies and strays of both tokens. A pair stop that
//   the tx arms or trails shows its evidence in either mode. One mode is two KAS-book fills of A
//   and B, which give the implied rate. The other is the fill of a resting `KobPair` of the same
//   pair. The checks use kob-wasm `pairArms` and `condPairTrailCheck`, and the exposure, size and
//   side rules of kob-wasm `pairTriggerRule`. Nothing of a pair order is a KAS price.
//
// The Schnorr digests in `built.sign` are produced by kob-wasm. TypeScript cannot recompute them,
// and `kob.finalize` verifies signatures against them.
import { curveProblems } from './curve';
import { isGenesisBinding } from './covenant-id';
import { DAA_PER_SECOND, PRESENT_MARGIN_DAA } from './chain-present';
import { AUTO_COIN, LOCK_COIN_MAX, creatorLock, type CreatorLockInfo } from './creator-lock';
import type { WalletId } from '../wallet/types';
import {
  baseKind, custodiesOf, describeOrder, extensionOf, familyOfKind, formatKas, formatUnits, isOrderKind, isPairKind, kindFor, big, pairFactsOf,
  type OrderDescription,
  type PairTokenFacts,
} from './order-facts';
import { declaredRateLimit, type FeePolicy } from './fee-policy';
import { displayName, longId, type TokenRegistry } from './registry';
import type {
  BuiltTx, FeeMode, Hex, OrderKind, OrderState, PairEvidence, PairTriggerRule, Payload, PayloadRecord, RecoveredAmend, RecoveredOrder, SigArg, SigPlan, TemplateName,
  TokenProgram, TokenState, TxInputJson, TxOutputJson, U64,
} from './types';
import type { NodeInputFacts } from './node-verify';
import { outpointKey, ownPlainInputs } from './node-verify';
import { CODEC_OF_PROGRAM, isTokenProgram } from './programs.generated';
import { ignoresGuard } from './retired';
import { KCC20_SCHEME_COVID, KCC20_SCHEME_P2SH, PLAIN_BORROW, acceptsAsSellCustody, borrowKeyOf, extensionOfState, isCovenantOwned, isKcc20State, isKeyOwned, ownerTypeOf, programOfHash } from './token-state';
import { recoverSweeps, type RecoveredSweep } from './sweep';
import type { KobWasm } from './wasm';

// --------------------------------------------------------------------------------------- constants

const ONE_KAS = 100_000_000n;
/**
 * Below this a fee is never "excessive" whatever the amounts. A tiny cancel legitimately costs
 * about 1% of a 1 KAS bid.
 */
export const FEE_FLOOR_OK = ONE_KAS / 10n;
/**
 * A fee above `FEE_FLOOR_OK` and above this percentage of the KAS the tx moves (locked, released,
 * paid out) is blocking. Huge trades may pay more than 1 KAS.
 */
export const FEE_MAX_PERCENT = 1n;
/**
 * Absolute fee ceiling, whatever the amounts. A builder, or a hostile input value, cannot skim more
 * than this as the fee. In `priority` (storage-inclusive) fee mode the ceiling is three times the
 * builder's own minimum when that is higher.
 */
export const FEE_ABSOLUTE_MAX = ONE_KAS / 2n;
/**
 * The fee draws a warning when it is more than this multiple of the builder's own minimum plus
 * `FEE_WARN_SLACK`.
 */
export const FEE_WARN_FACTOR = 2n;
/** Sompi added to the builder's minimum before the `FEE_WARN_FACTOR` comparison. */
export const FEE_WARN_SLACK = 100_000n;

// ------------------------------------------------------------------------------------- issue model

/** Every code a signing finding can carry, grouped by level. The UI has a message for each. */
export const SIGNING_ISSUE_CODES = [
  // blocking
  'malformed-built', 'recover-failed', 'chain-time', 'order-spk-mismatch', 'order-not-maker', 'order-unrecorded', 'order-token-mismatch', 'input-script-mismatch', 'output-script-mismatch',
  'token-output-count', 'token-unbalanced', 'kas-unbalanced', 'fee-mismatch', 'fee-excessive', 'fee-rate-excessive', 'payment-out', 'transfer-out', 'token-to-unknown-owner',
  'output-unknown', 'sign-foreign-key', 'sign-mismatch', 'sign-unexpected', 'sighash-type', 'expected-orders', 'expected-kas-locked',
  'expected-tokens-escrowed', 'expected-cancel-ids', 'expected-max-fee', 'input-unconfirmed', 'token-state-unplain', 'token-state-mixed', 'pair-token-mismatch', 'pair-family-mismatch',
  'pair-terms-invalid', 'order-terms-invalid', 'expected-quote-escrowed', 'trigger-evidence-invalid', 'trigger-rule-unmet', 'sweep-invalid', 'expected-sweep-ids', 'sweep-custody-spent',
  'retired-not-cancel', 'claim-invalid', 'bought-custody-lost', 'custody-unreleased', 'expected-claim-ids', 'expected-delivery', 'curve-terms-invalid',
  'take-amount', 'take-price', 'take-orders', 'take-token', 'unlock-invalid', 'lock-coin-stranded', 'release-invalid',
  // warnings
  'inputs-unverified', 'tx-version', 'fee-high', 'unsigned-maker-input', 'foreign-input', 'payload-unknown', 'payload-invalid', 'token-unlisted', 'no-order-records',
  // info
  'payment-expected', 'transfer-expected', 'strays-swept', 'other-strays-swept', 'kas-released', 'trigger-evidence', 'swept-in-place', 'swept-in-place-kas', 'bought-claimed', 'take-fills', 'unlock-tokens', 'lock-coin',
  'lock-coin-auto', 'release-kas',
] as const;
/** The code of a signing finding. */
export type SigningIssueCode = (typeof SIGNING_ISSUE_CODES)[number];
/** How a signing finding affects signing. A blocking one refuses it. */
export type IssueLevel = 'blocking' | 'warning' | 'info';

const LEVEL: Record<SigningIssueCode, IssueLevel> = Object.fromEntries(
  SIGNING_ISSUE_CODES.map((c) => [
    c,
    (['inputs-unverified', 'tx-version', 'fee-high', 'unsigned-maker-input', 'foreign-input', 'payload-unknown', 'payload-invalid', 'token-unlisted', 'no-order-records'] as string[]).includes(c)
      ? 'warning'
      : (['payment-expected', 'transfer-expected', 'strays-swept', 'other-strays-swept', 'kas-released', 'trigger-evidence', 'swept-in-place', 'swept-in-place-kas', 'bought-claimed', 'take-fills', 'unlock-tokens', 'lock-coin', 'lock-coin-auto', 'release-kas'] as string[]).includes(c)
        ? 'info'
        : 'blocking',
  ]),
) as Record<SigningIssueCode, IssueLevel>;

/** One finding of the pre-sign decoder, with a stable `code` and English `message`. */
export interface SigningIssue {
  code: SigningIssueCode;
  severity: IssueLevel;
  message: string;
  params?: Record<string, string | number | bigint>;
  input?: number;
  output?: number;
}

// ------------------------------------------------------------------------------------- model types

/** A token as the pre-sign model names it. */
export interface TokenRef {
  covenantId: Hex;
  ticker: string | null;
  decimals: number | null;
  /**
   * `TICKER (abcd...1234)` where a ticker is known, else its covenant id (8 + 8 hex). Never a bare
   * name.
   */
  display: string;
  inRegistry: boolean;
  tradable: boolean;
}

/** One input of the transaction, classified. */
export interface DecodedInput {
  index: number;
  role: string;
  outpoint: { txid: Hex; index: number };
  type: 'kas' | 'token' | 'order' | 'unknown';
  /** KAS on the input UTXO, sompi */
  amount: bigint;
  /** the wallet will be asked for a signature over this input (`built.sign`) */
  willSign: boolean;
  signer: Hex | null;
  /**
   * maker: the wallet's own funds; covenant: released from / spent by a covenant; other: another
   * key's
   */
  ownedBy: 'maker' | 'covenant' | 'other';
  /** P2SH redeem script hash of the input UTXO (null for P2PK) */
  redeemScriptHash: Hex | null;
  /**
   * The coin of an automatic creator lock this release spends (`creatorLockAuto`). It was locked
   * at the genesis, so its KAS come back to the wallet like a cancelled order's (`released`), not
   * out of the free balance.
   */
  autoLockCoin?: { until: bigint };
  token: null | { ref: TokenRef; amount: bigint; owner: Hex; ownerScheme: number; leader: boolean; escrowOf: Hex | null; program: TokenProgram; witness: 'covenantId' | 'p2pk' | 'p2sh';
    /**
     * a token input the wallet's creator lock holds (owner scheme 0x03, the lock's hash), which
     * this unlock frees
     */
    locked?: { until: bigint } };
  order: null | {
    kind: OrderKind; template: TemplateName; covenantId: Hex | null; entry: string;
    /**
     * cancel = maker cancel, refund = expiry / kill / close refund, fill = any matching entry,
     * update = arm / trail
     */
    action: 'cancel' | 'refund' | 'fill' | 'update' | 'other';
    description: OrderDescription | null; makerIsWallet: boolean;
    /**
     * The hash of the retired template of the cancel-only table the order is under. Only its
     * maker's cancel is signed.
     */
    retired?: Hex;
  };
}

/** The KAS an order UTXO holds, split by purpose. */
export interface LockedKas { total: bigint; carriers: bigint; escrow: bigint; refundTips: bigint; keeperTips: bigint; reserves: bigint }

/** One output of the transaction, classified by its re-derived script. */
export interface DecodedOutput {
  index: number;
  /** KAS on the output UTXO, sompi */
  value: bigint;
  /**
   * `fill-payout`: what a resting order this tx fills is due (an ask's maker paid, a bid's maker's
   * tokens delivered); `fill-continue`: the rest of such an order (its continuation, its custody)
   */
  kind: 'order' | 'custody' | 'token-change' | 'token-out' | 'kas-change' | 'payment-out' | 'fill-payout' | 'fill-continue' | 'unknown-covenant' | 'unknown' | 'lock-coin';
  flagged: boolean;
  order: null | { covenantId: Hex; description: OrderDescription; verified: boolean; locked: LockedKas; deadline: bigint | null };
  token: null | { ref: TokenRef; amount: bigint; owner: Hex; ownerScheme: number; escrowOf: Hex | null; ext?: Hex | null };
  /** recipient key of a payment / transfer to another key */
  recipient: Hex | null;
}

/** An order that exists after the tx (placement record re-derived and verified). */
export interface DecodedOrder {
  output: number;
  covenantId: Hex;
  description: OrderDescription;
  /** the decoded state itself (what a covenant helper such as `bidBuyingPower` reads) */
  state: OrderState;
  /** KAS on the order UTXO */
  value: bigint;
  locked: LockedKas;
  custody: null | { output: number; amount: bigint; carrier: bigint; ref: TokenRef };
  /**
   * every custody the placement record names (a sell-first `KobIfdPair`: its A and its B prefund),
   * in record order; `role` base = the order's token (A), quote = a pair order's B
   */
  custodies: { output: number; amount: bigint; carrier: bigint; ref: TokenRef; role: 'base' | 'quote' }[];
  deadline: bigint | null;
  /** the output script equals the P2SH of the recovered state */
  verified: boolean;
  /**
   * an in-place amend: the order input this output continues (the order keeps its covenant id and
   * its custody)
   */
  amendedFrom?: number;
  /**
   * a sweep in place (verified SWEEP record): the order input this output continues under the SAME
   * script (same state, custody untouched)
   */
  sweptFrom?: number;
  /**
   * a claim (bid-delivery-spec §7): the order input this output continues with only `bought` set
   * to 0
   */
  claimedFrom?: number;
  /**
   * the order's delivery block, or the one an if-done entry commits for its exits (null for a kind
   * without one)
   */
  delivery: DeliveryTerms | null;
}

/**
 * A delivery block (bid-delivery-spec §2). With `exit` set it holds an if-done entry's `exit*`
 * fields, and `bought` is 0.
 */
export interface DeliveryTerms { mode: bigint; recvThreshold: bigint; topupTip: bigint; bought: bigint; exit: boolean }

/**
 * A mode-1 order's bought-custody as its state pins it. That is the token, template, commitment and
 * amount, and the order's carrier.
 */
export interface BoughtFacts { token: Hex; tplHash: Hex; ext: Hex; amount: bigint; carrier: bigint }

/** An order UTXO spent by this tx. */
export interface DecodedSpend {
  input: number;
  covenantId: Hex | null;
  description: OrderDescription | null;
  /**
   * `sweep`: the maker's cancel continued the order in place under the same script (a verified
   * SWEEP record): only its strays move
   */
  action: NonNullable<DecodedInput['order']>['action'] | 'sweep' | 'claim';
  makerIsWallet: boolean;
  /** custody + stray tokens of the order's own token swept by the tx (base units) */
  tokensReleased: bigint;
  /** strays of the order's own token (base units) */
  strays: bigint;
  /**
   * strays of OTHER tokens owned by the order's covenant id and swept by this tx (a pair order's B;
   * foreign strays)
   */
  otherStrays: { ref: TokenRef; amount: bigint; utxos?: number; foreign?: boolean }[];
  /**
   * a pair order: per token (A then B) what this spend moves of the order's own tokens: `released`
   * (every input of that token owned by the order's id), `custody` (what its state holds of that
   * token) and `strays` (the excess, swept back); null for every other kind
   */
  pairTokens: { role: 'base' | 'quote'; ref: TokenRef; released: bigint; custody: bigint; strays: bigint }[] | null;
  /**
   * a sweep: the output the order continues at, the stray token UTXOs it returns and the KAS they
   * carry
   */
  sweptTo?: { output: number; utxos: number; kas: bigint; value: { was: bigint; now: bigint } };
  /** the order is armed / trailed by this tx: its trigger evidence (null for every other spend) */
  trigger: DecodedTrigger | null;
  /**
   * the order is under a RETIRED template of the cancel-only table: its hash (the only spend of it
   * this frame signs is its maker's cancel)
   */
  retired?: Hex;
  /**
   * a mode-1 order's bought-custody this spend moves: its amount, its input (null when the tx does
   * not spend it) and, for a claim, the output the order continues at
   */
  bought?: { amount: bigint; input: number | null; continuesAt: number | null; toYou?: bigint; toOrder?: bigint };
}

/**
 * A conditional order or stop entry armed or trailed by this tx, and its trigger evidence (touch).
 * The evidence is a plain resting KobAsk or KobBid of the same token that is filled in this
 * transaction.
 *
 * Everything is re-derived from `built.tx` and `built.plans`. The order's state and entry arguments
 * (`ev`, `tk`) come from its plan. The evidence's state and fill size come from the plan of input
 * `ev`. DAA scores come from the spent UTXOs. The time comes from the lock time, because the
 * covenant proves `tx.daa >= exposedSince + minRestDaa` by CLTV against it. Prices are state
 * prices, sompi per whole token of `scale` base units, as `stopPrice`.
 */
export interface DecodedTrigger {
  /** the order input armed / trailed */
  input: number;
  covenantId: Hex | null;
  kind: OrderKind;
  /**
   * `fill`: arms inside a fill of its own stop leg / stop entry; `update`: arms (or trails) without
   * a fill of the order
   */
  path: 'fill' | 'update';
  /** what the order needs (from its state) */
  rule: {
    /**
     * the evidence side(s) the order accepts on this path: `ask` = a resting ask filled, `bid` = a
     * resting bid filled
     */
    sides: ('ask' | 'bid')[];
    stop: bigint;
    /** the smallest evidence fill, base units of a plain order of the same scale */
    minTouch: bigint;
    minRestDaa: bigint;
  };
  /** what input `ev` is (null fields when it cannot be read) */
  evidence: {
    /** the `ev` argument (-1 when missing) */
    input: number;
    /** the ask's custody input (`tk`); null for bid evidence */
    custodyInput: number | null;
    kind: OrderKind | null;
    covenantId: Hex | null;
    side: 'ask' | 'bid' | null;
    /** its quote (state price) */
    price: bigint | null;
    /** base units filled (n) */
    amount: bigint | null;
    /** max(its UTXO DAA + interval, its custody's DAA (ask), its activeFrom) */
    exposedSince: bigint | null;
  };
  /** `arm`, or `trail` (an update on opposite-side evidence) with the steps and the new stop */
  effect: 'arm' | 'trail';
  trail: { steps: bigint; newStop: bigint } | null;
  /**
   * a pair stop (`KobCondPair`, a `KobIfdPair` stop entry): its evidence mode (`kasBooks`:
   * `evidence` is the KAS-book order of A, `evidenceB` the one of B, `price` their KAS quotes;
   * `pair`: `evidence` is a resting `KobPair` of the pair, its `price` B per whole A), the least B
   * evidence and the side of each leg the rule wants; null for the KAS kinds. Prices of the
   * evidence are never recorded as a pair price.
   */
  pair: null | {
    mode: 'kasBooks' | 'pair' | 'invalid';
    evidenceB: DecodedTrigger['evidence'] | null;
    minTouchB: bigint | null;
    /** the sides the rule wants: mode 0 of the A and B legs, mode 1 of the pair order */
    want: { a: 'ask' | 'bid'; b: 'ask' | 'bid' | null };
  };
  /** each condition, as the covenant checks it */
  checks: { plain: boolean; sameToken: boolean; filled: boolean; custody: boolean; notDecaying: boolean; side: boolean; price: boolean; amount: boolean; rest: boolean; active: boolean };
  /** every check holds */
  ok: boolean;
}

/** Token movement of one token in the transaction. */
export interface TokenNet {
  ref: TokenRef;
  /** the wallet's own token UTXOs spent */
  fromWallet: bigint;
  /** custody / stray tokens released from covenants */
  released: bigint;
  toMaker: bigint;
  escrowed: bigint;
  toOthers: bigint;
  /**
   * the wallet's tokens its creator lock held, freed by this unlock (not in `fromWallet`, because
   * they are not free)
   */
  unlocked: bigint;
  /** toMaker - fromWallet: negative = the wallet's free balance drops */
  walletDelta: bigint;
  /** human amounts (decimals applied when the token is registered) */
  human: { fromWallet: string; released: string; toMaker: string; escrowed: string; toOthers: string; walletDelta: string };
}

/** What the transaction does to the wallet's balances. */
export interface NetEffects {
  kas: {
    fromWallet: bigint;
    fromOthers: bigint;
    released: bigint;
    toWallet: bigint;
    locked: LockedKas;
    toOthers: bigint;
    fee: bigint;
    /** toWallet - fromWallet: negative = the wallet pays (locks + fee) */
    walletDelta: bigint;
  };
  tokens: TokenNet[];
}

/**
 * `sweep` is the maker's sweep of an order's strays in place. The order continues unchanged and
 * only strays move. `unlock` spends the wallet's creator lock, meaning its coin and the tokens it
 * holds (kob/creator-lock.ts). `lock-coin` sends the wallet's KAS to the address of its own open
 * creator lock, which makes the coin the unlock spends.
 */
export type SigningKind = 'create' | 'cancel' | 'cancel-replace' | 'cancel-position' | 'refund' | 'send' | 'sweep' | 'claim' | 'claim-merge' | 'claim-place' | 'take' | 'unlock' | 'lock-coin' | 'other';

/** A resting order of another key that this transaction fills, the wallet being the taker. */
export interface DecodedTakeFill {
  input: number;
  covenantId: Hex | null;
  /** the resting order's side */
  side: 'ask' | 'bid';
  maker: Hex;
  /** base units filled (its entry's `n`) */
  amount: bigint;
  price: bigint;
  tip: bigint;
}

/** What a take does, with the resting orders it fills and the wallet's trade. */
export interface DecodedTake {
  /** the wallet's side: buy takes asks, sell takes bids */
  side: 'buy' | 'sell';
  ref: TokenRef;
  fills: DecodedTakeFill[];
  /** base units filled in all */
  amount: bigint;
  /** KAS the wallet pays (buy) or gets (sell) for them, the network fee left out (its net KAS) */
  kas: bigint;
  /** sompi per whole token on average (kas x scale / amount), null for nothing filled */
  avgPrice: bigint | null;
  scale: bigint;
}

/** The decoded transaction: what it spends, what it creates and every finding. */
export interface SigningSummary {
  txid: Hex;
  kind: SigningKind;
  maker: Hex;
  inputs: DecodedInput[];
  outputs: DecodedOutput[];
  /** orders that will exist */
  orders: DecodedOrder[];
  /** order UTXOs this tx spends (cancel / refund / fill ...) */
  spends: DecodedSpend[];
  /** orders this tx arms or trails, with their trigger evidence (also on their `spends` entry) */
  triggers: DecodedTrigger[];
  /**
   * the wallet takes resting orders of other keys (a crossing order filled from the wallet), else
   * null
   */
  take: DecodedTake | null;
  payload: { records: PayloadRecord[]; legacy: boolean; note: string | null } | null;
  net: NetEffects;
  /**
   * `minimum` = the fee the builder targeted in `mode` (the node's relay floor in `relay`); `mass`
   * as the builder measured it (display only)
   */
  fee: { sompi: bigint; declared: bigint; minimum: bigint; formatted: string; mode: FeeMode; mass: { fee: number; priority: number; storage: number } };
  blocking: SigningIssue[];
  warnings: SigningIssue[];
  info: SigningIssue[];
  /** no blocking finding: the UI may offer to sign (it must still show everything above) */
  ok: boolean;
  /** number of wallet signatures requested */
  signatures: number;
}

/** What the planner claims; compared against the derived facts, any disagreement is blocking. */
export interface ExpectedSigning {
  orders?: OrderState[];
  /**
   * The present the planner signed times from, judged against a second witness (kob/chain-present.ts,
   * finding R9FB3-1). The decoder checks the built orders' times against it, projected to now by the browser
   * clock: an expiry already past, or an auction's start further than the margin from now, blocks.
   */
  present?: { daa: bigint; unixSeconds: bigint; witness?: 'agreed' | 'anchored' | 'own-node' | 'unverified' | 'disagree' };
  /**
   * KAS moved into covenants (order outputs + custody token outputs), see `decodeSigning` for the
   * accepted definitions
   */
  kasLocked?: bigint;
  /**
   * base units of the orders' token moved into custodies (a pair order: of its base token A; B is
   * `quoteEscrowed`)
   */
  tokensEscrowed?: bigint;
  /** covenant ids of orders spent by maker cancels / refunds */
  cancelIds?: Hex[];
  /**
   * an unbound curve amended in place: the token of its custody (order covenant id -> token), which
   * the amend must name
   */
  binds?: Record<Hex, Hex>;
  /** covenant ids of orders swept in place (verified SWEEP records): they are not cancelled */
  sweepIds?: Hex[];
  /** covenant ids of orders claimed (bid-delivery-spec §7): they continue with `bought` 0 */
  claimIds?: Hex[];
  /**
   * outpoints (`txid:index`) the tx must NOT spend: the custody of a swept order (a sweep moves
   * strays only)
   */
  untouched?: string[];
  maxFee?: bigint;
  /**
   * pair orders: B (quote token) base units moved into the new orders' custodies (a bid's escrow, a
   * sell-first entry's prefund)
   */
  quoteEscrowed?: bigint;
  /**
   * token transfers to other keys the user asked for (send): anything else leaving to another key
   * is blocking
   */
  transfers?: { pubkey: Hex; amount: bigint; covenantId?: Hex }[];
  /** plain KAS payments to other keys the user asked for (sompi) */
  payments?: { pubkey: Hex; amount: bigint }[];
  /**
   * a take (kob/take.ts), in which the wallet
   * - receives (buy) or delivers (sell) exactly `amount` base units of `token`,
   * - pays at most (buy) or gets at least (sell) `bound` KAS for them, the fee left out,
   * - fills exactly the resting orders `orders` (covenant ids)
   */
  take?: { side: 'buy' | 'sell'; token: Hex; amount: bigint; bound: bigint; orders: Hex[] };
}

/** The inputs of `decodeSigning`: the built tx, what the wallet knows and the planner's claims. */
export interface DecodeInput {
  kob: KobWasm;
  built: BuiltTx;
  /** the wallet's x-only public key */
  maker: Hex;
  registry?: TokenRegistry | null;
  expected?: ExpectedSigning;
  /**
   * What the NODE says about the outpoints this tx spends (`confirmInputsOnNode`, keyed
   * `txid:index`). Every input's amount, script and covenant id must equal it: the wallet's
   * signature commits only to the inputs it signs, so an indexer-fed amount on a covenant / token
   * input would otherwise make the fee shown here fiction. The wallet's own plain KAS coins
   * (`ownPlainInputs`) are not compared: their signature commits their values. Without it
   * (`undefined`) the tx is decoded but flagged `inputs-unverified` when it has another input.
   */
  nodeInputs?: NodeInputFacts | null;
  /**
   * The wallet's fee policy. A dynamic fee at a busy moment is several times the relay floor. With
   * a dynamic policy these hold.
   *
   * - The builder's declared `fee.feeRate` must be at most max(maxRate, floor), where the floor
   *   applies when the policy is off. A higher one is blocking (`fee-rate-excessive`).
   * - The absolute ceiling is raised to max(FEE_ABSOLUTE_MAX, maxFeeSompi), because a big batch at
   *   a high rate legitimately costs that.
   * - The bound that a small fee is never excessive (1% of the KAS moved) is raised only to what
   *   this transaction should cost at its own declared rate (minFee x FEE_WARN_FACTOR +
   *   FEE_WARN_SLACK), never to the whole cap. A fee far above that on a tiny move still blocks.
   *
   * Absent means the fixed bounds and no rate check.
   */
  feePolicy?: Pick<FeePolicy, 'dynamic' | 'floor' | 'maxRate' | 'maxFeeSompi'>;
  /**
   * The wallet's creator locks the caller knows of, from a verified declaration or the private-key
   * signer's hint. A plain KAS output to the address of one of them is the wallet's own lock coin,
   * spent by its unlock, when the lock is the wallet key's and already open by `now`. Any other
   * output to a script stays unknown, which blocks. The unlock itself needs none of this, because
   * its plans name the lock.
   */
  locks?: readonly { until: U64; key: Hex }[];
  /** the wall clock (ms) the open locks are judged by (default Date.now()) */
  now?: number;
  /**
   * The automatic creator locks a creation's genesis declares, derived by the caller from the
   * declaration and the program its token outputs are checked under (signer/summary.ts
   * `creationSummary`, ui/confirm/issuance-model.ts). A plain output of exactly AUTO_COIN to the
   * address of one of the wallet key is its lock coin: KAS locked until the release returns them
   * (`lock-coin`, counted as locked). Any other output there stays unknown, which blocks.
   */
  autoLocks?: readonly { until: U64; key: Hex; program: TokenProgram }[];
}

// ---------------------------------------------------------------------------------- script helpers

const P2PK_RE = /^0000 ?20([0-9a-f]{64})ac$/;
const P2SH_RE = /^0000aa20([0-9a-f]{64})87$/;
const p2pkSpk = (pk: Hex): string => `000020${pk}ac`;
// a key or transaction id in a finding: its start, then an ellipsis (never cut in the middle)
const shortId = (h: string): string => (h.length > 9 ? `${h.slice(0, 8)}…` : h);

/** Payment key of a plain P2PK script public key (kaspa string form), null for anything else. */
export const p2pkOwner = (spk: string): Hex | null => P2PK_RE.exec(spk)?.[1] ?? null;

function tokenRef(reg: TokenRegistry | null | undefined, covenantId: Hex): TokenRef {
  const t = reg?.byCovenantId.get(covenantId);
  if (!t) return { covenantId, ticker: null, decimals: null, display: longId(covenantId), inRegistry: false, tradable: false };
  return { covenantId, ticker: t.ticker, decimals: t.decimals, display: displayName(t), inRegistry: true, tradable: t.tradable };
}

/** A unix-ms time as its UTC day, `2026-12-31` (a lock's time in a finding). */
const isoDate = (ms: bigint): string => {
  const d = new Date(Number(ms));
  return Number.isFinite(d.getTime()) ? d.toISOString().slice(0, 10) : String(ms);
};

const human = (ref: TokenRef, amount: bigint): string => (ref.decimals === null ? `on-chain amount ${amount}` : `${formatUnits(amount, ref.decimals)} ${ref.ticker}`);

const zeroLocked = (): LockedKas => ({ total: 0n, carriers: 0n, escrow: 0n, refundTips: 0n, keeperTips: 0n, reserves: 0n });
const addLocked = (a: LockedKas, b: LockedKas): LockedKas => ({
  total: a.total + b.total, carriers: a.carriers + b.carriers, escrow: a.escrow + b.escrow, refundTips: a.refundTips + b.refundTips,
  keeperTips: a.keeperTips + b.keeperTips, reserves: a.reserves + b.reserves,
});
const min = (a: bigint, b: bigint): bigint => (a < b ? a : b);
const max0 = (a: bigint): bigint => (a < 0n ? 0n : a);

/**
 * Splits the KAS of an order UTXO: refund tip and keeper tip (always inside the order), reserves,
 * and carrier (asks) or trading escrow (bids).
 */
export function splitOrderValue(d: OrderDescription, value: bigint): LockedKas {
  const refundTips = min(d.refundTip, value);
  // A buy order's refund tip is paid only at a refund, out of what is left then: its fills may spend
  // that KAS, and the builders size the escrow without it (kob-protocol BidState / CondBidState /
  // IfdBidState::escrow). So it is not taken out of the budget. Read in the contracts:
  // - KobBid.sil fill: `left = inValue - used`, `left >= reserve`;
  // - KobCondBid.sil fill: `left = value - spend`; its keeper takes up to keeperTip only from what
  //   the escrow holds beyond the buy of amountLeft (`floorOut >= spend(amountLeft, worst) +
  //   deliveryCarrier`), so the keeper tip is no part of the budget either;
  // - KobIfdBid.sil fill: `left = value - spend - deliveryCarrier`; an arming keeper of a stop
  //   entry may take keeperTip from the escrow itself (`output >= input - keeperTip`), so there the
  //   keeper tip is taken out of the budget.
  // A sell's refund tip is part of the order's KAS outside any budget.
  const plainBid = /^KobBid(Kron)?$/.test(d.kind);
  const condBid = /^KobCondBid(Kron)?$/.test(d.kind);
  const ifdBid = /^KobIfdBid(Kron)?$/.test(d.kind);
  const buyBudget = d.side !== 'sell' && !d.pair && (plainBid || condBid || ifdBid);
  let rest = buyBudget ? value : value - refundTips;
  const keeperTips = min(d.trigger?.keeperTip ?? d.entry?.keeperTip ?? 0n, rest);
  const keeperFromBudget = !buyBudget || (ifdBid && (d.entry?.entryStop ?? 0n) > 0n);
  if (keeperFromBudget) rest -= keeperTips;
  const reserves = min(d.reservedKas, rest);
  rest -= reserves;
  // a pair order trades tokens only: its KAS is carriers (deliveries, exits) and its prefunded tip
  // (the reserves), never a trading escrow
  return d.side === 'sell' || d.pair
    ? { total: value, carriers: rest, escrow: 0n, refundTips, keeperTips, reserves }
    : { total: value, carriers: 0n, escrow: rest, refundTips, keeperTips, reserves };
}

const DELIVERY_KEYS = ['mode', 'recvThreshold', 'topupTip', 'bought', 'exitMode', 'exitRecvThreshold', 'exitTopupTip'] as const;

/**
 * The delivery block of an order state. `KobIfdAsk` and `KobIfdPair` give their exit's block
 * (`exit: true`). Other asks, `KobIfdBid` and every KRON twin give null.
 */
export function deliveryOf(os: OrderState): DeliveryTerms | null {
  if (familyOfKind(os.kind) === 'kron') return null;
  const s = os.state as unknown as Record<string, string | undefined>;
  const v = (k: string) => big(s[k] ?? '0');
  if (os.kind === 'KobBid' || os.kind === 'KobCondBid' || os.kind === 'KobPair' || os.kind === 'KobCondPair') {
    return { mode: v('mode'), recvThreshold: v('recvThreshold'), topupTip: v('topupTip'), bought: v('bought'), exit: false };
  }
  if (os.kind === 'KobIfdAsk' || os.kind === 'KobIfdPair') return { mode: v('exitMode'), recvThreshold: v('exitRecvThreshold'), topupTip: v('exitTopupTip'), bought: 0n, exit: true };
  return null;
}

/** The bought-custody a mode-1 order holds (`bought > 0`), or null. A pair order buys its T token. */
export function boughtOf(os: OrderState): BoughtFacts | null {
  const d = deliveryOf(os);
  if (!d || d.exit || d.mode !== 1n || d.bought <= 0n) return null;
  const s = os.state as unknown as Record<string, string>;
  const pair = os.kind === 'KobPair' || os.kind === 'KobCondPair';
  return { token: pair ? s.tCovId : s.tokenCovId, tplHash: pair ? s.tTplHash : s.tokenTplHash, ext: pair ? s.tExt : s.extensionCommitment, amount: d.bought, carrier: big(s.deliveryCarrier) };
}

/**
 * A claim or an ending cancel of a mode-1 order (bid-delivery-spec §7). `output` is the verified
 * continuation, and `why` lists its faults.
 */
interface Claim { input: number; cov: Hex; b: BoughtFacts; output: number | null; custodyInput: number | null; wallet: number[]; why: string[] }

function planSigner(p: SigPlan): Hex | null {
  switch (p.kind) {
    case 'p2pk': return p.pubkey;
    case 'entry': return p.args.find((a) => a.kind === 'sig')?.value ?? null;
    case 'tokenLeader':
    case 'tokenDelegator': return p.witness.kind === 'p2pk' ? p.witness.value : null;
    // a KRON token input carries no signature (address presence is a P2PK input of the owner
    // elsewhere)
    case 'kronToken': return null;
    // the maker's cancel of an order under a retired template: the maker's SIGHASH_ALL signature
    case 'retiredCancel': return p.maker;
    // the coin of a creator lock: a signature of its key
    case 'creatorLock': return p.key;
    // the coin of an automatic creator lock: nobody signs it
    case 'creatorLockAuto': return null;
  }
}

/**
 * The action of an order entry. The entry is what the signature script the plan describes runs; the
 * app's role label is never the source (finding R9FB-1).
 */
function actionOfEntry(entry: string): NonNullable<DecodedInput['order']>['action'] {
  const what = entry.toLowerCase();
  if (what === 'cancel') return 'cancel';
  if (what === 'refund' || what === 'close') return 'refund';
  if (what === 'update') return 'update';
  if (what === 'fill' || what === 'settle') return 'fill';
  return 'other';
}

// ----------------------------------------------------------------------------------- decodeSigning

/**
 * Decodes a built transaction into what a signature authorises, with every finding. Pure, no I/O.
 */
export function decodeSigning(input: DecodeInput): SigningSummary {
  const { kob, built, registry = null, expected } = input;
  const maker = input.maker.toLowerCase();
  const tx = built.tx;
  const issues: SigningIssue[] = [];
  const add = (code: SigningIssueCode, message: string, extra: Partial<SigningIssue> = {}) => issues.push({ code, severity: LEVEL[code], message, ...extra });

  const empty = (): SigningSummary => ({
    txid: tx.id, kind: 'other', maker, inputs: [], outputs: [], orders: [], spends: [], triggers: [], take: null, payload: null,
    net: { kas: { fromWallet: 0n, fromOthers: 0n, released: 0n, toWallet: 0n, locked: zeroLocked(), toOthers: 0n, fee: 0n, walletDelta: 0n }, tokens: [] },
    fee: { sompi: 0n, declared: 0n, minimum: 0n, formatted: '0', mode: 'relay', mass: { fee: 0, priority: 0, storage: 0 } }, blocking: issues.filter((i) => i.severity === 'blocking'), warnings: [], info: [], ok: false, signatures: 0,
  });
  if (tx.inputs.length !== built.plans.length || tx.inputs.length !== built.roles.length || !tx.inputs.length) {
    add('malformed-built', `the transaction has ${tx.inputs.length} inputs but ${built.plans.length} signing plans and ${built.roles.length} roles`);
    return empty();
  }
  if (tx.version !== 1) add('tx-version', `transaction version ${tx.version}: KOB transactions are version 1`);

  const signBy = new Map(built.sign.map((s) => [s.inputIndex, s]));
  /**
   * order states of the order inputs, decoded from their plans (their scripts are checked against
   * the spent UTXOs)
   */
  const orderStates = new Map<number, OrderState>();
  /**
   * Per token covenant id, the borrow setting (`borrowKeyOf`) of every token input, and of the
   * wallet's own ones.
   */
  const inputBorrow = new Map<Hex, { all: Set<string>; maker: Set<string> }>();
  /**
   * The creator locks whose coin an input spends (`creatorLock` plans), by input. kob-wasm derives
   * each from the plan's terms, and its script is checked against the spent UTXO below. A token
   * input owned by one of them (owner scheme 0x03, its hash) is the wallet's when its key is.
   */
  const lockOf = new Map<number, CreatorLockInfo>();
  built.plans.forEach((p, i) => {
    if (p.kind !== 'creatorLock' && p.kind !== 'creatorLockAuto') return;
    try {
      lockOf.set(i, p.kind === 'creatorLock' ? creatorLock(kob, { until: p.until, key: p.key }) : creatorLock(kob, { until: p.until, key: p.key, kind: 'auto', program: p.program }));
    } catch {
      /* no lock of those terms: the input's script matches nothing (blocking below) */
    }
  });
  /** the lock input whose authority owns a p2sh/v1 state, if any */
  const lockOwning = (owner: Hex): [number, CreatorLockInfo] | null => [...lockOf].find(([, l]) => l.authority === owner) ?? null;

  // ---------------------------------------------------------------- inputs
  const inputs: DecodedInput[] = tx.inputs.map((inp, i) => decodeInput(i, inp, built.plans[i], built.roles[i]));
  function decodeInput(i: number, inp: TxInputJson, plan: SigPlan, role: string): DecodedInput {
    const spk = inp.utxo.scriptPublicKey;
    const hash = P2SH_RE.exec(spk)?.[1] ?? null;
    const req = signBy.get(i);
    const base = {
      index: i, role, outpoint: { txid: inp.transactionId, index: inp.index }, amount: big(inp.utxo.amount), willSign: !!req, signer: planSigner(plan),
      redeemScriptHash: hash, token: null as DecodedInput['token'], order: null as DecodedInput['order'],
    };
    const mismatch = (what: string) => add('input-script-mismatch', `input ${i}: the script of the spent UTXO is not the ${what} the plan describes`, { input: i });
    const mustMatch = (expectedSpk: string | null, what: string) => {
      if (expectedSpk === null || expectedSpk !== spk) mismatch(what);
    };
    if (plan.kind === 'p2pk') {
      mustMatch(p2pkSpk(plan.pubkey), 'P2PK script of that key');
      return { ...base, type: 'kas', ownedBy: plan.pubkey === maker ? 'maker' : 'other' };
    }
    if (plan.kind === 'creatorLock') {
      // the KAS coin of a creator lock: the P2SH of the lock script of exactly the plan's terms,
      // and the wallet's when the lock's key is
      const lock = lockOf.get(i) ?? null;
      mustMatch(lock?.scriptPublicKey ?? null, 'creator lock script of that key and time');
      const mine = plan.key.toLowerCase() === maker;
      if (!mine) add('unlock-invalid', `input ${i}: the creator lock is of another key (${shortId(plan.key)}), not the connected wallet`, { input: i, params: { reason: 'key' } });
      if (inp.utxo.covenantId) add('unlock-invalid', `input ${i}: a creator lock's coin is plain KAS, this one is bound to a covenant`, { input: i, params: { reason: 'coin' } });
      // the node takes the spend only once its past median time passes the lock time, which must be
      // at least the lock's
      if (big(tx.lockTime) < big(plan.until)) add('unlock-invalid', `input ${i}: the transaction's lock time is before the lock's time: the node would never accept it`, { input: i, params: { reason: 'time' } });
      return { ...base, type: 'kas', ownedBy: mine ? 'maker' : 'other' };
    }
    if (plan.kind === 'creatorLockAuto') {
      // the coin of an automatic creator lock: the P2SH of the KobLockAuto script of exactly the
      // plan's terms and program. Nobody signs it, and the release pays only the lock's key
      // (checked once the outputs are read)
      const lock = lockOf.get(i) ?? null;
      mustMatch(lock?.scriptPublicKey ?? null, 'automatic creator lock script of that key, time and program');
      const mine = plan.key.toLowerCase() === maker;
      if (inp.utxo.covenantId) add('release-invalid', `input ${i}: a creator lock's coin is plain KAS, this one is bound to a covenant`, { input: i, params: { reason: 'coin' } });
      if (big(tx.lockTime) < big(plan.until)) add('release-invalid', `input ${i}: the transaction's lock time is before the lock's time: the node would never accept it`, { input: i, params: { reason: 'time' } });
      return { ...base, type: 'kas', ownedBy: mine ? 'maker' : 'other', autoLockCoin: { until: big(plan.until) } };
    }
    if (plan.kind === 'entry') {
      let state: ReturnType<KobWasm['decodeState']> | null = null;
      let derivedSpk: string | null = null;
      try {
        state = kob.decodeState(plan.template, plan.state);
        derivedSpk = kob.scriptPublicKey(state);
      } catch {
        state = null;
      }
      mustMatch(derivedSpk, `${plan.template} contract of the given state`);
      // The action is what the entry the plan signs does. A role label only tells a refund from a fill
      // of the same settle entry, which the covenant itself holds to its rules; a label that names
      // another action than the entry is refused (finding R9FB-1). No funds check rests on it: they follow
      // which order inputs the wallet signs and whether their covenant id continues.
      const byEntry = actionOfEntry(plan.entry);
      const named = role.split('@')[0]!.split('.')[1];
      const byRole = named !== undefined ? actionOfEntry(named) : byEntry;
      const consistent = byRole === byEntry || (byEntry === 'fill' && (byRole === 'refund' || byRole === 'update'));
      if (!consistent) add('malformed-built', `input ${i}: the role "${role}" names another action than the entry "${plan.entry}" the plan signs`, { input: i });
      const action = consistent ? byRole : byEntry;
      if (state && isOrderKind(state.kind)) {
        const os = state as OrderState;
        orderStates.set(i, os);
        const description = describeOrder(os, kob);
        const makerIsWallet = os.state.maker === maker;
        if (action === 'cancel' && !makerIsWallet) {
          add('order-not-maker', `input ${i}: a cancel of an order that belongs to another key (${shortId(os.state.maker)}) cannot be signed by this wallet`, { input: i, params: { maker: os.state.maker } });
        }
        return {
          ...base, type: 'order', ownedBy: 'covenant',
          order: { kind: os.kind, template: plan.template, covenantId: inp.utxo.covenantId, entry: plan.entry, action, description, makerIsWallet },
        };
      }
      return { ...base, type: 'unknown', ownedBy: 'covenant', order: null };
    }
    if (plan.kind === 'retiredCancel') {
      // an order under a RETIRED template (cancel-only table): its state decodes as today's kind of
      // the same name, its script is the retired template's (kob-wasm derives it from the
      // cancel-only table: an unknown hash derives nothing and the input does not match)
      let state: ReturnType<KobWasm['decodeState']> | null = null;
      let derivedSpk: string | null = null;
      try {
        state = kob.decodeState(plan.template, plan.state);
        derivedSpk = kob.retiredScriptPublicKey(plan.retired, state);
      } catch {
        state = null;
      }
      mustMatch(derivedSpk, `${plan.template} contract of an older version (cancel only)`);
      const named = role.split('@')[0]!.split('.')[1];
      if (named !== undefined && actionOfEntry(named) !== 'cancel') add('retired-not-cancel', `input ${i}: an order under an older contract version is only cancelled by its maker, not spent by "${role}"`, { input: i });
      if (state && isOrderKind(state.kind)) {
        const os = state as OrderState;
        orderStates.set(i, os);
        const makerIsWallet = os.state.maker === maker;
        if (plan.maker !== os.state.maker) add('sign-mismatch', `input ${i}: the plan wants a signature by ${shortId(plan.maker)}, but the order's maker is ${shortId(os.state.maker)}`, { input: i });
        if (!makerIsWallet) {
          add('order-not-maker', `input ${i}: a cancel of an order that belongs to another key (${shortId(os.state.maker)}) cannot be signed by this wallet`, { input: i, params: { maker: os.state.maker } });
        }
        return {
          ...base, type: 'order', ownedBy: 'covenant',
          order: { kind: os.kind, template: plan.template, covenantId: inp.utxo.covenantId, entry: 'cancel', action: 'cancel', description: describeOrder(os, kob), makerIsWallet, retired: plan.retired },
        };
      }
      return { ...base, type: 'unknown', ownedBy: 'covenant', order: null };
    }
    // token leader / delegator (KCC-20) or KRON token input
    const st: TokenState = plan.state;
    let derivedSpk: string | null = null;
    try {
      derivedSpk = kob.tokenScriptPublicKey(plan.template, st);
    } catch {
      derivedSpk = null;
    }
    mustMatch(derivedSpk, `${plan.template} token script of the given state`);
    const covId = inp.utxo.covenantId ?? '';
    // a p2sh/v1 owner (0x03) is the wallet's only as its own creator lock spent here, in an unlock.
    // Its coin is an input of this transaction, its key is the wallet's, and it has no borrow
    // setting. Every other p2sh owner is another's.
    const p2sh = isKcc20State(st) && st.owner_scheme === KCC20_SCHEME_P2SH;
    const holder = p2sh ? lockOwning(st.owner) : null;
    const lockedMine = !!holder && holder[1].key === maker && borrowKeyOf(st) === PLAIN_BORROW;
    const ownedBy: DecodedInput['ownedBy'] = isCovenantOwned(st) ? 'covenant' : p2sh ? (lockedMine ? 'maker' : 'other') : st.owner === maker ? 'maker' : 'other';
    if (plan.kind !== 'kronToken' && plan.witness.kind === 'p2sh') {
      // the owner witness names the coin of the lock that owns the state. Anything else never
      // authorises, and it is refused here, before the node does.
      if (!p2sh || !holder || holder[0] !== plan.witness.value) add('unlock-invalid', `input ${i}: the token input's owner witness does not name the coin of the creator lock that holds it`, { input: i, params: { reason: 'witness' } });
    } else if (p2sh) {
      add('unlock-invalid', `input ${i}: a token UTXO held by a script (owner scheme 3) is spent without naming its coin`, { input: i, params: { reason: 'witness' } });
    }
    const seen = inputBorrow.get(covId) ?? { all: new Set<string>(), maker: new Set<string>() };
    seen.all.add(borrowKeyOf(st));
    if (ownedBy === 'maker' && isKeyOwned(st, (plan as { template?: TokenProgram }).template ?? null)) seen.maker.add(borrowKeyOf(st));
    inputBorrow.set(covId, seen);
    const witness: 'covenantId' | 'p2pk' | 'p2sh' = plan.kind === 'kronToken' ? (isCovenantOwned(st) ? 'covenantId' : 'p2pk') : plan.witness.kind;
    return {
      ...base, type: 'token', ownedBy,
      token: {
        ref: tokenRef(registry, covId), amount: big(st.amount), owner: st.owner, ownerScheme: ownerTypeOf(st), leader: plan.kind === 'tokenLeader',
        escrowOf: isCovenantOwned(st) ? st.owner : null, program: plan.template, witness, ...(lockedMine ? { locked: { until: big(holder![1].until) } } : {}),
      },
    };
  }

  // inputs of one token with different borrow settings never share a transaction, because the
  // change could not keep the setting of every input
  for (const [covId, seen] of inputBorrow) {
    if (seen.all.size > 1) add('token-state-mixed', `the token inputs of token ${shortId(covId)} carry different borrow settings: one transaction spends one setting only`, { params: { token: covId } });
  }

  // signature requests must be for the wallet key, SIGHASH_ALL, on inputs whose plan wants exactly
  // that signature
  for (const s of built.sign) {
    if (s.inputIndex < 0 || s.inputIndex >= tx.inputs.length) {
      add('sign-unexpected', `a signature is requested for input ${s.inputIndex}, which does not exist`, { input: s.inputIndex });
      continue;
    }
    if (s.pubkey !== maker) add('sign-foreign-key', `input ${s.inputIndex}: the signature request is for key ${shortId(s.pubkey)}, not the connected wallet key`, { input: s.inputIndex });
    if (s.sighashType !== 1) add('sighash-type', `input ${s.inputIndex}: sighash type ${s.sighashType} instead of SIGHASH_ALL`, { input: s.inputIndex });
    const want = planSigner(built.plans[s.inputIndex]);
    if (want === null) add('sign-unexpected', `input ${s.inputIndex}: the plan needs no signature there`, { input: s.inputIndex });
    else if (want !== s.pubkey) add('sign-mismatch', `input ${s.inputIndex}: the plan wants a signature by ${shortId(want)}, the request names ${shortId(s.pubkey)}`, { input: s.inputIndex });
  }
  for (const d of inputs) {
    if (d.signer === maker && !d.willSign) add('unsigned-maker-input', `input ${d.index} needs the wallet's signature but no signature is requested`, { input: d.index });
    if (d.type === 'kas' && d.ownedBy === 'other') add('foreign-input', `input ${d.index} spends KAS of another key (${shortId(d.signer ?? '')}) that this wallet cannot sign`, { input: d.index });
  }

  // ------------------------------------------- takes: resting orders of other keys this tx fills
  // When a plain KobAsk or KobBid of another key is spent by its own fill entry (KobAsk.settle or
  // KobBid.fill, n > 0), the wallet is the taker. The order's covenant enforces the fill, which is
  // what its maker is due, its continuation and its custody's. Those outputs are the order's, not
  // a payment of the wallet. What the wallet pays or gets for them is its net effect, checked
  // against `expected.take`.
  const takeFills: DecodedTakeFill[] = [];
  for (const d of inputs) {
    const plan = built.plans[d.index]!;
    const os = orderStates.get(d.index);
    if (!os || !d.order || d.order.makerIsWallet || d.order.action !== 'fill' || plan.kind !== 'entry') continue;
    const k = baseKind(os.kind);
    if ((k !== 'KobAsk' || plan.entry !== 'settle') && (k !== 'KobBid' || plan.entry !== 'fill')) continue;
    const n = fillArg(plan.args[0]);
    if (n === null || n <= 0n) continue;
    const st = os.state as unknown as Record<string, string>;
    takeFills.push({ input: d.index, covenantId: d.order.covenantId, side: k === 'KobAsk' ? 'ask' : 'bid', maker: st.maker!.toLowerCase(), amount: n, price: big(st.price), tip: big(st.tip) });
  }
  /** covenant ids of the orders taken: their continuations and custodies are theirs */
  const takenCovs = new Set(takeFills.map((f) => f.covenantId).filter((c): c is Hex => !!c));
  /**
   * the token the orders taken trade, and the only token a take moves (a take of mixed tokens is
   * refused below)
   */
  const takeToken: Hex | null = takeFills.length ? ((orderStates.get(takeFills[0]!.input)!.state as unknown as Record<string, string>).tokenCovId ?? null) : null;
  const askMakers = new Set(takeFills.filter((f) => f.side === 'ask').map((f) => f.maker));
  const bidMakers = new Set(takeFills.filter((f) => f.side === 'bid').map((f) => f.maker));
  /**
   * The refund of a bid this tx ends, by output: KobBid.fill (and its KRON twin) sends the KAS the
   * bid no longer spends, rem = its value - allIn - released, to its maker at output refundOut (the
   * fill's last argument) once rem is REFUND_MIN (1 KAS) or more. released is the carrier, a top-up's
   * tip, or nothing once the bought-custody exists. The output's value is rem rounded up to the next
   * value that is the bid's input index modulo 256 (REFUND_TAG), so that no two bids share one output.
   * Only exactly that payment is the bid's.
   */
  const bidRefunds = new Map<number, { maker: Hex; value: bigint }>();
  /** What the wallet pays for that rounding, at most 255 sompi a bid: a cost of the transaction, like the fee. */
  let refundRounding = 0n;
  for (const f of takeFills) {
    if (f.side !== 'bid' || tx.outputs.some((o) => o.covenant?.covenantId === f.covenantId)) continue;
    const os = orderStates.get(f.input)!;
    const st = os.state as unknown as Record<string, string | undefined>;
    const plan = built.plans[f.input] as Extract<SigPlan, { kind: 'entry' }>;
    const intAt = (k: number): bigint | null => {
      const a = plan.args[k];
      return a && a.kind === 'int' && /^-?\d+$/.test(a.value) ? BigInt(a.value) : null;
    };
    const t = intAt(2);
    let spend: bigint | null = null;
    try {
      spend = t === null ? null : kob.bidSpend(os, f.amount, t, big(tx.inputs[f.input]!.utxo.blockDaaScore));
    } catch {
      spend = null;
    }
    if (spend === null) continue;
    const mode = big(st.mode ?? '0');
    const released = mode === 1n && big(st.bought ?? '0') > 0n ? 0n : mode === 2n && intAt(3) === 2n ? big(st.topupTip ?? '0') : big(st.deliveryCarrier ?? '0');
    const rem = big(tx.inputs[f.input]!.utxo.amount) - spend - released;
    const at = intAt(plan.args.length - 1);
    if (rem < ONE_KAS || at === null || at < 0n || at >= BigInt(tx.outputs.length)) continue;
    const tag = (((BigInt(f.input) - rem) % 256n) + 256n) % 256n;
    bidRefunds.set(Number(at), { maker: f.maker, value: rem + tag });
    refundRounding += tag;
  }
  /**
   * inputs that belong to the orders taken (each order and its custody), which are not the wallet's
   * and not released to it
   */
  const takenInputs = new Set<number>([
    ...takeFills.map((f) => f.input),
    ...inputs.filter((d) => d.token?.escrowOf && takenCovs.has(d.token.escrowOf)).map((d) => d.index),
  ]);

  // every input's KAS value, script and covenant id must be what the node holds for that outpoint,
  // except the wallet's own plain KAS coins, whose signature commits their values
  const ownPlain = ownPlainInputs(built);
  if (input.nodeInputs) {
    tx.inputs.forEach((inp, i) => {
      if (ownPlain.has(i)) return;
      const f = input.nodeInputs!.get(outpointKey(inp.transactionId, inp.index));
      if (!f) return add('input-unconfirmed', `input ${i}: the node does not confirm this UTXO (${shortId(inp.transactionId)}:${inp.index}); its amount cannot be trusted`, { input: i });
      if (f.amount !== big(inp.utxo.amount)) add('input-unconfirmed', `input ${i}: the transaction claims ${formatKas(big(inp.utxo.amount))} KAS but the node holds ${formatKas(f.amount)} KAS on that UTXO`, { input: i, params: { claimed: big(inp.utxo.amount), node: f.amount } });
      else if (f.scriptPublicKey !== inp.utxo.scriptPublicKey || (f.covenantId ?? null) !== (inp.utxo.covenantId ?? null)) add('input-unconfirmed', `input ${i}: the script or covenant id of the spent UTXO differs from what the node holds`, { input: i });
    });
  } else if (ownPlain.size < tx.inputs.length) {
    add('inputs-unverified', 'the KAS values of the inputs were not checked against the node: the fee shown may be wrong');
  }

  // ---------------------------------------------------------------- payload and placement records
  let recovered: RecoveredOrder[] = [];
  try {
    recovered = kob.recoverOrders(tx);
  } catch (e) {
    const reason = e instanceof Error ? e.message : String(e);
    add('recover-failed', `a placement record in the payload does not verify: ${reason}`, { params: { record: 'placement', reason } });
  }
  let payload: SigningSummary['payload'] = null;
  if (tx.payload) {
    try {
      const p: Payload | null = kob.decodePayload(tx.payload);
      if (!p) add('payload-unknown', 'the transaction carries a payload that is not KOB1');
      else payload = { records: p.records, legacy: !!p.legacy, note: (p.records.find((r) => r.type === 'note') as { text: string } | undefined)?.text ?? null };
    } catch (e) {
      add('payload-invalid', `the payload does not decode: ${e instanceof Error ? e.message : String(e)}`);
    }
  }
  // in-place amends (AMEND records): the order's covenant id continues with a new state, proven
  // against the state the order input spends (its plan, whose script is checked against the spent
  // UTXO above). A continuation without a verified record is an unknown covenant output (blocking).
  let amends: RecoveredAmend[] = [];
  if (payload?.records.some((r) => r.type === 'amend')) {
    try {
      amends = kob.recoverAmends(tx, built.plans);
    } catch (e) {
      // the verifier's own reason is carried to the user: a continuation that would start a new
      // covenant, an amended price that keeps its old schedule (kob-protocol verify_amend)
      const reason = e instanceof Error ? e.message : String(e);
      add('recover-failed', `an in-place amend record in the payload does not verify: ${reason}`, { params: { record: 'amend', reason } });
    }
  }
  const amendByOutput = new Map(amends.map((a) => [a.output, a]));
  // sweeps in place (SWEEP records): the maker's cancel continues the order under the SAME script,
  // re-checked against the order input's plan (`verify_sweep`). A continuation without a verified
  // record stays an unknown covenant output (blocking); a record that does not verify blocks.
  let sweeps: RecoveredSweep[] = [];
  if (payload?.records.some((r) => r.type === 'sweep')) {
    const r = recoverSweeps(kob, tx, built.plans);
    sweeps = r.sweeps.filter((s) => !amendByOutput.has(s.output));
    for (const f of r.failed) add('sweep-invalid', `a sweep record does not verify: ${f.reason}`, { output: f.output, input: f.input });
    if (sweeps.length < r.sweeps.length) add('sweep-invalid', 'an output is named by both an amend and a sweep record');
  }
  // an unbound curve (a sell curve placed at its token's creation) is never swept: its custody must
  // stay with its order UTXO, or it can never fill again (the builder's rule, finding R9FB-2)
  for (const sw of sweeps) {
    const was = orderStates.get(sw.input);
    if (was?.kind === 'KobCurveAsk' && /^0{64}$/.test((was.state as { tokenCovId: string }).tokenCovId)) {
      add('sweep-invalid', `input ${sw.input}: an unbound curve is not swept: its custody must stay with its order UTXO, or it can never fill again`, { input: sw.input, output: sw.output });
    }
  }
  const sweepByOutput = new Map(sweeps.map((s) => [s.output, s]));
  const sweepByInput = new Map(sweeps.map((s) => [s.input, s]));
  // claims (bid-delivery-spec §7): the maker's cancel of a mode-1 order holding a bought-custody.
  // A claim continues the order's covenant id with only `bought` set to 0. An ending cancel must
  // spend the custody, which nothing else ever can.
  const claims = new Map<number, Claim>();
  const claimByOutput = new Map<number, Claim>();
  /** input `k` is exactly the bought-custody `b` of the order `cov` */
  const isBoughtCustody = (k: number, b: BoughtFacts, cov: Hex): boolean => {
    const p = built.plans[k]!;
    if ((p.kind !== 'tokenLeader' && p.kind !== 'tokenDelegator') || tx.inputs[k]!.utxo.covenantId !== b.token || p.template !== programOfHash(b.tplHash)) return false;
    const st = p.state;
    return isKcc20State(st) && st.owner === cov && st.owner_scheme === KCC20_SCHEME_COVID && borrowKeyOf(st) === PLAIN_BORROW && st.extension_commitment === b.ext && big(st.amount) === b.amount;
  };
  inputs.forEach((d, i) => {
    const os = orderStates.get(i);
    const cov = tx.inputs[i]!.utxo.covenantId ?? null;
    const b = os ? boughtOf(os) : null;
    if (!os || !b || !cov || d.order?.action !== 'cancel') return;
    const owned = inputs.filter((x) => x.token?.escrowOf === cov).map((x) => x.index);
    const custody = owned.find((k) => isBoughtCustody(k, b, cov)) ?? null;
    if (sweepByInput.has(i) || amends.some((a) => a.input === i)) {
      // a sweep or an amend keeps `bought`: its custody stays
      if (custody !== null) add('sweep-custody-spent', `input ${custody}: the transaction moves the order's bought-custody, which a sweep or an amend keeps in place`, { input: custody });
      return;
    }
    const bound = tx.outputs.map((o, j) => [o, j] as const).filter(([o]) => o.covenant?.covenantId === cov).map(([, j]) => j);
    if (!bound.length) {
      if (custody === null) add('bought-custody-lost', `input ${i}: the cancel ends an order whose bought-custody (on-chain amount ${b.amount}) it does not spend: those tokens could never be moved again`, { input: i, params: { amount: b.amount } });
      claims.set(i, { input: i, cov, b, output: null, custodyInput: custody, wallet: [], why: [] });
      return;
    }
    const why: string[] = [];
    const j = bound[0]!;
    const out = tx.outputs[j]!;
    const next = { ...os, state: { ...os.state, bought: '0' } } as OrderState;
    let same = false;
    try {
      same = kob.scriptPublicKey(next) === out.scriptPublicKey;
    } catch {
      same = false;
    }
    if (bound.length > 1) why.push(`${bound.length} outputs are bound to the order's covenant id, a claim continues it at one`);
    if (out.covenant!.authorizingInput !== i) why.push(`output ${j} is not authorised by the order's input ${i}`);
    if (!same) why.push(`output ${j} is not the same order with only bought set to 0`);
    const least = d.amount + b.carrier;
    if (big(out.value) < least) why.push(`output ${j} holds ${formatKas(big(out.value))} KAS, less than the order's ${formatKas(d.amount)} KAS plus one delivery carrier`);
    if (custody === null) why.push(`its bought-custody (exactly ${b.amount} of the order's token, its commitment, no borrowing) is not an input`);
    for (const k of owned) if (k !== custody) why.push(`input ${k} is another UTXO owned by the order (a sell custody or a stray): a claim moves only the bought-custody`);
    const wallet: number[] = [];
    for (const x of inputs) {
      if (!x.token || x.token.ref.covenantId !== b.token || x.token.escrowOf !== null) continue;
      const p = built.plans[x.index]!;
      const plain = (p.kind === 'tokenLeader' || p.kind === 'tokenDelegator') && borrowKeyOf(p.state) === PLAIN_BORROW && p.state.extension_commitment === b.ext;
      if (x.ownedBy !== 'maker' || x.token.ownerScheme !== 0 || !plain) why.push(`input ${x.index} is not your plain UTXO of the claimed token and its commitment`);
      else wallet.push(x.index);
    }
    const c: Claim = { input: i, cov, b, output: same && out.covenant!.authorizingInput === i && bound.length === 1 ? j : null, custodyInput: custody, wallet, why };
    claims.set(i, c);
    if (c.output !== null) claimByOutput.set(j, c);
  });
  // only covenants proven by a verified placement record can be custody owners: `built.covenants`
  // is builder-declared and never trusted here
  const newCovenantIds = new Set<Hex>(recovered.map((r) => r.covenantId));
  const recoveredByOutput = new Map(recovered.map((r) => [r.output, r]));
  for (const c of built.covenants) {
    if (c.template && isOrderKind(c.template) && !c.outputs.some((o) => recoveredByOutput.has(o))) {
      add('order-unrecorded', `output ${c.outputs[0]} creates a ${c.template} covenant without a valid placement record: it would be invisible to matchers and to you`, { output: c.outputs[0] });
    }
  }

  // ---------------------------------------------------------------- outputs
  // token outputs: the leader plan of each token lists the next states in output order; outputs
  // bound to the token's covenant id map onto them (KRON has no leader: every token input carries
  // the same next states, so the first one of each covenant id stands for the group)
  const tokenOutputs = new Map<number, { state: TokenState; program: TokenProgram; covenantId: Hex }>();
  const kronSeen = new Set<Hex>();
  built.plans.forEach((p, i) => {
    if (p.kind !== 'tokenLeader' && p.kind !== 'kronToken') return;
    const covId = tx.inputs[i].utxo.covenantId;
    if (!covId) return;
    if (p.kind === 'kronToken') {
      if (kronSeen.has(covId)) return;
      kronSeen.add(covId);
    }
    const outs = tx.outputs.map((o, j) => [o, j] as const).filter(([o]) => o.covenant?.covenantId === covId);
    if (outs.length !== p.nextStates.length) {
      add('token-output-count', `token ${longId(covId)}: ${outs.length} outputs are bound to the token but the plan lists ${p.nextStates.length}`);
    }
    outs.forEach(([, j], k) => {
      if (p.nextStates[k]) tokenOutputs.set(j, { state: p.nextStates[k], program: p.template, covenantId: covId });
    });
  });

  const expectedTransfers = [...(expected?.transfers ?? [])];
  const expectedPayments = [...(expected?.payments ?? [])];
  // the token an order pins (covenant id, template hash, prefix / suffix, extension commitment)
  // must be exactly the registered token
  const warnedTokens = new Set<Hex>();
  function warnToken(covenantId: Hex, output?: number) {
    if (warnedTokens.has(covenantId)) return;
    warnedTokens.add(covenantId);
    const ref = tokenRef(registry, covenantId);
    add('token-unlisted', `${ref.display} is not a tradable token in this app's registry: check its covenant id yourself`, { params: { covenantId }, ...(output !== undefined ? { output } : {}) });
  }
  function checkOrderToken(j: number, os: OrderState, rec: Pick<RecoveredOrder, 'custody' | 'prefund'>) {
    if (isPairKind(os.kind)) return checkPairTokens(j, os, rec);
    const st = os.state as unknown as Record<string, string>;
    const tk = registry?.byCovenantId.get(st.tokenCovId);
    if (!tk) return warnToken(st.tokenCovId, j);
    const bad: string[] = [];
    if (st.tokenTplHash !== tk.templateHash) bad.push('template hash');
    if (BigInt(st.tplPrefixLen) !== BigInt(tk.prefixLen) || BigInt(st.tplSuffixLen) !== BigInt(tk.suffixLen)) bad.push('template prefix / suffix length');
    if (tk.extensionCommitment !== null) {
      if (st.extensionCommitment !== undefined && st.extensionCommitment !== tk.extensionCommitment) bad.push('extension commitment');
      if (rec.custody && extensionOfState(rec.custody.state) !== tk.extensionCommitment) bad.push('custody extension commitment');
    }
    if (!tk.tradable) warnToken(tk.covenantId, j);
    if (bad.length) add('order-token-mismatch', `output ${j}: the order's token pin (${bad.join(', ')}) differs from the registered ${displayName(tk)}: it would not trade that token`, { output: j, params: { covenantId: tk.covenantId } });
  }
  /**
   * A pair order pins both its tokens (covenant id, program template, prefix and suffix, family
   * code, and the extension commitment of the new outputs it names) and holds custodies of one or
   * both. Each pin decides what the maker sells or receives. Per token, these are blocking.
   *
   * - A family code that its program contradicts, or a KRON token with an extension commitment
   *   (`pair-family-mismatch`: the order could never settle).
   * - A pin, or a custody's extension commitment, that differs from the token's registry entry
   *   (`pair-token-mismatch`).
   * - The same token as A and B (`pair-terms-invalid`).
   *
   * A token outside the registry is a warning.
   */
  function checkPairTokens(j: number, os: OrderState, rec: Pick<RecoveredOrder, 'custody' | 'prefund'>) {
    const pf = pairFactsOf(os)!;
    if (pf.a.covId === pf.b.covId) add('pair-terms-invalid', `output ${j}: the pair order trades a token for itself`, { output: j });
    const custodyExt = new Map<Hex, Hex | null>();
    const cs = custodiesOf(os, kob);
    [rec.custody, rec.prefund].forEach((c, k) => {
      const tok = cs[k]?.token;
      if (c && tok) custodyExt.set(tok, extensionOfState(c.state));
    });
    for (const [role, t] of [['A', pf.a], ['B', pf.b]] as const) {
      const program = kob.templates().find((tp) => tp.hash === t.tplHash && tp.tokenSlots);
      const programFam = program ? ((isTokenProgram(program.name) ? CODEC_OF_PROGRAM[program.name] === 'kron' : program.name.startsWith('Kron')) ? 2n : 1n) : null;
      if (t.family === null || (programFam !== null && programFam !== t.familyCode) || (t.family === 'kron' && t.ext !== null && /[1-9a-f]/.test(t.ext))) {
        add('pair-family-mismatch', `output ${j}: token ${role} family ${t.familyCode} does not match its program${program ? ` ${program.name}` : ''} (or a KRON token carries an extension commitment)`, { output: j, params: { token: role } });
      }
      const tk = registry?.byCovenantId.get(t.covId);
      if (!tk) {
        warnToken(t.covId, j);
        continue;
      }
      const bad: string[] = [];
      if (t.tplHash !== tk.templateHash) bad.push('template hash');
      if (t.prefixLen !== BigInt(tk.prefixLen) || t.suffixLen !== BigInt(tk.suffixLen)) bad.push('template prefix / suffix length');
      if (t.family !== tk.family) bad.push('family');
      if (tk.family !== 'kron' && tk.extensionCommitment !== null) {
        if (t.ext !== null && t.ext !== tk.extensionCommitment) bad.push('extension commitment');
        const ce = custodyExt.get(t.covId);
        if (ce !== undefined && ce !== tk.extensionCommitment) bad.push('custody extension commitment');
      }
      if (!tk.tradable) warnToken(tk.covenantId, j);
      if (bad.length) {
        add('pair-token-mismatch', `output ${j}: the pair order's token ${role} pin (${bad.join(', ')}) differs from the registered ${displayName(tk)}: it would not trade that token`, {
          output: j, params: { covenantId: tk.covenantId, token: role },
        });
      }
    }
  }
  /**
   * A NEW pair order (a placement): kob-wasm's builder rules for a new order (prices, scales,
   * numeric gate, minimum fill) and its least KAS.
   */
  function checkNewPairOrder(j: number, os: OrderState, value: bigint) {
    if (!isPairKind(os.kind)) return;
    try {
      kob.checkNewOrder(os);
      const least = kob.minOrderValue(os);
      if (value < least) throw new Error(`it holds ${formatKas(value)} KAS, less than the ${formatKas(least)} KAS its carriers and tip need`);
    } catch (e) {
      add('pair-terms-invalid', `output ${j}: the pair order's terms are invalid: ${e instanceof Error ? e.message : String(e)}`, { output: j });
    }
  }

  /**
   * A new, or amended in place, KAS-quoted order is checked against kob-wasm's rules for a new
   * order (`check_new_order`). They cover tips, the slippage band, trailing terms, the trigger
   * threshold and exposure, carriers, and an if-done exit that is the maker's order of the same
   * token at the entry's scale. The builders run the same rules. The decoder re-checks them so that
   * what is shown never rests on the transaction having come from those builders. An exit that pays
   * another key, for one, is never signed.
   */
  function checkNewKasOrder(j: number, os: OrderState) {
    if (isPairKind(os.kind)) return;
    // a curve is held stricter than the protocol. It refuses a falling table, a tip at or above a
    // level's price, and levels that do not hold its amount.
    if (os.kind === 'KobCurveAsk') {
      const bad = curveProblems(os.state);
      if (bad.length) add('curve-terms-invalid', `output ${j}: the curve order's terms are refused: ${bad.join(', ')}`, { output: j });
    }
    try {
      kob.checkNewOrder(os);
    } catch (e) {
      add('order-terms-invalid', `output ${j}: the order's terms are invalid: ${e instanceof Error ? e.message : String(e)}`, { output: j });
    }
  }

  // the addresses of the wallet's open creator locks the caller knows of. A plain output there is
  // the wallet's lock coin.
  const now = BigInt(Math.floor(input.now ?? Date.now()));
  const lockCoinSpks = new Map<string, { until: bigint }>();
  for (const l of input.locks ?? []) {
    if (l.key.toLowerCase() !== maker || big(l.until) > now) continue;
    try {
      lockCoinSpks.set(creatorLock(kob, l).scriptPublicKey, { until: big(l.until) });
    } catch {
      /* not a lock: its address is not recognised */
    }
  }

  // the addresses of the wallet's own automatic locks a genesis declares (`autoLocks`): a plain
  // output there is the lock coin the release later spends
  const autoCoinSpks = new Map<string, { until: bigint }>();
  for (const l of input.autoLocks ?? []) {
    if (l.key.toLowerCase() !== maker) continue;
    try {
      autoCoinSpks.set(creatorLock(kob, { until: l.until, key: l.key, kind: 'auto', program: l.program }).scriptPublicKey, { until: big(l.until) });
    } catch {
      /* not a lock: its address is not recognised */
    }
  }

  // plain outputs to one of those addresses, judged once every output is read (below)
  const lockCoinOuts: { output: number; until: bigint }[] = [];
  const autoCoinOuts: { output: number; until: bigint }[] = [];
  const orders: DecodedOrder[] = [];
  const outputs: DecodedOutput[] = tx.outputs.map((out, j) => decodeOutput(j, out));
  // A coin at a lock's address is the wallet's own only in a lock-coin transaction: the wallet's
  // plain KAS in, one coin of at most LOCK_COIN_MAX out, and the rest its change. The unlock spends
  // one coin, so any other coin there would be stranded. It counts as KAS going out, and blocks.
  if (lockCoinOuts.length) {
    const only = lockCoinOuts.length === 1 && inputs.every((d) => d.type === 'kas' && d.ownedBy === 'maker') && outputs.every((o, j) => j === lockCoinOuts[0]!.output || (o.kind === 'kas-change' && o.token === null));
    for (const { output: j, until } of lockCoinOuts) {
      const value = outputs[j]!.value;
      if (only && value <= LOCK_COIN_MAX) {
        add('lock-coin', `output ${j}: ${formatKas(value)} KAS go to the address of your creator lock (open since ${isoDate(until)}): the unlock spends them and returns the rest`, { output: j, params: { amount: value, date: isoDate(until) } });
      } else {
        outputs[j] = { ...outputs[j]!, kind: 'unknown', flagged: true };
        add('lock-coin-stranded', `output ${j}: ${formatKas(value)} KAS would go to the address of your creator lock outside a lock coin of at most ${formatKas(LOCK_COIN_MAX)} KAS: the unlock spends only one coin there, so these KAS could be stuck`, { output: j, params: { amount: value } });
      }
    }
  }
  // An automatic lock's coin is one output of exactly AUTO_COIN: its release spends exactly one,
  // and a second there would be stuck.
  if (autoCoinOuts.length) {
    for (const { output: j, until } of autoCoinOuts) {
      const value = outputs[j]!.value;
      if (autoCoinOuts.length === 1 && value === AUTO_COIN) {
        add('lock-coin-auto', `output ${j}: ${formatKas(value)} KAS go to your automatic creator lock: they come back with the tokens after ${isoDate(until)}, less the release fee`, { output: j, params: { amount: value, date: isoDate(until) } });
      } else {
        outputs[j] = { ...outputs[j]!, kind: 'unknown', flagged: true };
        add('lock-coin-stranded', `output ${j}: ${formatKas(value)} KAS would go to the address of your creator lock outside its one coin of ${formatKas(AUTO_COIN)} KAS: the release spends only that coin, so these KAS could be stuck`, { output: j, params: { amount: value } });
      }
    }
  }

  function decodeOutput(j: number, out: TxOutputJson): DecodedOutput {
    const value = big(out.value);
    const blank = { index: j, value, flagged: false, order: null as DecodedOutput['order'], token: null as DecodedOutput['token'], recipient: null as Hex | null };
    const rec = recoveredByOutput.get(j);
    if (rec) {
      const os = rec.order as OrderState;
      let verified = false;
      try {
        verified = kob.scriptPublicKey(os) === out.scriptPublicKey && big(rec.value) === value;
      } catch {
        verified = false;
      }
      if (!verified) add('order-spk-mismatch', `output ${j}: the script is not the P2SH of the order state in the placement record`, { output: j });
      if (os.state.maker !== maker) add('order-not-maker', `output ${j}: the new order names ${shortId(os.state.maker)} as maker, not the connected wallet key: you could not cancel it`, { output: j, params: { maker: os.state.maker } });
      checkOrderToken(j, os, rec);
      checkNewPairOrder(j, os, value);
      checkNewKasOrder(j, os);
      const description = describeOrder(os, kob);
      const locked = splitOrderValue(description, value);
      // the custody parts of the record follow the state's custodies (a sell-first pair entry: A,
      // then its B prefund), each of its own token
      const parts = custodiesOf(os, kob);
      const custodies: DecodedOrder['custodies'] = [];
      [rec.custody, rec.prefund ?? null].forEach((c, k) => {
        const out = c ? tx.outputs[c.output] : null;
        if (!c || !out) return;
        const token = parts[k]?.token ?? description.tokenCovId;
        custodies.push({ output: c.output, amount: big(c.state.amount), carrier: big(out.value), ref: tokenRef(registry, token), role: parts[k]?.role ?? 'base' });
      });
      const first = custodies[0];
      orders.push({
        output: j, covenantId: rec.covenantId, description, state: os, value, locked, deadline: rec.deadline != null ? big(rec.deadline) : null, verified,
        custody: first ? { output: first.output, amount: first.amount, carrier: first.carrier, ref: first.ref } : null, custodies, delivery: deliveryOf(os),
      });
      return { ...blank, kind: 'order', flagged: !verified, order: { covenantId: rec.covenantId, description, verified, locked, deadline: rec.deadline != null ? big(rec.deadline) : null } };
    }
    const am = amendByOutput.get(j);
    if (am) {
      const os = am.order as OrderState;
      let verified = false;
      try {
        verified = kob.scriptPublicKey(os) === out.scriptPublicKey && big(am.value) === value && out.covenant?.covenantId === am.covenantId;
      } catch {
        verified = false;
      }
      if (!verified) add('order-spk-mismatch', `output ${j}: the script is not the P2SH of the amended order's state`, { output: j });
      if (os.state.maker !== maker) add('order-not-maker', `output ${j}: the amended order names ${shortId(os.state.maker)} as maker, not the connected wallet key: you could not cancel it`, { output: j, params: { maker: os.state.maker } });
      checkOrderToken(j, os, { custody: null, prefund: null });
      checkNewKasOrder(j, os);
      const description = describeOrder(os, kob);
      const locked = splitOrderValue(description, value);
      const deadline = am.deadline != null ? big(am.deadline) : null;
      // an amend keeps the delivery block (bid-delivery-spec §2)
      const was = orderStates.get(am.input);
      // an unbound curve is bound by its amend: to the token of its custody, which the plan names
      if (was?.kind === 'KobCurveAsk' && /^0{64}$/.test((was.state as { tokenCovId: string }).tokenCovId) && !expected) {
        // without the planner's claims (the private-key signer) the token of the custody is the app's
        // word: the bind is not signed blind (finding R9FB-2)
        add('curve-terms-invalid', `output ${j}: this signer cannot check which token the amend binds an unbound curve to: use a wallet extension for this action`, { output: j });
      } else if (was?.kind === 'KobCurveAsk' && /^0{64}$/.test((was.state as { tokenCovId: string }).tokenCovId) && expected) {
        const want = expected.binds?.[am.covenantId];
        const got = (os.state as { tokenCovId?: string }).tokenCovId;
        if (!want || got !== want) add('curve-terms-invalid', `output ${j}: the amend of an unbound curve names ${shortId(String(got))}, not the token of its custody`, { output: j });
      }
      // an amend that changes the price of a limit stored as an auction must end the schedule: kept,
      // the slope from an origin long past makes the order trade at its old limit at once (finding R9FC2-1).
      // Judged on the signed states alone, so it holds in the frame too.
      if (was && os.kind === was.kind && /^Kob(Ask|Bid)/.test(was.kind)) {
        const ws = was.state as unknown as Record<string, string>;
        const ns = os.state as unknown as Record<string, string>;
        const repriced = ws.price !== ns.price;
        const scheduleKept = BigInt(ns.slope ?? '0') !== 0n && ns.slope === ws.slope && ns.priceEnd === ws.priceEnd;
        if (repriced && scheduleKept) add('order-terms-invalid', `output ${j}: the amend changes the price but keeps the old schedule (slope and end price): the order would trade at its old limit ${ws.priceEnd} at once, not at the new price`, { output: j });
      }
      if (was && JSON.stringify(deliveryOf(was), bigReplacer) !== JSON.stringify(deliveryOf(os), bigReplacer)) add('order-terms-invalid', `output ${j}: the amend changes the order's delivery (mode, tip, threshold or bought), which an amend keeps`, { output: j });
      orders.push({ output: j, covenantId: am.covenantId, description, state: os, value, locked, deadline, verified, custody: null, custodies: [], amendedFrom: am.input, delivery: deliveryOf(os) });
      return { ...blank, kind: 'order', flagged: !verified, order: { covenantId: am.covenantId, description, verified, locked, deadline } };
    }
    const sw = sweepByOutput.get(j);
    if (sw) {
      // verified above: the same script as the order input's, bound to its covenant id from that
      // input (the same order, unchanged)
      const os = sw.order;
      if (os.state.maker !== maker) add('order-not-maker', `output ${j}: the swept order names ${shortId(os.state.maker)} as maker, not the connected wallet key`, { output: j, params: { maker: os.state.maker } });
      const description = describeOrder(os, kob);
      const locked = splitOrderValue(description, value);
      orders.push({ output: j, covenantId: sw.covenantId, description, state: os, value, locked, deadline: null, verified: true, custody: null, custodies: [], sweptFrom: sw.input, delivery: deliveryOf(os) });
      return { ...blank, kind: 'order', order: { covenantId: sw.covenantId, description, verified: true, locked, deadline: null } };
    }
    const cl = claimByOutput.get(j);
    if (cl) {
      // checked above: the order's script with only `bought` set to 0, bound to its covenant id
      // from its input
      const os = { ...orderStates.get(cl.input)!, state: { ...orderStates.get(cl.input)!.state, bought: '0' } } as OrderState;
      const description = describeOrder(os, kob);
      const locked = splitOrderValue(description, value);
      orders.push({ output: j, covenantId: cl.cov, description, state: os, value, locked, deadline: null, verified: true, custody: null, custodies: [], claimedFrom: cl.input, delivery: deliveryOf(os) });
      return { ...blank, kind: 'order', order: { covenantId: cl.cov, description, verified: true, locked, deadline: null } };
    }
    const tok = tokenOutputs.get(j);
    if (tok) {
      let ok = false;
      try {
        ok = kob.tokenScriptPublicKey(tok.program, tok.state) === out.scriptPublicKey;
      } catch {
        ok = false;
      }
      if (!ok) add('output-script-mismatch', `output ${j}: the script is not the ${tok.program} token script of the planned token state`, { output: j });
      const st = tok.state;
      const ref = tokenRef(registry, tok.covenantId);
      const token = { ref, amount: big(st.amount), owner: st.owner, ownerScheme: ownerTypeOf(st), escrowOf: isCovenantOwned(st) ? st.owner : null, ext: extensionOfState(st) };
      // A borrow setting is kept only on the wallet's own change, and only with the setting of every
      // wallet input of that token. The owner path spends such a holding, and its change keeps the
      // setting. On a recipient, a custody or any other output it stays blocking.
      const keepsSetting =
        isKcc20State(st) && isKeyOwned(st, tok.program) && st.owner === maker && inputBorrow.get(tok.covenantId)?.maker.size === 1 && inputBorrow.get(tok.covenantId)!.maker.has(borrowKeyOf(st));
      const unplain = keepsSetting ? null : unplainTokenState(st);
      if (unplain) add('token-state-unplain', `output ${j}: the token state carries ${unplain}: tokens with these features could be moved by someone else`, { output: j });
      if (isCovenantOwned(st)) {
        if (newCovenantIds.has(st.owner)) return { ...blank, kind: 'custody', flagged: !ok, token };
        // the custody left to an order this tx fills
        if (takenCovs.has(st.owner) && tok.covenantId === takeToken) return { ...blank, kind: 'fill-continue', flagged: !ok, token };
        add('token-to-unknown-owner', `output ${j}: ${human(ref, token.amount)} would be locked in covenant ${shortId(st.owner)}, which this transaction does not create: the tokens could be lost`, { output: j, params: { owner: st.owner } });
        return { ...blank, kind: 'unknown-covenant', flagged: true, token };
      }
      if (isKeyOwned(st, tok.program)) {
        if (st.owner === maker) return { ...blank, kind: 'token-change', flagged: !ok, token };
        // the tokens a bid this tx fills buys, delivered to its maker
        if (bidMakers.has(st.owner.toLowerCase()) && tok.covenantId === takeToken) return { ...blank, kind: 'fill-payout', flagged: !ok, token, recipient: st.owner };
        const ix = expectedTransfers.findIndex((t) => t.pubkey === st.owner && t.amount === token.amount && (!t.covenantId || t.covenantId === tok.covenantId));
        if (ix >= 0) {
          expectedTransfers.splice(ix, 1);
          add('transfer-expected', `output ${j}: ${human(ref, token.amount)} go to ${shortId(st.owner)} as requested`, { output: j });
          return { ...blank, kind: 'token-out', flagged: false, token, recipient: st.owner };
        }
        add('transfer-out', `output ${j}: ${human(ref, token.amount)} would be TRANSFERRED to another key (${shortId(st.owner)})`, { output: j, params: { recipient: st.owner, amount: token.amount } });
        return { ...blank, kind: 'token-out', flagged: true, token, recipient: st.owner };
      }
      add('token-to-unknown-owner', `output ${j}: ${human(ref, token.amount)} would go to an owner of unknown type (${ownerTypeOf(st)})`, { output: j });
      return { ...blank, kind: 'unknown-covenant', flagged: true, token };
    }
    const pk = p2pkOwner(out.scriptPublicKey);
    if (pk && !out.covenant) {
      if (pk === maker) return { ...blank, kind: 'kas-change' };
      // what an ask this tx fills is due, paid to its maker
      if (askMakers.has(pk)) return { ...blank, kind: 'fill-payout', recipient: pk };
      // the refund an ending bid fill is due to its maker, exactly
      const rf = bidRefunds.get(j);
      if (rf && rf.maker === pk.toLowerCase() && rf.value === value) return { ...blank, kind: 'fill-payout', recipient: pk };
      const ix = expectedPayments.findIndex((p) => p.pubkey === pk && p.amount === value);
      if (ix >= 0) {
        expectedPayments.splice(ix, 1);
        add('payment-expected', `output ${j}: ${formatKas(value)} KAS go to ${shortId(pk)} as requested`, { output: j });
        return { ...blank, kind: 'payment-out', recipient: pk };
      }
      add('payment-out', `output ${j}: ${formatKas(value)} KAS would be PAID to another key (${shortId(pk)})`, { output: j, params: { recipient: pk, amount: value } });
      return { ...blank, kind: 'payment-out', flagged: true, recipient: pk };
    }
    // the coin of the wallet's own open creator lock, KAS that only its key spends now. The unlock
    // returns it, less its fee, as change. It stays the wallet's only in a lock-coin transaction
    // (checked once every output is read).
    const autoOf = !out.covenant ? autoCoinSpks.get(out.scriptPublicKey) : undefined;
    if (autoOf) {
      autoCoinOuts.push({ output: j, until: autoOf.until });
      return { ...blank, kind: 'lock-coin' };
    }
    const coinOf = !out.covenant ? lockCoinSpks.get(out.scriptPublicKey) : undefined;
    if (coinOf) {
      lockCoinOuts.push({ output: j, until: coinOf.until });
      return { ...blank, kind: 'kas-change' };
    }
    // the continuation of an order this tx fills, bound to its covenant id, which its covenant
    // checks
    if (out.covenant && takenCovs.has(out.covenant.covenantId) && P2SH_RE.test(out.scriptPublicKey)) return { ...blank, kind: 'fill-continue' };
    add('output-unknown', `output ${j}: ${formatKas(value)} KAS would go to a script this app cannot identify${out.covenant ? ' (a covenant output)' : ''}`, { output: j });
    return { ...blank, kind: out.covenant ? 'unknown-covenant' : 'unknown', flagged: true };
  }

  // ------------------------------------------- triggers (touch evidence of armed / trailed orders)
  /**
   * The trigger of order input `i` spent through `plan`, or null when this spend arms nothing.
   *
   * It mirrors the covenants (contracts/orders KobCondAsk, KobCondBid, KobIfdBid and KobIfdAsk
   * `settle`, `fill` and `update`, and their `touch*` functions), whose entry signatures are
   *
   *   KobCondAsk.settle(nb, tokenIn, tokOut, leg, ev, tk, t)
   *   KobCondBid.settle(nb, tokIn, leg, ev, t, form, refundOut)
   *   KobIfdBid.fill(nb, tokenTplIn, exitOut, cPre, cSuf, ev, t)
   *   KobIfdAsk.settle(nb, tokenIn, tokOut, exitOut, cPre, cSuf, ev, tk, t)
   *
   * and `update(ev, tk)`, or `update(ev)` for KobIfdBid. `tk >= 0` means ask evidence with its
   * custody at `tk`, otherwise bid evidence.
   */
  function triggerOf(i: number, os: OrderState, plan: Extract<SigPlan, { kind: 'entry' }>, covenantId: Hex | null): DecodedTrigger | null {
    const s = os.state as unknown as Record<string, string>;
    const base = baseKind(os.kind);
    const args = plan.args;
    const int = (k: number): bigint | null => {
      const a = args[k];
      return a && a.kind === 'int' && /^-?\d+$/.test(a.value) ? BigInt(a.value) : null;
    };
    const armed = big(s.armed ?? '0');
    let path: 'fill' | 'update';
    let ev: bigint | null = null;
    let tk: bigint | null = null;
    let stop = 0n;
    if (plan.entry === 'update') {
      if (base !== 'KobCondAsk' && base !== 'KobCondBid' && base !== 'KobIfdBid' && base !== 'KobIfdAsk') return null;
      path = 'update';
      ev = int(0);
      tk = base === 'KobIfdBid' ? null : int(1);
      stop = big(base === 'KobIfdBid' || base === 'KobIfdAsk' ? s.entryStop : s.stopPrice);
    } else {
      const n = fillArg(args[0]);
      if (n === null || n <= 0n || armed !== 0n) return null;
      path = 'fill';
      if (base === 'KobCondAsk' && plan.entry === 'settle' && int(3) === 1n && big(s.stopPrice) > 0n) [ev, tk, stop] = [int(4), int(5), big(s.stopPrice)];
      else if (base === 'KobCondBid' && plan.entry === 'settle' && int(2) === 1n && big(s.stopPrice) > 0n) [ev, stop] = [int(3), big(s.stopPrice)];
      else if (base === 'KobIfdBid' && plan.entry === 'fill' && big(s.entryStop) > 0n) [ev, stop] = [int(5), big(s.entryStop)];
      else if (base === 'KobIfdAsk' && plan.entry === 'settle' && big(s.entryStop) > 0n) [ev, tk, stop] = [int(6), int(7), big(s.entryStop)];
      else return null;
    }
    // a sell stop / sell-stop entry arms on a resting ASK at or below its stop, a buy stop /
    // buy-stop entry on a resting BID at or above it; an update of a stop ORDER also trails on the
    // other side (KobCondAsk up on resting bids, KobCondBid down on resting asks)
    const armSide: 'ask' | 'bid' = base === 'KobCondAsk' || base === 'KobIfdAsk' ? 'ask' : 'bid';
    const sides: ('ask' | 'bid')[] = path === 'update' && (base === 'KobCondAsk' || base === 'KobCondBid') ? ['ask', 'bid'] : [armSide];
    const minTouch = big(s.minTouch);
    const minRestDaa = big(s.minRestDaa);
    const lock = big(tx.lockTime);
    const nIn = BigInt(tx.inputs.length);
    const evIdx = ev !== null && ev >= 0n && ev < nIn && Number(ev) !== i ? Number(ev) : -1;
    // the arguments name the side the covenant authenticates at ev: an ask when tk >= 0 (its
    // custody at tk), a bid otherwise
    const argSide: 'ask' | 'bid' = tk !== null && tk >= 0n ? 'ask' : 'bid';
    const fam = familyOfKind(os.kind);
    const eState = evIdx >= 0 ? orderStates.get(evIdx) : undefined;
    const ePlan = evIdx >= 0 ? built.plans[evIdx] : undefined;
    // plain: a KobAsk / KobBid of the order's family (KobCross, conditional and if-done fills are
    // never evidence)
    const plain = !!eState && (eState.kind === kindFor('KobAsk', fam) || eState.kind === kindFor('KobBid', fam));
    const es = plain ? (eState!.state as unknown as Record<string, string>) : null;
    const side: 'ask' | 'bid' | null = es ? (baseKind(eState!.kind) === 'KobAsk' ? 'ask' : 'bid') : null;
    // the same token AND the same scale (prices comparable)
    const sameToken = !!es && es.tokenCovId === s.tokenCovId && big(es.scale) === big(s.scale);
    // the evidence is FILLED here: its own fill entry (KobAsk.settle / KobBid.fill) with n > 0 (its
    // script enforces the fill for that n)
    const amount = es && ePlan?.kind === 'entry' && ePlan.entry === (side === 'ask' ? 'settle' : 'fill') ? fillArg(ePlan.args[0]) : null;
    const filled = amount !== null && amount > 0n;
    const evInput = evIdx >= 0 ? tx.inputs[evIdx]! : null;
    const evCov = evInput?.utxo.covenantId ?? null;
    // an ask's custody (tk): the token input of this token owned by the ask's covenant id
    const custodyInput: number | null = argSide === 'ask' ? Number(tk) : null;
    let custody = true;
    if (side === 'ask' && argSide === 'ask') {
      const c = custodyInput !== null && custodyInput < tx.inputs.length ? inputs[custodyInput]!.token : null;
      custody = !!c && !!evCov && c.escrowOf === evCov && c.ref.covenantId === s.tokenCovId;
    }
    const price = es ? big(es.price) : null;
    const notDecaying = !!es && big(es.slope) === 0n;
    let exposedSince: bigint | null = null;
    if (es && evInput) {
      let x = big(evInput.utxo.blockDaaScore) + big(es.interval);
      if (big(es.activeFrom) > x) x = big(es.activeFrom);
      if (side === 'ask' && custodyInput !== null && custodyInput < tx.inputs.length) {
        const td = big(tx.inputs[custodyInput]!.utxo.blockDaaScore);
        if (td > x) x = td;
      }
      exposedSince = x;
    }
    let effect: 'arm' | 'trail' = 'arm';
    let trail: DecodedTrigger['trail'] = null;
    let priceOk = false;
    // the side must be one the order accepts on this path AND the one its arguments name (the
    // template the covenant reads)
    const sideOk = side !== null && side === argSide && sides.includes(side);
    if (sideOk && price !== null) {
      if (side === armSide) {
        priceOk = armSide === 'ask' ? price <= stop : price >= stop;
      } else {
        effect = 'trail';
        const steps = trailSteps(base === 'KobCondAsk', s, price);
        trail = { steps, newStop: base === 'KobCondAsk' ? stop + steps * big(s.trailStep) : stop - steps * big(s.trailStep) };
        priceOk = steps >= 1n;
      }
    }
    const checks = {
      plain, sameToken, filled, custody, notDecaying, side: sideOk, price: priceOk, amount: amount !== null && amount >= minTouch,
      rest: exposedSince !== null && exposedSince + minRestDaa <= lock, active: lock >= big(s.activeFrom),
    };
    return {
      input: i, covenantId, kind: os.kind, path, rule: { sides, stop, minTouch, minRestDaa },
      evidence: { input: ev === null ? -1 : Number(ev), custodyInput, kind: eState?.kind ?? null, covenantId: evCov, side, price, amount, exposedSince },
      effect, trail, checks, ok: Object.values(checks).every(Boolean), pair: null,
    };
  }
  /**
   * The trigger of a pair stop (`KobCondPair` stop leg, `KobIfdPair` stop entry) spent through
   * `plan`, or null when this spend arms nothing.
   *
   * The entries are, from the headers in contracts/orders,
   *
   *   KobCondPair.settle(nb, custIn, tTplIn, t, sOut, tOut, leg, evA, evB, tk, evMode, upd, k)
   *   KobIfdPair.fill(nb, aIn, bIn, aTplIn, bTplIn, exitOut, amt, cPre, cSuf, evA, evB, tk,
   *                   evMode, t, aOut, bOut, xc, upd)
   *
   * `nb > 0` with `upd 0` on an unarmed stop (a conditional's leg 1) arms in the fill. `nb 0` with
   * `upd 1` is the update, where a conditional's `k = 0` arms and `k >= 1` trails by k steps.
   * Evidence mode 0 is plain resting KAS-book orders of A (input evA) and of B (input evB) filled
   * here, with the ask leg's custody at tk. Mode 1 is a resting `KobPair` of this pair (A, B, both
   * scales) filled here (input evA), with its custody at tk. The rule (sides, least evidence, rest)
   * is kob-wasm `pairTriggerRule`, and the price test is kob-wasm `pairArms` and
   * `condPairTrailCheck`.
   */
  function pairTriggerOf(i: number, os: OrderState, plan: Extract<SigPlan, { kind: 'entry' }>, covenantId: Hex | null): DecodedTrigger | null {
    const cond = os.kind === 'KobCondPair';
    if (!cond && os.kind !== 'KobIfdPair') return null;
    if (plan.entry !== (cond ? 'settle' : 'fill')) return null;
    const s = os.state as unknown as Record<string, string>;
    const args = plan.args;
    const int = (k: number): bigint | null => {
      const a = args[k];
      return a && a.kind === 'int' && /^-?\d+$/.test(a.value) ? BigInt(a.value) : null;
    };
    const [iEvA, iEvB, iTk, iMode, iUpd] = cond ? [7, 8, 9, 10, 11] : [9, 10, 11, 12, 17];
    const n = fillArg(args[0]);
    const upd = int(iUpd);
    const armed = big(s.armed ?? '0');
    const stop = big(cond ? s.stopPrice : s.entryStop);
    let path: 'fill' | 'update';
    let effect: 'arm' | 'trail' = 'arm';
    let k = 0n;
    if (upd === 1n && n === 0n) {
      path = 'update';
      if (cond) {
        k = int(12) ?? -1n;
        if (k >= 1n) effect = 'trail';
      }
    } else if (n !== null && n > 0n && upd === 0n && armed === 0n && stop > 0n && (!cond || int(6) === 1n)) path = 'fill';
    else return null;
    const pf = pairFactsOf(os)!;
    let rule: PairTriggerRule | null = null;
    try {
      rule = kob.pairTriggerRule(os);
    } catch {
      rule = null;
    }
    const modeArg = int(iMode);
    const mode: 'kasBooks' | 'pair' | 'invalid' = modeArg === 0n ? 'kasBooks' : modeArg === 1n ? 'pair' : 'invalid';
    const sides = effect === 'trail' ? (rule?.trail ?? null) : (rule?.arm ?? null);
    const wantA: 'ask' | 'bid' = sides ? (mode === 'pair' ? sides.pair : sides.kasBooks.a) : 'ask';
    const wantB: 'ask' | 'bid' | null = sides && mode === 'kasBooks' ? sides.kasBooks.b : null;
    const lock = big(tx.lockTime);
    const nIn = BigInt(tx.inputs.length);
    const at = (v: bigint | null): number => (v !== null && v >= 0n && v < nIn && Number(v) !== i ? Number(v) : -1);
    const tkIdx = at(int(iTk));
    const minTouch = big(s.minTouch);
    const minRestDaa = big(s.minRestDaa);
    const minTouchB = rule?.minTouchB != null ? big(rule.minTouchB) : null;

    /**
     * one evidence read: a plain KAS-book order of `token` (mode 0) or a resting KobPair of this
     * pair (mode 1) at input ev
     */
    const read = (ev: number, token: PairTokenFacts | null): { e: DecodedTrigger['evidence']; plain: boolean; same: boolean; filled: boolean; custody: boolean; flat: boolean } => {
      const eState = ev >= 0 ? orderStates.get(ev) : undefined;
      const ePlan = ev >= 0 ? built.plans[ev] : undefined;
      const evInput = ev >= 0 ? tx.inputs[ev]! : null;
      const evCov = evInput?.utxo.covenantId ?? null;
      const es = eState ? (eState.state as unknown as Record<string, string>) : null;
      let plain = false;
      let same = false;
      let side: 'ask' | 'bid' | null = null;
      let custodyToken: Hex | null = null;
      if (eState && token) {
        // mode 0: the KobAsk / KobBid of the token's own family
        const fam = token.family ?? 'kcc20';
        plain = eState.kind === kindFor('KobAsk', fam) || eState.kind === kindFor('KobBid', fam);
        if (plain) {
          side = baseKind(eState.kind) === 'KobAsk' ? 'ask' : 'bid';
          same = es!.tokenCovId === token.covId && big(es!.scale) === token.scale;
          custodyToken = side === 'ask' ? token.covId : null;
        }
      } else if (eState && !token) {
        // mode 1: a KobPair of exactly this pair (A, B, scale(A), scale(B))
        plain = eState.kind === 'KobPair';
        const ef = plain ? pairFactsOf(eState) : null;
        if (ef) {
          side = ef.side === 'sell' ? 'ask' : 'bid';
          same = ef.a.covId === pf.a.covId && ef.b.covId === pf.b.covId && ef.a.scale === pf.a.scale && ef.b.scale === pf.b.scale;
          custodyToken = ef.side === 'sell' ? ef.a.covId : ef.b.covId;
        }
      }
      // FILLED here: its own fill entry (KobAsk.settle, KobBid.fill, KobPair.settle) with n > 0
      // (its script enforces the fill for that n)
      const fillEntry = side === 'bid' && token ? 'fill' : 'settle';
      const amount = plain && ePlan?.kind === 'entry' && ePlan.entry === fillEntry ? fillArg(ePlan.args[0]) : null;
      // its custody (an ask leg, a pair order): input tk, a token input of that token owned by the
      // evidence's covenant id
      let custody = true;
      let custodyInput: number | null = null;
      if (custodyToken !== null) {
        custodyInput = tkIdx >= 0 ? tkIdx : null;
        const c = custodyInput !== null ? inputs[custodyInput]!.token : null;
        custody = !!c && !!evCov && c.escrowOf === evCov && c.ref.covenantId === custodyToken;
      }
      let exposedSince: bigint | null = null;
      if (es && evInput && plain) {
        let x = big(evInput.utxo.blockDaaScore) + big(es.interval ?? '0');
        if (big(es.activeFrom ?? '0') > x) x = big(es.activeFrom);
        if (custodyInput !== null) {
          const td = big(tx.inputs[custodyInput]!.utxo.blockDaaScore);
          if (td > x) x = td;
        }
        exposedSince = x;
      }
      return {
        e: { input: ev, custodyInput, kind: eState?.kind ?? null, covenantId: evCov, side, price: es && plain ? big(es.price) : null, amount, exposedSince },
        plain, same, filled: amount !== null && amount > 0n, custody, flat: !!es && plain && big(es.slope ?? '0') === 0n,
      };
    };
    const evA = at(int(iEvA));
    const evB = mode === 'kasBooks' ? at(int(iEvB)) : -1;
    const A = read(evA, mode === 'pair' ? null : pf.a);
    const B = mode === 'kasBooks' ? read(evB, pf.b) : null;
    // exactly one leg of mode 0 is an ask (its custody is tk)
    const custodyOk = mode === 'kasBooks' ? (A.e.side === 'ask' ? A.custody : B!.custody) && (A.e.side !== B!.e.side) : A.custody;
    const sideOk = sides !== null && A.e.side === wantA && (B === null || B.e.side === wantB);
    let priceOk = false;
    let trail: DecodedTrigger['trail'] = null;
    if (sideOk && A.e.price !== null && (B === null || B.e.price !== null)) {
      const ev: PairEvidence = mode === 'pair' ? { mode: 'pair', price: A.e.price.toString() } : { mode: 'kasBooks', a: A.e.price.toString(), b: B!.e.price!.toString() };
      try {
        if (effect === 'trail') {
          priceOk = kob.condPairTrailCheck(os, ev, k);
          const step = big(s.trailStep);
          trail = { steps: k, newStop: pf.side === 'sell' ? stop + k * step : stop - k * step };
        } else priceOk = kob.pairArms(os, ev) === true;
      } catch {
        priceOk = false;
      }
    }
    const amountOk = A.e.amount !== null && A.e.amount >= minTouch && (B === null || (B.e.amount !== null && minTouchB !== null && B.e.amount >= minTouchB));
    const rested = (e: DecodedTrigger['evidence']) => e.exposedSince !== null && e.exposedSince + minRestDaa <= lock;
    const checks = {
      plain: mode !== 'invalid' && A.plain && (B === null || B.plain), sameToken: A.same && (B === null || B.same), filled: A.filled && (B === null || B.filled),
      custody: custodyOk, notDecaying: A.flat && (B === null || B.flat), side: sideOk, price: priceOk, amount: amountOk,
      rest: rested(A.e) && (B === null || rested(B.e)), active: lock >= big(s.activeFrom),
    };
    return {
      input: i, covenantId, kind: os.kind, path, rule: { sides: [wantA], stop, minTouch, minRestDaa },
      evidence: A.e, effect, trail, checks, ok: Object.values(checks).every(Boolean),
      pair: { mode, evidenceB: B?.e ?? null, minTouchB, want: { a: wantA, b: wantB } },
    };
  }
  /**
   * Findings of a pair trigger: invalid evidence or an unmet rule is blocking; a valid one is shown
   * (info).
   */
  function reportPairTrigger(t: DecodedTrigger, where: string, input: number) {
    const x = t.pair!;
    const params = { evidence: t.evidence.input, mode: x.mode };
    const legs = x.evidenceB ? [t.evidence, x.evidenceB] : [t.evidence];
    const legName = (e: DecodedTrigger['evidence']) => `input ${e.input}`;
    if (x.mode === 'invalid' || !t.checks.plain || !t.checks.sameToken || !t.checks.filled || !t.checks.custody) {
      const why = x.mode === 'invalid'
        ? 'its evidence mode is neither 0 (two KAS-book fills) nor 1 (a resting pair order)'
        : !t.checks.plain
          ? x.mode === 'pair'
            ? `${legName(t.evidence)} is not a resting KobPair${t.evidence.kind ? ` (it is a ${t.evidence.kind})` : ''}`
            : `${legs.map(legName).join(' / ')} must be plain KobAsk / KobBid orders of the KAS books of A and of B`
          : !t.checks.sameToken
            ? x.mode === 'pair' ? `${legName(t.evidence)} is a pair order of another pair or scale` : 'an evidence order trades another token or unit'
            : !t.checks.filled
              ? 'an evidence order is not filled by this transaction'
              : 'the custody input named for the evidence is not that order\'s custody';
      add('trigger-evidence-invalid', `${where}: its trigger evidence is invalid: ${why}. Only two KAS-book fills (one of A, one of B) or the fill of a resting pair order of the same pair arms a pair stop`, { input, params });
      return;
    }
    const bad: string[] = [];
    if (!t.checks.side) {
      bad.push(x.mode === 'pair'
        ? `the pair order is a resting ${t.evidence.side}, but the rule needs a resting ${x.want.a}`
        : `the KAS-book legs are a resting ${t.evidence.side} of A and ${x.evidenceB?.side} of B, but the rule needs a resting ${x.want.a} of A and ${x.want.b} of B`);
    } else if (!t.checks.price) {
      bad.push(t.effect === 'trail'
        ? `the evidence does not justify exactly ${t.trail?.steps ?? 0n} trailing step(s)`
        : x.mode === 'pair'
          ? `its price ${t.evidence.price} is not ${x.want.a === 'ask' ? 'at or below' : 'at or above'} the stop ${t.rule.stop}`
          : `the implied rate of the quotes ${t.evidence.price} (A) and ${x.evidenceB?.price} (B) is not ${x.want.a === 'ask' ? 'at or below' : 'at or above'} the stop ${t.rule.stop}`);
    }
    if (!t.checks.amount) bad.push(`the evidence fills on-chain amount ${t.evidence.amount} of A${x.evidenceB ? ` and ${x.evidenceB.amount} of B` : ''}, below minTouch ${t.rule.minTouch}${x.minTouchB !== null && x.evidenceB ? ` / ${x.minTouchB}` : ''}`);
    if (!t.checks.notDecaying) bad.push('an evidence order decays (not a quote)');
    if (!t.checks.rest) bad.push(`an evidence order rested less than minRestDaa ${t.rule.minRestDaa} before the lock time`);
    if (!t.checks.active) bad.push('the order is not active yet');
    if (bad.length) {
      add('trigger-rule-unmet', `${where}: the evidence does not satisfy the order's trigger rule: ${bad.join('; ')}`, { input, params });
      return;
    }
    const what = x.mode === 'pair'
      ? `the fill of a resting pair ${t.evidence.side} (input ${t.evidence.input}) at ${t.evidence.price} B per whole A, on-chain amount ${t.evidence.amount} of A`
      : `the fills of a resting ${t.evidence.side} of A (input ${t.evidence.input}, ${t.evidence.price} sompi) and a resting ${x.evidenceB?.side} of B (input ${x.evidenceB?.input}, ${x.evidenceB?.price} sompi)`;
    add('trigger-evidence', `${where} is ${t.effect === 'trail' ? `trailed to stop ${t.trail!.newStop}` : 'armed'} by ${what} (needs ${t.rule.minTouch} of A)`, { input, params });
  }
  const triggers = new Map<number, DecodedTrigger>();
  for (const d of inputs) {
    const plan = built.plans[d.index]!;
    const os = orderStates.get(d.index);
    if (!os || !d.order || plan.kind !== 'entry') continue;
    const t = isPairKind(os.kind) ? pairTriggerOf(d.index, os, plan, d.order.covenantId) : triggerOf(d.index, os, plan, d.order.covenantId);
    if (!t) continue;
    triggers.set(d.index, t);
    const where = `input ${d.index} (${t.kind}.${t.path === 'update' ? 'update' : plan.entry})`;
    const params = { evidence: t.evidence.input };
    if (t.pair) {
      reportPairTrigger(t, where, d.index);
      continue;
    }
    if (!t.checks.plain || !t.checks.sameToken || !t.checks.filled || !t.checks.custody) {
      const fam = familyOfKind(t.kind);
      const why = !t.checks.plain
        ? `input ${t.evidence.input} is not a plain ${kindFor('KobAsk', fam)} / ${kindFor('KobBid', fam)} order${t.evidence.kind ? ` (it is a ${t.evidence.kind})` : ''}`
        : !t.checks.sameToken
          ? `input ${t.evidence.input} trades another token or unit`
          : !t.checks.filled
            ? `input ${t.evidence.input} is not filled by this transaction`
            : `input ${t.evidence.custodyInput} is not the custody of the evidence ask`;
      add('trigger-evidence-invalid', `${where}: its trigger evidence is invalid: ${why}. Only the fill of a plain resting order of the same token arms a stop`, { input: d.index, params });
      continue;
    }
    const bad: string[] = [];
    if (!t.checks.side) bad.push(`it is a resting ${t.evidence.side}, but the order needs a resting ${t.rule.sides.join(' or ')} and its arguments name a resting ${t.evidence.custodyInput !== null ? 'ask' : 'bid'}`);
    else if (!t.checks.price) bad.push(t.effect === 'trail' ? `its quote ${t.evidence.price} justifies no trailing step` : `its quote ${t.evidence.price} is not ${t.rule.sides[0] === 'ask' ? 'at or below' : 'at or above'} the stop ${t.rule.stop}`);
    if (!t.checks.amount) bad.push(`on-chain amount ${t.evidence.amount} filled, below minTouch ${t.rule.minTouch}`);
    if (!t.checks.notDecaying) bad.push('it decays (not a quote)');
    if (!t.checks.rest) bad.push(`it rested since DAA ${t.evidence.exposedSince}, less than minRestDaa ${t.rule.minRestDaa} before the lock time`);
    if (!t.checks.active) bad.push('the order is not active yet');
    if (bad.length) {
      add('trigger-rule-unmet', `${where}: the fill of input ${t.evidence.input} does not satisfy the order's trigger rule: ${bad.join('; ')}`, { input: d.index, params });
      continue;
    }
    add('trigger-evidence', `${where} is ${t.effect === 'trail' ? `trailed to stop ${t.trail!.newStop}` : 'armed'} by the fill of input ${t.evidence.input}: a resting ${t.evidence.side} quoting ${t.evidence.price}, on-chain amount ${t.evidence.amount} (needs ${t.rule.minTouch})`, {
      input: d.index, params,
    });
  }

  // ---------------------------------------------------------------- spends (order inputs)
  const spends: DecodedSpend[] = inputs
    .filter((d) => d.order)
    .map((d) => {
      const o = d.order!;
      const cov = o.covenantId;
      const owned = inputs.filter((t) => t.token && t.token.escrowOf && t.token.escrowOf === cov);
      const sum = (xs: DecodedInput[]): bigint => xs.reduce((a, t) => a + t.token!.amount, 0n);
      const sw = sweepByInput.get(d.index);
      const swept = !!sw && o.action === 'cancel';
      const st = orderStates.get(d.index);
      const bf = st ? boughtOf(st) : null;
      const cl = claims.get(d.index);
      const custodyIn = cl ? cl.custodyInput : bf && cov ? (owned.map((x) => x.index).find((k) => isBoughtCustody(k, bf, cov)) ?? null) : null;
      const boughtPart = bf ? { bought: { amount: bf.amount, input: custodyIn, continuesAt: cl?.output ?? null } } : {};
      // the order's own token(s): its token (a pair order: A and B, each with its custody per the
      // state) and, apart, FOREIGN strays of any other token owned by the same id (matcher.md 1.2)
      const pair = o.description?.pair ?? null;
      // An unbound curve's state names token 0. Its custody's token is its own (as listingOf,
      // data/stream-book.ts). The custody is an output of the curve's own transaction, its token's
      // genesis (`unboundCustodyToken`, kob/cancel.ts), so it is picked by that first: a stray of
      // another token with the same amount must not take its place. The amount is the
      // fallback.
      const unbound = o.description?.curve?.unbound
        ? (owned.find((t) => t.outpoint.txid.toLowerCase() === d.outpoint.txid.toLowerCase()) ?? owned.find((t) => t.token!.amount === o.description!.tokenAmount) ?? owned[0])
        : undefined;
      const ownToken = unbound ? unbound.token!.ref.covenantId : (o.description?.tokenCovId ?? null);
      const quoteToken = pair && pair.quote.covId !== pair.base.covId ? pair.quote.covId : null;
      const mine = owned.filter((t) => ownToken === null || t.token!.ref.covenantId === ownToken);
      const total = sum(mine);
      const boughtHeld = (token: Hex): bigint => (bf && bf.token === token ? bf.amount : 0n);
      const heldOf = (token: Hex): bigint => boughtHeld(token) + (pair ? pair.custodies.filter((c) => c.token === token).reduce((x, c) => x + c.amount, 0n) : (o.description?.tokenAmount ?? 0n));
      const expectedCustody = ownToken !== null ? heldOf(ownToken) : 0n;
      const strayOf = (released: bigint, held: bigint): bigint => (swept ? released : released > held ? released - held : 0n);
      let pairTokens: DecodedSpend['pairTokens'] = null;
      if (pair) {
        pairTokens = [{ role: 'base' as const, token: pair.base.covId }, ...(quoteToken ? [{ role: 'quote' as const, token: quoteToken }] : [])].map(({ role, token }) => {
          const released = sum(owned.filter((t) => t.token!.ref.covenantId === token));
          const custody = heldOf(token);
          return { role, ref: tokenRef(registry, token), released, custody, strays: strayOf(released, custody) };
        });
      }
      const others = new Map<Hex, { ref: TokenRef; amount: bigint; utxos: number; foreign: boolean }>();
      for (const t of owned) {
        if (mine.includes(t)) continue;
        const k = t.token!.ref.covenantId;
        // B of a pair order is one of its own tokens: only its EXCESS over the custody the state
        // holds is a stray
        if (k === quoteToken) continue;
        const cur = others.get(k) ?? { ref: t.token!.ref, amount: 0n, utxos: 0, foreign: true };
        cur.amount += t.token!.amount;
        cur.utxos++;
        others.set(k, cur);
      }
      const quote = pairTokens?.find((x) => x.role === 'quote');
      if (quote && quote.strays > 0n) {
        const n = owned.filter((t) => t.token!.ref.covenantId === quoteToken).length;
        others.set(quote.ref.covenantId, { ref: quote.ref, amount: quote.strays, utxos: swept ? n : Math.max(n - (quote.custody > 0n ? 1 : 0), 0), foreign: false });
      }
      // a verified sweep: the maker's cancel continued the order under the same script; every token
      // input owned by it is a stray (its custody, owned by the same id, must stay where it is:
      // `expected.untouched`)
      if (swept) {
        return {
          ...(o.retired ? { retired: o.retired } : {}),
          input: d.index, covenantId: cov, description: o.description, action: 'sweep' as const, makerIsWallet: o.makerIsWallet,
          tokensReleased: total, strays: total, otherStrays: [...others.values()], pairTokens, trigger: null, ...boughtPart,
          sweptTo: { output: sw!.output, utxos: owned.length, kas: owned.reduce((x, t) => x + t.amount, 0n), value: { was: d.amount, now: sw!.value } },
        };
      }
      return {
        ...(o.retired ? { retired: o.retired } : {}),
        input: d.index, covenantId: cov, description: o.description, action: cl?.output != null ? ('claim' as const) : o.action, makerIsWallet: o.makerIsWallet,
        tokensReleased: total, strays: strayOf(total, expectedCustody), otherStrays: [...others.values()], pairTokens,
        trigger: triggers.get(d.index) ?? null, ...boughtPart,
      };
    });
  // An order-ending cancel or refund must spend every custody its state holds (finding R8F2b-1):
  // the tokens the state holds of each of its tokens, as one input owned by the order's covenant id,
  // plain, under the class (extension commitment) the state pins. Once the covenant id has ended,
  // nothing can move a custody left unspent. The check reads only the signed order input's state and
  // the token inputs' plan states, which their scripts bind, so it holds with no node facts too (the
  // private-key frame). Where the tokens then go is held by the output checks.
  //
  // A spend that keeps the order alive (a sweep, an amend in place, a claim that continues it) must
  // leave every custody its state holds: a custody input of exactly that state is refused unless an
  // output owned by the same covenant id takes the same amount of the token again (finding R8FX-1). Otherwise
  // the order would live on holding its amount with no custody, and nothing could fill, refund or
  // cancel it. A twin of the custody's state is not told apart from the custody by the bytes, so it
  // is refused too: a sweep leaves twins, and a cancel takes them.
  const continuedCustodyMoved = new Set<number>();
  for (const d of inputs) {
    const o = d.order;
    const st = orderStates.get(d.index);
    const cov = o?.covenantId ?? null;
    // every order input of the wallet the wallet signs: its signature lets the maker's cancel run
    // whatever entry the plan names (the signature does not cover the signature script)
    if (!o || !st || !cov || (o.action !== 'cancel' && o.action !== 'refund' && !(o.makerIsWallet && d.willSign))) continue;
    const continues = sweepByInput.has(d.index) || amends.some((a) => a.input === d.index) || trulyContinues(d.index);
    let held: { token: Hex; amount: bigint }[];
    try {
      held = custodiesOf(st, kob).filter((c) => c.amount > 0n);
    } catch {
      // a state whose holdings cannot be read is not judged as holding nothing
      add('custody-unreleased', `input ${d.index}: what order ${cov} holds cannot be read from its state`, { input: d.index, params: { amount: 0n } });
      held = [];
    }
    const pf = pairFactsOf(st);
    const owned = inputs.filter((t) => t.token?.escrowOf === cov);
    for (const c of held) {
      const facts = pf ? (c.token === pf.a.covId ? pf.a : c.token === pf.b.covId ? pf.b : null) : null;
      const family = facts ? (facts.family ?? 'kcc20') : familyOfKind(st.kind);
      const ext = family === 'kron' ? null : facts ? facts.ext : extensionOf(st);
      // an unbound curve names token 0: its custody is the output of its own transaction
      const zero = /^0+$/.test(c.token);
      const isCustody = (t: DecodedInput): boolean => {
        const plan = built.plans[t.index]!;
        const ps = (plan as { state?: unknown }).state as Record<string, unknown> | undefined;
        if (!ps) return false;
        const own = built.plans[d.index];
        if (zero ? t.outpoint.txid.toLowerCase() !== d.outpoint.txid.toLowerCase() : t.token!.ref.covenantId !== c.token) return false;
        // what the contracts accept as the custody (the borrow guard ignored by an older retired template only): token-state.ts
        return acceptsAsSellCustody(ps, { owner: cov, amount: c.amount, ext: family === 'kron' ? null : ext, anyGuard: own?.kind === 'retiredCancel' && ignoresGuard(kob, own.retired) });
      };
      if (continues) {
        const spent = owned.filter(isCustody).length;
        const again = outputs.filter((x) => x.token && x.token.owner === cov && x.token.amount === c.amount && (zero || x.token.ref.covenantId === c.token)).length;
        if (spent > again) {
          continuedCustodyMoved.add(d.index);
          add('sweep-custody-spent', `input ${d.index}: the transaction moves the custody of order ${cov} (on-chain amount ${c.amount} of token ${c.token}), which the order keeps: it would live on with no custody, and nothing could fill, refund or cancel it`, { input: d.index });
        }
        continue;
      }
      if (!owned.some(isCustody)) {
        add('custody-unreleased', `input ${d.index}: the ${o.action} ends order ${cov} but does not spend the custody its state holds (on-chain amount ${c.amount} of token ${c.token}${ext ? `, class ${ext}` : ''}): those tokens could never be moved again`, { input: d.index, params: { amount: c.amount } });
      }
    }
  }
  // An input's UTXO covenant id is the app's word (no signature covers it; finding R9FB2-1). An output bound
  // to the genesis id of its authorising input's outpoint STARTS a covenant on chain, whatever the
  // input claims to carry. So a continuation (amend, sweep, claim) bound that way ends the order and
  // locks its custody: blocking.
  for (const o of orders) {
    const from = o.amendedFrom ?? o.sweptFrom ?? o.claimedFrom;
    if (from === undefined) continue;
    const bind = tx.outputs[o.output]?.covenant;
    const group = tx.outputs.filter((x) => x.covenant && bind && x.covenant.authorizingInput === bind.authorizingInput && x.covenant.covenantId === bind.covenantId).length;
    if (!bind || bind.authorizingInput !== from) add('order-spk-mismatch', `output ${o.output}: the continued order is not authorised by the order input ${from}`, { output: o.output, input: from });
    else if (isGenesisBinding(kob, tx, from, bind.covenantId)) add('order-spk-mismatch', `output ${o.output}: it starts a new covenant from input ${from}'s outpoint: it does not continue the order, which would end with everything it holds locked`, { output: o.output, input: from });
    else if (group !== 1) add('order-spk-mismatch', `output ${o.output}: ${group} outputs continue the order; an order continues as one output`, { output: o.output, input: from });
  }
  presentTimes();
  /** The created and amended orders' signed times against the agreed present (finding R9FB3-1). */
  function presentTimes(): void {
    const p = expected?.present;
    if (!p) return;
    const nowSec = BigInt(Math.floor((input.now ?? Date.now()) / 1000));
    const now = p.daa + (nowSec > p.unixSeconds ? (nowSec - p.unixSeconds) * DAA_PER_SECOND : 0n);
    for (const o of orders) {
      if (o.sweptFrom !== undefined || o.claimedFrom !== undefined) continue;
      const s = o.state.state as unknown as Record<string, string | undefined>;
      if (p.witness === 'disagree') {
        add('chain-time', `output ${o.output}: the node and the indexer disagree about the chain's time, so no time this order signs can be checked`, { output: o.output });
        continue;
      }
      const expiry = s.expiryDaa !== undefined ? BigInt(s.expiryDaa) : 0n;
      if (expiry > 0n && expiry <= now) add('chain-time', `output ${o.output}: the order expires at DAA ${expiry}, already past (the chain is at about ${now}): it would be born expired`, { output: o.output });
      const start = s.activeFrom !== undefined ? BigInt(s.activeFrom) : 0n;
      const scheduled = (s.slope !== undefined && BigInt(s.slope) !== 0n) || (s.interval !== undefined && BigInt(s.interval) !== 0n);
      if (scheduled && start > 0n && o.amendedFrom === undefined) {
        const d = start > now ? start - now : now - start;
        // an auction starts now (plus its 30 DAA lead and a re-timing's lead), never far from it
        if (d > PRESENT_MARGIN_DAA + 600n) add('chain-time', `output ${o.output}: its schedule starts at DAA ${start}, ${d / DAA_PER_SECOND} s from the chain's present: it would not trade along the schedule shown`, { output: o.output });
      }
    }
  }
  outputSideHoldings();
  /**
   * Whether input `i`'s covenant continues: an output it authorises whose binding is not the genesis
   * id of its outpoint (such a binding is, on chain, the input's real covenant id, or the tx is invalid).
   */
  function trulyContinues(i: number): boolean {
    return tx.outputs.some((x) => x.covenant?.authorizingInput === i && !isGenesisBinding(kob, tx, i, x.covenant.covenantId));
  }
  /**
   * What the wallet's signature binds, judged without trusting the app (finding R9FB-1). It holds in the
   * private-key frame, which has no node facts: SIGHASH_ALL commits every output in full and, of the
   * inputs, every outpoint but only the signed input's own script and amount. So the state of an order
   * input the wallet signs is bound (its script is the P2SH of it), its covenant id continues only
   * through an output that names it as the authorizing input (consensus), and an output's token
   * state is bound by its script. What the app says of an unsigned input is not.
   *
   * - Every order of the wallet that the wallet signs and whose covenant id does not continue ends:
   *   outputs to the wallet's key, and custodies of orders created here, must hold at least what its
   *   state holds (custodies, prefund, bought tokens) of each token and class, summed over all such
   *   orders and net of the wallet's own token inputs of that token and class.
   * - An order that continues keeps its custody: in the frame, what reaches the wallet of a token and
   *   class it holds, net of the wallet's own token inputs that the wallet SIGNS, must stay below the
   *   smallest such custody, because the frame cannot tell its strays from it. An unsigned input
   *   claimed as the wallet's own (a KRON unit authorised by the presence of the wallet's coin) is
   *   not netted here: at its outpoint may be the continuing order's custody, which its input
   *   authorises with no signature. A continuing mode-1 order holds its bought tokens too, unless it
   *   is a claim.
   * - Shapes the frame cannot judge are refused there: an order of the wallet both ending and
   *   continuing in one transaction in the same token and class, a spend of another maker's order
   *   (a take) together with an ending one, and an unbound curve.
   */
  function outputSideHoldings(): void {
    const frame = !input.nodeInputs;
    // the maker of each order this transaction creates, from the recovered state (bytes alone)
    const newOrderMakers = new Map<string, Hex>(recovered.map((r) => [r.covenantId, (r.order as unknown as { state: { maker: Hex } }).state.maker]));
    const extOfInput = (t: DecodedInput): Hex | null => {
      const ps = (built.plans[t.index] as { state?: unknown }).state;
      return ps && typeof ps === 'object' ? extensionOfState(ps as TokenState) : null;
    };
    type Need = { token: Hex; ext: Hex | null; amount: bigint };
    const ending: { d: DecodedInput; needs: Need[] }[] = [];
    const continuing: { d: DecodedInput; needs: Need[] }[] = [];
    // a KRON token has no class: its ext reads as zero or none alike
    const key = (t: Hex, e: Hex | null) => `${t.toLowerCase()}|${e && !/^0*$/.test(e) ? e.toLowerCase() : ''}`;
    let unjudgeable: string | null = null;
    for (const d of inputs) {
      const o = d.order;
      const st = orderStates.get(d.index);
      if (!o || !st || !o.makerIsWallet || !d.willSign) continue;
      const continues = trulyContinues(d.index);
      const pf = pairFactsOf(st);
      const needs: Need[] = [];
      let held: { token: Hex; amount: bigint }[] = [];
      try {
        held = custodiesOf(st, kob).filter((c) => c.amount > 0n);
      } catch {
        held = [];
      }
      for (const c of held) {
        if (/^0+$/.test(c.token)) {
          unjudgeable ??= `input ${d.index}: an unbound curve's custody names no token in its state`;
          continue;
        }
        const facts = pf ? (c.token === pf.a.covId ? pf.a : c.token === pf.b.covId ? pf.b : null) : null;
        const family = facts ? (facts.family ?? 'kcc20') : familyOfKind(st.kind);
        needs.push({ token: c.token, ext: family === 'kron' ? null : facts ? facts.ext : extensionOf(st), amount: c.amount });
      }
      // A sweep or an amend continues the order with its `bought`, so the bought-custody stays and
      // counts as held. A claim moves it, and the claim rule checks where it goes.
      const bf = boughtOf(st);
      if (bf && (!continues || !claims.has(d.index))) needs.push({ token: bf.token, ext: bf.ext, amount: bf.amount });
      (continues ? continuing : ending).push({ d, needs });
    }
    if (!ending.length && !continuing.length) return;
    // what reaches the wallet of each token and class: `net` less the wallet's own token inputs (for
    // the orders that end, where an input claimed as the wallet's counts as its spend), `netSigned`
    // less only those the wallet signs (for the orders that continue)
    const net = new Map<string, bigint>();
    const netSigned = new Map<string, bigint>();
    const bump = (m: Map<string, bigint>, t: Hex, e: Hex | null, v: bigint) => m.set(key(t, e), (m.get(key(t, e)) ?? 0n) + v);
    for (const o of outputs) {
      if (!o.token) continue;
      const toWallet = o.kind === 'token-change' || (o.kind === 'custody' && newOrderMakers.get(o.token.escrowOf ?? '') === maker);
      if (toWallet) for (const m of [net, netSigned]) bump(m, o.token.ref.covenantId, o.token.ext ?? null, o.token.amount);
    }
    for (const t of inputs) {
      if (!t.token || t.token.owner !== maker || t.ownedBy !== 'maker') continue;
      bump(net, t.token.ref.covenantId, extOfInput(t), -t.token.amount);
      if (t.willSign) bump(netSigned, t.token.ref.covenantId, extOfInput(t), -t.token.amount);
    }
    const needEnding = new Map<string, bigint>();
    for (const e of ending) for (const n of e.needs) needEnding.set(key(n.token, n.ext), (needEnding.get(key(n.token, n.ext)) ?? 0n) + n.amount);
    if (frame) {
      const others = inputs.some((t) => t.order && !t.order.makerIsWallet);
      if (ending.length && others) unjudgeable ??= 'it spends another maker\'s order together with one of yours that ends';
      for (const c of continuing) for (const n of c.needs) if (needEnding.has(key(n.token, n.ext))) unjudgeable ??= 'one of your orders ends and another continues in the same token';
      // KRON holdings of the wallet spent by the presence of its coin (no signature of their own) are
      // the app's word on what they are; the frame's shapes let them go only to the wallet or to
      // orders created here (signer/shapes.ts), and against a continuing order they are not netted
    }
    if (frame && unjudgeable) {
      add('custody-unreleased', `this signer cannot check what the transaction does with your orders' holdings (${unjudgeable}): use a wallet extension for this action`, { params: { amount: 0n } });
      return;
    }
    for (const [k, amount] of needEnding) {
      const got = net.get(k) ?? 0n;
      if (got < amount) add('custody-unreleased', `the orders this transaction ends hold ${amount} of ${k.split('|')[0]} but only ${got > 0n ? got : 0n} come back to you`, { params: { amount } });
    }
    if (frame) {
      for (const c of continuing) {
        for (const n of c.needs) {
          const got = netSigned.get(key(n.token, n.ext)) ?? 0n;
          if (got >= n.amount) {
            continuedCustodyMoved.add(c.d.index);
            add('sweep-custody-spent', `input ${c.d.index}: ${got} of ${n.token} reach you from an order that continues and holds a custody of ${n.amount}: this signer cannot tell them from that custody: use a wallet extension for this action`, { input: c.d.index });
          }
        }
      }
    }
  }

  for (const s of spends) {
    if (s.strays > 0n) add('strays-swept', `input ${s.input}: stray tokens sent to this order (on-chain amount ${s.strays}) are swept back to you`, { input: s.input, params: { amount: s.strays } });
    for (const x of s.otherStrays) {
      add('other-strays-swept', `input ${s.input}: ${human(x.ref, x.amount)} of ${x.ref.display} sent to this order are swept back to you`, { input: s.input, params: { amount: human(x.ref, x.amount), token: x.ref.display } });
    }
    // "unchanged" only when the continuation also keeps the order input's KAS: an unfunded sweep's
    // fee comes out of the carrier, and a plan may move KAS between the order and the wallet
    const v = s.sweptTo?.value;
    if (s.sweptTo && v && v.now !== v.was && !continuedCustodyMoved.has(s.input)) {
      const { output, utxos } = s.sweptTo;
      add('swept-in-place-kas', `input ${s.input}: the order continues at output ${output} under the same script (price, amount and custody), holding ${formatKas(v.now)} KAS instead of ${formatKas(v.was)} KAS; only its ${utxos} stray token UTXO(s) move back to you`, {
        input: s.input, output, params: { utxos, now: formatKas(v.now), was: formatKas(v.was) },
      });
    } else if (s.sweptTo && !continuedCustodyMoved.has(s.input)) {
      add('swept-in-place', `input ${s.input}: the order continues unchanged at output ${s.sweptTo.output} (same script: price, amount and custody); only its ${s.sweptTo.utxos} stray token UTXO(s) move back to you`, {
        input: s.input, output: s.sweptTo.output, params: { utxos: s.sweptTo.utxos },
      });
    }
  }
  // where a claim's tokens go: your plain UTXO, or the custody of the one order placed here, which
  // holds only the claimed token
  const placed = orders.filter((o) => o.sweptFrom === undefined && o.claimedFrom === undefined && o.amendedFrom === undefined);
  for (const c of claims.values()) {
    // an ending cancel: only where its tokens go is said. The generic checks hold them to you or to
    // your new order.
    const ending = c.output === null && !tx.outputs.some((o) => o.covenant?.covenantId === c.cov);
    const why = ending ? [] : [...c.why];
    if (!ending) for (const o of placed) {
      const cs = custodiesOf(o.state, kob);
      if (!cs.length || cs.some((x) => x.token !== c.b.token)) why.push(`output ${o.output} places an order that does not hold only the claimed token`);
    }
    const placedIds = new Set(placed.map((o) => o.covenantId));
    const to = { maker: 0n, placed: 0n };
    for (const o of outputs) {
      if (!o.token || o.token.ref.covenantId !== c.b.token) continue;
      const ext = tokenOutputs.get(o.index) ? extensionOfState(tokenOutputs.get(o.index)!.state) : null;
      if (o.kind === 'token-change' && ext === c.b.ext) to.maker += o.token.amount;
      else if (o.kind === 'custody' && o.token.escrowOf && placedIds.has(o.token.escrowOf) && ext === c.b.ext) to.placed += o.token.amount;
      else if (!ending) why.push(`output ${o.index}: ${human(o.token.ref, o.token.amount)} of the claimed token go neither to your plain UTXO nor into your placed order`);
    }
    const fromWallet = c.wallet.reduce((x, k) => x + inputs[k]!.token!.amount, 0n);
    if (!ending && to.maker + to.placed !== c.b.amount + fromWallet) why.push(`the claimed token's outputs hold ${to.maker + to.placed}, not the ${c.b.amount} bought plus ${fromWallet} of your UTXOs`);
    if (why.length) {
      add('claim-invalid', `input ${c.input}: this is no valid claim of the order's bought tokens: ${why.join('; ')}`, { input: c.input, params: { reason: why[0]! } });
      continue;
    }
    const sp = spends.find((x) => x.input === c.input);
    if (sp?.bought) Object.assign(sp.bought, { toYou: to.maker, toOrder: to.placed });
    if (ending) continue;
    const ref = tokenRef(registry, c.b.token);
    const where = to.placed > 0n ? (to.maker > 0n ? `${human(ref, to.placed)} into your new order and ${human(ref, to.maker)} to you` : 'into your new order') : 'to you as one UTXO';
    add('bought-claimed', `input ${c.input}: ${human(ref, c.b.amount)} bought by the order go ${where}; the order continues at output ${c.output} with bought 0`, {
      input: c.input, output: c.output!, params: { amount: c.b.amount, toYou: to.maker, toOrder: to.placed },
    });
  }
  // a sweep moves strays only: an outpoint the plan names as the swept order's custody must not be
  // spent
  for (const u of expected?.untouched ?? []) {
    const i = tx.inputs.findIndex((x) => `${x.transactionId}:${x.index}` === u);
    if (i >= 0) add('sweep-custody-spent', `input ${i}: the transaction spends ${shortId(u.split(':')[0] ?? '')}:${u.split(':')[1] ?? ''}, the swept order's custody, which a sweep must leave in place`, { input: i });
  }

  // ---------------------------------------------------------------- net effects
  const sum = (xs: bigint[]): bigint => xs.reduce((a, b) => a + b, 0n);
  // the coin of the wallet's own automatic lock was locked at its genesis: a release frees it
  const fromWallet = sum(inputs.filter((d) => d.ownedBy === 'maker' && !d.autoLockCoin).map((d) => d.amount));
  const fromOthers = sum(inputs.filter((d) => d.ownedBy === 'other').map((d) => d.amount));
  const released = sum(inputs.filter((d) => (d.ownedBy === 'covenant' && !takenInputs.has(d.index)) || (d.ownedBy === 'maker' && !!d.autoLockCoin)).map((d) => d.amount));
  /** KAS of the orders taken and their custodies: theirs, in and out */
  const takenKasIn = sum(inputs.filter((d) => takenInputs.has(d.index)).map((d) => d.amount));
  const takenKasOut = sum(outputs.filter((o) => o.kind === 'fill-payout' || o.kind === 'fill-continue').map((o) => o.value));
  const toWallet = sum(outputs.filter((o) => o.kind === 'kas-change' || o.kind === 'token-change').map((o) => o.value));
  const toOthers = sum(outputs.filter((o) => ['payment-out', 'token-out', 'unknown-covenant', 'unknown'].includes(o.kind)).map((o) => o.value));
  let locked = zeroLocked();
  for (const o of orders) locked = addLocked(locked, o.locked);
  for (const o of outputs.filter((x) => x.kind === 'custody' || x.kind === 'lock-coin')) locked = addLocked(locked, { ...zeroLocked(), total: o.value, carriers: o.value });
  const totalIn = sum(inputs.map((d) => d.amount));
  const totalOut = sum(outputs.map((o) => o.value));
  const derivedFee = totalIn - totalOut;
  if (derivedFee < 0n) add('kas-unbalanced', `the outputs (${formatKas(totalOut)} KAS) exceed the inputs (${formatKas(totalIn)} KAS)`);
  const declaredFee = big(built.fee.fee);
  const minimumFee = big(built.fee.minFee);
  if (derivedFee !== declaredFee) add('fee-mismatch', `the inputs minus the outputs leave a fee of ${formatKas(derivedFee)} KAS but the builder reports ${formatKas(declaredFee)} KAS`, { params: { derived: derivedFee, declared: declaredFee } });
  const moved = locked.total + released + toOthers + (takenKasOut > takenKasIn ? takenKasOut - takenKasIn : takenKasIn - takenKasOut);
  const policy = input.feePolicy;
  const dynamic = !!policy && policy.dynamic;
  if (policy) {
    let declaredRate: bigint | null;
    try {
      declaredRate = BigInt(built.fee.feeRate);
    } catch {
      declaredRate = null;
    }
    const limit = declaredRateLimit(policy);
    if (declaredRate === null || declaredRate > limit) {
      add('fee-rate-excessive', `the builder declares a fee rate of ${built.fee.feeRate} sompi per gram, above the ${limit} this wallet allows`, { params: { rate: built.fee.feeRate, max: limit } });
    }
  }
  const absoluteMax = dynamic && policy!.maxFeeSompi > FEE_ABSOLUTE_MAX ? policy!.maxFeeSompi : FEE_ABSOLUTE_MAX;
  // The priority mode's higher ceiling follows the builder's minFee and feeMode labels. Without a fee
  // policy (the private-key frame, where those labels are the app's) the absolute ceiling holds
  // whatever the mode.
  const feeCeiling = policy && (built.fee.feeMode ?? 'relay') === 'priority' && minimumFee * 3n > absoluteMax ? minimumFee * 3n : absoluteMax;
  const atOwnRate = minimumFee * FEE_WARN_FACTOR + FEE_WARN_SLACK;
  const feeFloorOk = dynamic && atOwnRate > FEE_FLOOR_OK ? atOwnRate : FEE_FLOOR_OK;
  if (derivedFee > feeCeiling) {
    add('fee-excessive', `the network fee of ${formatKas(derivedFee)} KAS is above the absolute ceiling of ${formatKas(feeCeiling)} KAS`, { params: { fee: derivedFee, moved } });
  } else if (derivedFee > feeFloorOk && derivedFee * 100n > moved * FEE_MAX_PERCENT) {
    add('fee-excessive', `the network fee of ${formatKas(derivedFee)} KAS is more than ${FEE_MAX_PERCENT}% of the ${formatKas(moved)} KAS this transaction moves`, { params: { fee: derivedFee, moved } });
  } else if (derivedFee > minimumFee * FEE_WARN_FACTOR + FEE_WARN_SLACK) {
    add('fee-high', `the network fee (${formatKas(derivedFee)} KAS) is much higher than the minimum for this transaction (${formatKas(minimumFee)} KAS)`, { params: { fee: derivedFee, minimum: minimumFee } });
  }

  // tokens: conservation per token, then per-token effects
  const tokenIds = new Set<Hex>();
  for (const d of inputs) if (d.token) tokenIds.add(d.token.ref.covenantId);
  for (const o of outputs) if (o.token) tokenIds.add(o.token.ref.covenantId);
  const tokens: TokenNet[] = [];
  for (const id of [...tokenIds].sort()) {
    const ref = tokenRef(registry, id);
    const ins = inputs.filter((d) => d.token?.ref.covenantId === id);
    const outs = outputs.filter((o) => o.token?.ref.covenantId === id);
    const inSum = sum(ins.map((d) => d.token!.amount));
    const outSum = sum(outs.map((o) => o.token!.amount));
    if (inSum !== outSum) add('token-unbalanced', `${ref.display}: on-chain amount ${inSum} goes in but ${outSum} comes out: tokens would be created or destroyed`, { params: { in: inSum, out: outSum } });
    if (!ref.tradable && ins.length + outs.length > 0) warnToken(id);
    // the wallet's locked tokens an unlock spends are not free. They come in as `unlocked`, not out
    // of the free balance.
    const fw = sum(ins.filter((d) => d.ownedBy === 'maker' && !d.token!.locked).map((d) => d.token!.amount));
    const unl = sum(ins.filter((d) => d.ownedBy === 'maker' && d.token!.locked).map((d) => d.token!.amount));
    const rel = sum(ins.filter((d) => d.ownedBy === 'covenant' && !takenInputs.has(d.index)).map((d) => d.token!.amount));
    const toMaker = sum(outs.filter((o) => o.kind === 'token-change').map((o) => o.token!.amount));
    const esc = sum(outs.filter((o) => o.kind === 'custody').map((o) => o.token!.amount));
    const oth = sum(outs.filter((o) => o.kind === 'token-out' || o.kind === 'unknown-covenant').map((o) => o.token!.amount));
    const delta = toMaker - fw;
    if (unl > 0n) {
      const until = ins.find((d) => d.token!.locked)!.token!.locked!.until;
      add('unlock-tokens', `${human(ref, unl)} your creator lock held until ${isoDate(until)} become yours, free to move`, { params: { amount: human(ref, unl), date: isoDate(until) } });
    }
    tokens.push({
      ref, fromWallet: fw, released: rel, toMaker, escrowed: esc, toOthers: oth, unlocked: unl, walletDelta: delta,
      human: { fromWallet: human(ref, fw), released: human(ref, rel), toMaker: human(ref, toMaker), escrowed: human(ref, esc), toOthers: human(ref, oth), walletDelta: (delta < 0n ? '-' : '') + human(ref, delta < 0n ? -delta : delta) },
    });
  }

  // ---------------------------------------------------------------- the take
  let take: DecodedTake | null = null;
  if (takeFills.length) {
    const first = orderStates.get(takeFills[0]!.input)!;
    const fs0 = first.state as unknown as Record<string, string>;
    const tokenId = fs0.tokenCovId!;
    const scale = big(fs0.scale);
    const side: 'buy' | 'sell' = takeFills[0]!.side === 'ask' ? 'buy' : 'sell';
    // one take trades one token at one scale, on one side
    const mixed = takeFills.some((f) => {
      const x = orderStates.get(f.input)!.state as unknown as Record<string, string>;
      return x.tokenCovId !== tokenId || big(x.scale) !== scale || (f.side === 'ask' ? 'buy' : 'sell') !== side;
    });
    if (mixed) add('take-orders', 'the orders this transaction fills trade different tokens, scales or sides: a take fills one side of one book');
    // a take moves its own token only. No other token of the wallet goes in, and none of any other
    // token comes out.
    for (const d of inputs) {
      if (d.token && d.token.ref.covenantId !== tokenId) add('take-token', `input ${d.index}: a take of ${shortId(tokenId)} spends tokens of ${shortId(d.token.ref.covenantId)}`, { input: d.index, params: { token: d.token.ref.covenantId } });
    }
    for (const o of outputs) {
      if (o.token && o.token.ref.covenantId !== tokenId) add('take-token', `output ${o.index}: a take of ${shortId(tokenId)} moves tokens of ${shortId(o.token.ref.covenantId)}`, { output: o.index, params: { token: o.token.ref.covenantId } });
    }
    const amount = takeFills.reduce((a, f) => a + f.amount, 0n);
    const wd = toWallet - fromWallet;
    const kas = side === 'buy' ? -wd - derivedFee : wd + derivedFee;
    take = { side, ref: tokenRef(registry, tokenId), fills: takeFills, amount, kas, avgPrice: amount > 0n ? (kas * scale) / amount : null, scale };
    add('take-fills', `the wallet ${side === 'buy' ? 'buys' : 'sells'} ${human(take.ref, amount)} from ${takeFills.length} resting order(s) for ${formatKas(kas < 0n ? -kas : kas)} KAS, the fee left out`, { params: { orders: takeFills.length } });
  }

  // ---------------------------------------------------------- expected (planner claims) vs derived
  if (expected?.take) {
    const x = expected.take;
    const tok = tokens.find((t) => t.ref.covenantId === x.token);
    const got = tok ? (x.side === 'buy' ? tok.walletDelta : -tok.walletDelta) : 0n;
    if (!take || take.side !== x.side || take.ref.covenantId !== x.token) add('take-orders', `the plan takes resting ${x.side === 'buy' ? 'asks' : 'bids'} of ${shortId(x.token)}, but the transaction does not`);
    else {
      const ids = takeFills.map((f) => f.covenantId ?? '').sort().join(',');
      if (ids !== [...x.orders].sort().join(',')) add('take-orders', `the plan takes ${x.orders.length} order(s), the transaction fills ${takeFills.length} other or more`, { params: { expected: x.orders.length, actual: takeFills.length } });
      if (take.amount !== x.amount) add('take-amount', `the plan fills on-chain amount ${x.amount}, the transaction's orders fill ${take.amount}`, { params: { expected: x.amount, actual: take.amount } });
      // each order rounds its own payment to a whole sompi, the bound rounds once
      const slack = BigInt(takeFills.length) - 1n + (x.side === 'sell' ? refundRounding : 0n);
      if (x.side === 'buy' ? take.kas > x.bound + slack : take.kas + slack < x.bound) {
        add('take-price', `the wallet would ${x.side === 'buy' ? 'pay' : 'get'} ${formatKas(take.kas)} KAS, ${x.side === 'buy' ? 'more' : 'less'} than ${formatKas(x.bound)} KAS at your limit`, { params: { kas: take.kas, bound: x.bound } });
      }
    }
    if (got !== x.amount) add('take-amount', `the wallet would ${x.side === 'buy' ? 'receive' : 'deliver'} on-chain amount ${got} of the token, not the ${x.amount} the plan fills`, { params: { expected: x.amount, actual: got } });
    if (orders.length || spends.some((sp) => sp.makerIsWallet)) add('take-orders', 'a take creates no order and spends none of your own orders');
  } else if (take && expected) {
    add('take-orders', `the transaction fills ${takeFills.length} resting order(s) of other keys, which the plan does not`);
  }
  if (expected) {
    if (expected.maxFee !== undefined && derivedFee > expected.maxFee) {
      add('expected-max-fee', `the fee ${formatKas(derivedFee)} KAS exceeds the ${formatKas(expected.maxFee)} KAS the plan allowed`, { params: { fee: derivedFee, max: expected.maxFee } });
    }
    if (expected.orders) compareOrders(expected.orders);
    if (expected.kasLocked !== undefined) {
      const tokenChangeCarriers = sum(outputs.filter((o) => o.kind === 'token-change').map((o) => o.value));
      const netOut = fromWallet - toWallet - derivedFee;
      const accepted = [locked.total, locked.total + tokenChangeCarriers, netOut];
      if (!accepted.includes(expected.kasLocked)) {
        add('expected-kas-locked', `the plan says ${formatKas(expected.kasLocked)} KAS are locked but the transaction locks ${formatKas(locked.total)} KAS`, { params: { expected: expected.kasLocked, actual: locked.total } });
      }
    }
    // with a pair order the custodies count by role: A (the orders' token) against
    // `tokensEscrowed`, B against `quoteEscrowed`
    const byRole = orders.some((o) => o.description.pair);
    const roleSum = (role: 'base' | 'quote') => sum(orders.flatMap((o) => o.custodies.filter((c) => c.role === role).map((c) => c.amount)));
    if (expected.tokensEscrowed !== undefined) {
      const escrowed = byRole ? roleSum('base') : sum(tokens.map((t) => t.escrowed));
      if (escrowed !== expected.tokensEscrowed) add('expected-tokens-escrowed', `the plan says on-chain amount ${expected.tokensEscrowed} of the token is escrowed but the transaction escrows ${escrowed}`, { params: { expected: expected.tokensEscrowed, actual: escrowed } });
    }
    if (expected.quoteEscrowed !== undefined) {
      const escrowed = roleSum('quote');
      if (escrowed !== expected.quoteEscrowed) add('expected-quote-escrowed', `the plan says on-chain amount ${expected.quoteEscrowed} of the quote token is escrowed but the transaction escrows ${escrowed}`, { params: { expected: expected.quoteEscrowed, actual: escrowed } });
    }
    if (expected.cancelIds) {
      const actual = spends.filter((s) => s.action === 'cancel' || s.action === 'refund').map((s) => s.covenantId ?? '');
      const a = [...actual].sort().join(',');
      const e = [...expected.cancelIds].sort().join(',');
      if (a !== e) add('expected-cancel-ids', `the plan cancels ${expected.cancelIds.length} order(s) but the transaction spends ${actual.length}: ${actual.map(shortId).join(', ') || 'none'}`, { params: { expected: expected.cancelIds.length, actual: actual.length } });
    }
    // a sweep plan names the orders it sweeps in place: the transaction must sweep exactly those
    // (and a cancel plan none)
    const swept = spends.filter((s) => s.action === 'sweep').map((s) => s.covenantId ?? '');
    if (expected.sweepIds || (expected.cancelIds && swept.length)) {
      const want = expected.sweepIds ?? [];
      if ([...swept].sort().join(',') !== [...want].sort().join(',')) {
        add('expected-sweep-ids', `the plan sweeps ${want.length} order(s) in place but the transaction sweeps ${swept.length}: ${swept.map(shortId).join(', ') || 'none'}`, { params: { expected: want.length, actual: swept.length } });
      }
    }
    // a claim plan names the orders it claims: exactly those (and any other plan none)
    const claimed = spends.filter((s) => s.action === 'claim').map((s) => s.covenantId ?? '');
    if (expected.claimIds || claimed.length) {
      const want = expected.claimIds ?? [];
      if ([...claimed].sort().join(',') !== [...want].sort().join(',')) {
        add('expected-claim-ids', `the plan claims from ${want.length} order(s) but the transaction claims from ${claimed.length}: ${claimed.map(shortId).join(', ') || 'none'}`, { params: { expected: want.length, actual: claimed.length } });
      }
    }
  }
  function compareOrders(exp: OrderState[]) {
    const enc = (s: OrderState): string => {
      try {
        return kob.encodeState(s);
      } catch {
        return '';
      }
    };
    const haveStates = orders.filter((o) => o.claimedFrom === undefined).map((o) => (recoveredByOutput.get(o.output)?.order ?? amendByOutput.get(o.output)?.order ?? sweepByOutput.get(o.output)!.order) as OrderState);
    const have = haveStates.map(enc);
    const pool = [...have];
    const poolStates = [...haveStates];
    const leftovers: OrderState[] = [];
    for (const e of exp) {
      const i = pool.indexOf(enc(e));
      if (i >= 0) {
        pool.splice(i, 1);
        poolStates.splice(i, 1);
      } else leftovers.push(e);
    }
    // an order that differs from the plan in its delivery only: say which field, such as a top-up
    // tip or threshold the user did not choose
    const withoutDelivery = (o: OrderState) => {
      const st = { ...(o.state as unknown as Record<string, unknown>) };
      for (const k of DELIVERY_KEYS) delete st[k];
      return JSON.stringify({ kind: o.kind, st });
    };
    for (const e of leftovers) {
      const a = poolStates.find((x) => withoutDelivery(x) === withoutDelivery(e));
      if (!a) continue;
      const de = deliveryOf(e);
      const da = deliveryOf(a);
      const fields = (['mode', 'recvThreshold', 'topupTip', 'bought'] as const).filter((k) => (de?.[k] ?? 0n) !== (da?.[k] ?? 0n));
      if (fields.length) add('expected-delivery', `an order's delivery differs from the plan (${fields.join(', ')}): ${fields.map((k) => `${da?.[k] ?? 0n} instead of ${de?.[k] ?? 0n}`).join(', ')}`, { params: { fields: fields.join(', ') } });
    }
    // an if-done entry's committed exit is part of the plan's states but is created later by fills:
    // it must match the entry's commitment
    const exits = orders.map((o) => o.description.entry?.exit).filter((x): x is OrderDescription => !!x);
    const rest = leftovers.filter((e) => {
      const ix = exits.findIndex((x) => sameExit(x, describeOrder(e)));
      if (ix < 0) return true;
      exits.splice(ix, 1);
      return false;
    });
    if (rest.length || pool.length) {
      add('expected-orders', `the plan describes ${exp.length} order(s) but the transaction's placement records describe ${orders.length}, and they differ (${rest.length} planned order(s) missing, ${pool.length} unplanned)`, { params: { planned: exp.length, actual: orders.length } });
    }
  }
  function sameExit(a: OrderDescription, b: OrderDescription): boolean {
    // what a fill writes into the exit (amount, custody, repeat fields; a pair exit's tip prefund
    // follows its amount) is not part of the commitment
    const strip = (d: OrderDescription) => ({
      ...d, amountLeft: null, tokenAmount: null, booked: null, entry: null,
      ...(d.pair ? { reservedKas: null, pair: { ...d.pair, custody: null, custodies: null, escrowA: null, escrowB: null, triggerRule: null } } : {}),
    });
    return JSON.stringify(strip(a), bigReplacer) === JSON.stringify(strip(b), bigReplacer);
  }

  // ---------------------------------------------------------------- classification
  // a swept order continues unchanged: this tx does not create it
  const createdOrders = orders.some((o) => o.sweptFrom === undefined && o.claimedFrom === undefined);
  const claimSpends = spends.filter((s) => s.action === 'claim');
  // an ending cancel whose bought tokens go into the order placed here is a claim and place too
  const boughtTokens = new Set(spends.filter((s) => s.action === 'cancel' && s.bought?.input != null).map((s) => boughtOf(orderStates.get(s.input)!)!.token));
  const placesBought = orders.some((o) => o.sweptFrom === undefined && o.claimedFrom === undefined && o.custodies.some((c) => boughtTokens.has(c.ref.covenantId)));
  const mergesWallet = [...claims.values()].some((c) => c.output !== null && c.wallet.length > 0);
  const cancels = spends.filter((s) => s.action === 'cancel');
  const refunds = spends.filter((s) => s.action === 'refund');
  const sweptSpends = spends.filter((s) => s.action === 'sweep');
  const tokenOnly = spends.length === 0 && !createdOrders && tokens.length > 0;
  // an unlock spends the coin of a creator lock, with what it holds. A lock coin sends the wallet's
  // KAS to its open lock's address, and nothing else.
  const releasing = built.plans.some((p) => p.kind === 'creatorLockAuto');
  const unlocking = spends.length === 0 && !createdOrders && (releasing || built.plans.some((p) => p.kind === 'creatorLock'));
  // A release spends exactly the coin (input 0) and the tokens it holds (input 1), with at most a
  // keeper's own KAS input, and pays the tokens and the coin's KAS to the lock's key. Its coin
  // comes back to that key less the fee: the wallet's KAS if the lock is the wallet's.
  if (releasing) {
    const p0 = built.plans[0];
    const auto = p0?.kind === 'creatorLockAuto' ? p0 : null;
    const coinInputs = built.plans.filter((p) => p.kind === 'creatorLockAuto').length;
    const tokenIn = inputs[1];
    const lockKey = auto?.key.toLowerCase() ?? '';
    const own = (j: number) => p2pkOwner(tx.outputs[j]?.scriptPublicKey ?? '') === lockKey && !tx.outputs[j]?.covenant;
    const tokenOut = outputs[0];
    const ok =
      !!auto && coinInputs === 1 && (tx.inputs.length === 2 || tx.inputs.length === 3) && tokenIn?.type === 'token' && tokenIn.token?.ownerScheme === 3 &&
      (tx.inputs.length === 2 || built.plans[2]?.kind === 'p2pk') && tokenOut?.token !== null && tokenOut?.token?.owner === lockKey && tokenOut.token.ownerScheme === 0 && own(1);
    if (!ok) add('release-invalid', 'this release does not spend exactly the coin and the tokens of one automatic creator lock, paying both to its key', { params: { reason: 'shape' } });
    const back = inputs[0]?.autoLockCoin && inputs[0].ownedBy === 'maker' ? outputs[1]?.value ?? 0n : 0n;
    if (ok && back > 0n) add('release-kas', `${formatKas(back)} KAS of your creator lock's coin come back to you`, { output: 1, params: { amount: back } });
  }
  const lockCoin = spends.length === 0 && !createdOrders && tokens.length === 0 && issues.some((x) => x.code === 'lock-coin');
  const kind: SigningKind = unlocking ? 'unlock' : lockCoin ? 'lock-coin' :claimSpends.length ? (createdOrders ? 'claim-place' : mergesWallet ? 'claim-merge' : 'claim') : placesBought ? 'claim-place' : take && !createdOrders && !cancels.length ? 'take' : createdOrders && cancels.length ? 'cancel-replace' : createdOrders ? 'create' : cancels.length > 1 ? 'cancel-position' : cancels.length === 1 ? 'cancel' : refunds.length ? 'refund' : sweptSpends.length ? 'sweep' : tokenOnly ? 'send' : 'other';
  if (createdOrders && !payload) add('no-order-records', 'orders are created but the payload carries no KOB1 records');
  // an order under a retired template is only cancelled: no replacement, sweep or anything else in
  // the same transaction
  if (spends.some((s) => s.retired) && kind !== 'cancel' && kind !== 'cancel-position') {
    add('retired-not-cancel', `an order under an older contract version is only cancelled by its maker, but this transaction is a ${kind}`);
  }
  if (cancels.length && released > 0n) add('kas-released', `${formatKas(released)} KAS held by the cancelled order(s) return to you`, { params: { released } });

  const severity = (s: IssueLevel) => issues.filter((i) => i.severity === s);
  return {
    txid: tx.id, kind, maker, inputs, outputs, orders, spends, triggers: [...triggers.values()], take, payload,
    net: {
      kas: { fromWallet, fromOthers, released, toWallet, locked, toOthers, fee: derivedFee, walletDelta: toWallet - fromWallet },
      tokens,
    },
    fee: {
      sompi: derivedFee, declared: declaredFee, minimum: minimumFee, formatted: formatKas(derivedFee), mode: built.fee.feeMode ?? 'relay',
      mass: { fee: built.fee.mass.feeMass, priority: built.fee.mass.priorityMass ?? built.fee.mass.feeMass, storage: built.fee.mass.storage },
    },
    blocking: severity('blocking'), warnings: severity('warning'), info: severity('info'), ok: severity('blocking').length === 0, signatures: built.sign.length,
  };
}

/**
 * What makes a token output more than plain ownership (a borrow guard or a minter flag), or null.
 */
function unplainTokenState(st: TokenState): string | null {
  if ('is_minter' in st) return st.is_minter ? 'the minter flag' : null;
  if (st.borrow_scheme !== 0) return 'a borrow scheme';
  if (/[1-9a-f]/.test(st.borrow_guard)) return 'a borrow guard';
  return null;
}

const bigReplacer = (_k: string, v: unknown) => (typeof v === 'bigint' ? v.toString() : v);

/**
 * The fill argument `nb` of a KobAsk, KobBid, conditional or if-done entry, an 8-byte little-endian
 * push. A positive value is base units filled. A value with the top bit set (a repeat merge's `-(i
 * * 2^32 + n)`) or 0 (refund) is no fill. Null when the argument is not 8 bytes.
 */
export function fillArg(a: SigArg | undefined): bigint | null {
  if (!a || a.kind !== 'bytes' || !/^[0-9a-f]{16}$/i.test(a.value)) return null;
  let v = 0n;
  for (let k = 7; k >= 0; k--) v = (v << 8n) | BigInt(parseInt(a.value.slice(2 * k, 2 * k + 2), 16));
  return v >= 1n << 63n ? -(v & ((1n << 63n) - 1n)) : v;
}

/**
 * Trailing steps an update justifies (kob-protocol `CondAskState::trail_steps` and
 * `CondBidState::trail_steps`). A sell stop ratchets up on a resting bid quoting `rp`, with k =
 * floor((rp - gap - stop) / step), capped below the take-profit. A buy stop ratchets down on a
 * resting ask, with k = floor((stop - gap - rp) / step), capped above the take-profit and 0. 0
 * means not justified.
 */
export function trailSteps(sellStop: boolean, s: Record<string, string>, rp: bigint): bigint {
  const step = big(s.trailStep);
  if (step <= 0n) return 0n;
  const stop = big(s.stopPrice);
  const gap = big(s.trailGap);
  const tp = big(s.tpPrice);
  const fdiv = (a: bigint, b: bigint): bigint => (a >= 0n ? a / b : -((-a + b - 1n) / b));
  let k: bigint;
  if (sellStop) {
    k = fdiv(rp - gap - stop, step);
    if (tp > 0n) {
      const cap = fdiv(tp - 1n - stop, step);
      if (cap < k) k = cap;
    }
  } else {
    k = fdiv(stop - gap - rp, step);
    const kf = fdiv(stop - (tp > 0n ? tp : 0n) - 1n, step);
    if (kf < k) k = kf;
  }
  return k > 0n ? k : 0n;
}

// ----------------------------------------------------------- what the wallet popup will (not) show

/** A notice about what a wallet popup will not show. The UI translates it by `code`. */
export interface WalletNotice { code: string; message: string; wallet?: WalletId; params?: Record<string, string | number> }
/** One input and whether the wallet is asked to sign it. */
export interface WalletInputHint { index: number; kind: 'p2pk' | 'covenant'; willSign: boolean; needsRedeemScript: boolean }
/** What the wallet will be asked to sign and what its popup will not show. */
export interface WalletDisclosure {
  inputs: WalletInputHint[];
  /** wallet signatures requested */
  signCount: number;
  /**
   * inputs the wallet is NOT asked to sign: covenant / token inputs authorised by their scripts,
   * not by a key
   */
  unsignedCovenantInputs: number;
  /**
   * things the popup does not (or wrongly) show, in user-facing English; the UI translates by
   * `code`
   */
  notices: WalletNotice[];
}

/**
 * The blind-signing notice, which says which inputs the wallet is asked to sign and what its popup
 * will not show. It follows the behaviour observed in tools/wallet-gate/RESULTS.md. `wallet`
 * narrows the notices to one wallet, and without it the generic ones are returned.
 */
export function describeInputsForWallet(built: BuiltTx, wallet?: WalletId): WalletDisclosure {
  const signBy = new Map(built.sign.map((s) => [s.inputIndex, s]));
  const inputs: WalletInputHint[] = built.plans.map((p, i) => ({
    index: i, kind: p.kind === 'p2pk' ? 'p2pk' : 'covenant', willSign: signBy.has(i), needsRedeemScript: !!signBy.get(i)?.redeemScript,
  }));
  const covenant = inputs.filter((i) => i.kind === 'covenant');
  const unsigned = covenant.filter((i) => !i.willSign).length;
  const signedCovenant = covenant.filter((i) => i.willSign).length;
  const notices: WalletNotice[] = [];
  const n = (code: string, message: string, w?: WalletId, params?: Record<string, string | number>) => {
    if (!wallet || !w || w === wallet) notices.push({ code, message, ...(w ? { wallet: w } : {}), ...(params ? { params } : {}) });
  };
  if (covenant.length) {
    // the private-key signer decodes the transaction itself (src/signer): only the extension popups
    // are blind
    if (wallet !== 'local-key') n('blind-tokens', 'Your wallet does not understand KOB orders or tokens. It will not show token amounts, order prices or where tokens go. Check this screen, not the popup.');
    n('kasware-spend', 'KasWare shows "Sign Transaction" with KAS amounts and a generic "Spend" output; it shows no token amount or owner change.', 'kasware');
    n('kaspire-covenant', 'Kaspire warns that an input is a covenant or non-standard script it cannot verify; that warning is expected here. Token semantics appear nowhere in it.', 'kaspire');
    n('kastle-balance', 'Kastle may show covenant inputs as "Change to your balance" and covenant outputs as "Sending amount": ignore those labels.', 'kastle');
    if (signedCovenant) n('kastle-scripts', 'Kastle needs the redeem script of each covenant input to sign it; the app supplies it.', 'kastle', { inputs: signedCovenant });
  }
  if (unsigned) {
    n('covenant-inputs-unsigned', `${unsigned} input(s) are covenant or token inputs released by their scripts; the wallet is not asked to sign them and they still move.`, undefined, { inputs: unsigned });
  }
  if (!built.sign.length) n('no-signature', 'This transaction needs no wallet signature: it is authorised by the contracts themselves.');
  return { inputs, signCount: built.sign.length, unsignedCovenantInputs: unsigned, notices };
}
